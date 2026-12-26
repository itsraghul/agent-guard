//! Taking a snapshot. The steps and the reason for each are in `docs/plan.md`, section 2.2.
//!
//! A snapshot is two commits. `S` holds the working tree: every tracked file as it is on disk
//! plus every untracked file that is not ignored. Its second parent `I` holds the index, so
//! restore can tell staged from unstaged. Neither touches the real index or the working tree.

use crate::error::{Error, Result};
use crate::git::Git;
use crate::lock::{self, Hold};
use crate::registry;
use crate::repo::Worktree;
use crate::shadow::{self, Shadow, with_suffix};
use crate::store;
use crate::util::{fingerprint, since_epoch, utc_stamp_micros};
use crate::vault::{self, Vault};
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

/// Untracked files larger than this are left out and reported. Hashing a multi-gigabyte
/// file inside a hook would stall the agent, and the object database is no place for it.
pub const DEFAULT_MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

/// How long to wait for a cleanup to finish before going on without the ignored files. Less
/// than the ten seconds a hook has, so what git can hold is saved in any case.
const VAULT_PATIENCE: Duration = Duration::from_secs(5);

#[derive(Clone)]
pub struct Options {
    /// What asked for the snapshot (`manual`, `timer`, `claude:stop`). Recorded, not interpreted.
    pub trigger: String,
    pub max_file_bytes: u64,
    /// Take the snapshot even when nothing changed since the last one.
    pub force: bool,
    /// Save gitignored files to the vault. `None` saves none.
    pub vault: Option<vault::Limits>,
    /// The agent session that asked, when a hook knows it. Recorded as the `Session` trailer.
    pub session: Option<String>,
    /// A line for the snapshot's notes, such as why a hook took it. It is not part of what
    /// makes two snapshots differ.
    pub note: Option<String>,
    /// How long to wait when another snapshot of the worktree is running. That one may have
    /// read a file before its last change, so a caller that cannot come back later waits.
    pub patience: Duration,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            trigger: "manual".to_string(),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            force: false,
            vault: Some(vault::Limits::default()),
            session: None,
            note: None,
            patience: Duration::ZERO,
        }
    }
}

#[derive(Debug)]
pub enum Outcome {
    Created(Created),
    /// Nothing differs from this worktree's last snapshot, whose id is given.
    Unchanged {
        id: String,
    },
    /// Another snapshot of the same worktree is running.
    Busy,
}

#[derive(Debug)]
pub struct Created {
    pub id: String,
    pub commit: String,
    pub refname: String,
    /// Files that differ from HEAD, untracked ones included.
    pub changed: usize,
    pub skipped: Vec<Skipped>,
    pub index_state: IndexState,
    pub notes: Vec<String>,
    /// Ignored files: how many were saved to the vault and how many paths were left out.
    pub vault: Option<(usize, usize)>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexState {
    Clean,
    /// A merge, rebase or cherry-pick stopped on conflicts.
    Unmerged,
    Unreadable,
}

impl IndexState {
    pub fn as_str(self) -> &'static str {
        match self {
            IndexState::Clean => "clean",
            IndexState::Unmerged => "unmerged",
            IndexState::Unreadable => "unreadable",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Skipped {
    pub path: String,
    pub reason: Reason,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    /// A git repository inside the worktree that the outer repository does not track.
    NestedRepo,
    LargeFile(u64),
    /// A socket, FIFO or device.
    Special,
    Unreadable,
    /// Git would not take the path into an index.
    Refused,
}

impl Reason {
    fn label(&self) -> &'static str {
        match self {
            Reason::NestedRepo => "nested repo",
            Reason::LargeFile(_) => "large file",
            Reason::Special => "special file",
            Reason::Unreadable => "unreadable",
            Reason::Refused => "refused by git",
        }
    }
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reason {
            Reason::LargeFile(bytes) => write!(f, "large file: {} ({bytes} bytes)", self.path),
            _ => write!(f, "{}: {}", self.reason.label(), self.path),
        }
    }
}

pub fn snapshot(wt: &Worktree, opts: &Options) -> Result<Outcome> {
    let git = wt.git();
    let state = wt.state_dir()?;

    // The timer finds the repository by this. The snapshot does not depend on it.
    let _ = registry::remember(wt, &state);

    // One snapshot of a worktree at a time.
    let lock_dir = state.join("lock");
    fs::create_dir_all(&lock_dir)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_dir.join(format!("{}.lock", wt.slug)))?;
    let asked = Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if asked.elapsed() < opts.patience => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => return Ok(Outcome::Busy),
            Err(TryLockError::Error(e)) => return Err(e.into()),
        }
    }

    // A sparse checkout always has this file, so git is only asked when it is there
    // (`git sparse-checkout disable` leaves it behind).
    let sparse = wt.git_dir.join("info").join("sparse-checkout").exists()
        && git
            .try_text(["config", "--type=bool", "--get", "core.sparseCheckout"])?
            .as_deref()
            == Some("true");
    let progress = in_progress(&git, &wt.git_dir)?;

    // The working tree is built in the shadow index.
    let shadow = Shadow::open(wt, &state, !sparse)?;
    let sgit = git.with_index(shadow.path());
    let mut notes = Vec::new();

    // Five steps that do not depend on each other run at the same time: on a large repository
    // each costs tens of milliseconds, and a hook should not keep an agent waiting for the sum.
    // Listing untracked files while `git add -u` rewrites the shadow is sound: git replaces an
    // index by rename, so the listing reads one whole version, and `add -u` only updates or
    // drops entries, which never changes which files on disk count as untracked.
    let (head, branch, index, last, listed, ignored) = thread::scope(|scope| -> Result<_> {
        // Ignored paths are listed against the real index, read-only: what counts as ignored
        // is the user's view, and it must not depend on what the shadow has picked up.
        let ignored = scope.spawn(|| match &opts.vault {
            Some(_) => git.exec(IGNORED, None).map(Some),
            None => Ok(None),
        });
        let head = scope.spawn(|| head_and_branch(&git));
        let index = scope.spawn(|| index_tree(wt, &git, &state));
        let last = scope.spawn(|| store::last_for_slug(&git, &wt.slug));
        let listed = scope.spawn(|| list_untracked(&sgit));
        let rebuilt = update_tracked(wt, &shadow, &sgit, &mut notes)?;
        let listed = match join(listed) {
            Ok(listed) if !rebuilt => listed,
            // The listing could not read the shadow, or read one that has since been rebuilt.
            _ => list_untracked(&sgit)?,
        };
        let (head, branch) = join(head)?;
        let ignored = join(ignored)?;
        Ok((head, branch, join(index)?, join(last)?, listed, ignored))
    })?;
    let (accepted, mut skipped) = classify(&wt.top, &listed, opts.max_file_bytes);
    add_paths(&sgit, &accepted, &mut skipped, &mut notes)?;
    let mut work_tree = sgit.text(["write-tree"])?;
    if let Some(index_tree) = &index.tree
        && add_staged_only(wt, &sgit, &work_tree, index_tree, &mut skipped, &mut notes)?
    {
        work_tree = sgit.text(["write-tree"])?;
    }
    skipped.sort();
    skipped.dedup();

    // The vault never stops a snapshot: what git holds is saved either way, and the message
    // says that the ignored files are not. The lock is held until the ref below exists: until
    // then nothing names the stored files, and a cleanup would remove them.
    let vault_lock = match &opts.vault {
        Some(_) => lock::vault(&state, Hold::Shared, VAULT_PATIENCE),
        None => Ok(None),
    };
    let saved = match (&opts.vault, ignored) {
        (Some(_), Some(_)) if !matches!(vault_lock, Ok(Some(_))) => {
            let why = match &vault_lock {
                Err(e) => e.to_string(),
                Ok(_) => "a cleanup was running".to_string(),
            };
            notes.push(format!("ignored files were not saved: {why}"));
            None
        }
        (Some(limits), Some(out)) if out.ok => {
            match Vault::at(&state).save(&git, &wt.top, &wt.slug, &out.stdout, limits) {
                Ok(saved) => saved,
                Err(e) => {
                    notes.push(format!("ignored files were not saved: {e}"));
                    None
                }
            }
        }
        (Some(_), Some(out)) => {
            notes.push(format!(
                "ignored files were not saved: {}",
                out.error_line()
            ));
            None
        }
        _ => None,
    };

    let key = dedupe_key(
        head.as_deref(),
        branch.as_deref(),
        &index,
        &work_tree,
        &progress,
        &skipped,
        saved.as_ref().map(|s| s.id.as_str()),
    );
    if !opts.force
        && let Some(last) = &last
        && last.trailer("Wt-Guard-Key") == Some(key.as_str())
    {
        return Ok(Outcome::Unchanged { id: last.id() });
    }

    // The index commit and the two counts for the message, again side by side.
    let (index_commit, changed, ahead) = thread::scope(|scope| -> Result<_> {
        let changed = scope.spawn(|| match &head {
            Some(head) => git
                .run(["diff-tree", "-r", "-z", "--name-only", head, &work_tree])
                .map(|out| count_nul(&out)),
            None => git
                .run(["ls-tree", "-r", "-z", "--name-only", &work_tree])
                .map(|out| count_nul(&out)),
        });
        let ahead = scope.spawn(|| match (&head, &branch) {
            (Some(_), Some(_)) => git.try_text(["rev-list", "--count", "@{upstream}..HEAD"]),
            _ => Ok(None),
        });
        let index_commit = commit_index(wt, &git, head.as_deref(), &index, &progress)?;
        Ok((index_commit, join(changed)?, join(ahead)?))
    })?;

    notes.extend(opts.note.clone());
    let mut message = format!("wt-guard: snapshot of {}\n", wt.slug);
    if !skipped.is_empty() {
        message.push_str("\nNot captured:\n");
        for s in &skipped {
            message.push_str(&format!("  {s}\n"));
        }
    }
    if !notes.is_empty() {
        message.push_str("\nNotes:\n");
        for note in &notes {
            message.push_str(&format!("  {}\n", one_line(note)));
        }
    }
    message.push('\n');
    let mut trailer =
        |key: &str, value: &str| message.push_str(&format!("{key}: {}\n", one_line(value)));
    trailer("Wt-Guard-Version", env!("CARGO_PKG_VERSION"));
    trailer("Worktree", &wt.top.to_string_lossy());
    trailer("Branch", branch.as_deref().unwrap_or("(detached)"));
    trailer("Head", head.as_deref().unwrap_or("none"));
    trailer("Index", &index_commit);
    trailer("Index-State", index.state.as_str());
    if !progress.labels.is_empty() {
        trailer("In-Progress", &progress.labels.join(","));
    }
    trailer("Trigger", &opts.trigger);
    let session = opts.session.clone().or_else(|| {
        std::env::var_os(agent_session::SESSION_VAR).map(|s| s.to_string_lossy().into_owned())
    });
    if let Some(session) = &session {
        trailer("Session", session);
    }
    if let Some(ahead) = &ahead {
        trailer("Ahead", ahead);
    }
    trailer("Changed", &changed.to_string());
    trailer("Skipped", &skipped.len().to_string());
    if let Some(saved) = &saved {
        trailer("Vault", &saved.id);
        trailer("Vault-Files", &saved.manifest.items.len().to_string());
        trailer("Vault-Left", &saved.manifest.left.len().to_string());
    }
    trailer("Wt-Guard-Key", &key);

    let mut args = vec![
        "commit-tree".to_string(),
        "--no-gpg-sign".to_string(),
        work_tree,
    ];
    for parent in head.iter().chain([&index_commit]) {
        args.push("-p".to_string());
        args.push(parent.clone());
    }
    args.extend(["-F".to_string(), "-".to_string()]);
    let commit_id = commit(&git, &args, &message)?;

    // `--force` twice within one second with nothing changed in between: git produced the
    // very same commit, and it is already kept. A second ref to it would add nothing.
    if let Some(last) = &last
        && last.commit == commit_id
    {
        return Ok(Outcome::Unchanged { id: last.id() });
    }

    // The ref is what keeps the snapshot. An empty old value means "create only", so two
    // snapshots can never overwrite each other.
    let short = &commit_id[..commit_id.len().min(7)];
    let refname = format!(
        "{}/{}/{}-{short}",
        store::REF_PREFIX,
        wt.slug,
        utc_stamp_micros(since_epoch())
    );
    git.run(["update-ref", &refname, &commit_id, ""])?;

    drop(vault_lock);
    drop(lock);
    Ok(Outcome::Created(Created {
        id: format!("s_{short}"),
        commit: commit_id,
        refname,
        changed,
        skipped,
        index_state: index.state,
        notes,
        vault: saved.map(|s| (s.manifest.items.len(), s.manifest.left.len())),
    }))
}

/// Ignored paths, with a directory in which everything is ignored as one entry. Without
/// `--directory` a `node_modules` alone is tens of thousands of lines (experiment E6).
const IGNORED: [&str; 6] = [
    "ls-files",
    "-z",
    "--others",
    "--ignored",
    "--exclude-standard",
    "--directory",
];

/// Waits for a step that ran beside the others.
fn join<T>(handle: thread::ScopedJoinHandle<'_, Result<T>>) -> Result<T> {
    handle
        .join()
        .unwrap_or_else(|_| Err(Error::new("internal error: a snapshot step panicked")))
}

/// HEAD's commit and the branch it is on. There is no commit before the first one, and no
/// branch while HEAD is detached.
fn head_and_branch(git: &Git) -> Result<(Option<String>, Option<String>)> {
    let short = |full: &str| full.strip_prefix("refs/heads/").unwrap_or(full).to_string();
    let out = git.exec(
        ["rev-parse", "HEAD^{commit}", "--symbolic-full-name", "HEAD"],
        None,
    )?;
    let text = out.text();
    let mut lines = text.lines();
    if let (true, Some(head)) = (out.ok, lines.next())
        && head.len() >= 40
        && head.bytes().all(|b| b.is_ascii_hexdigit())
    {
        // A detached HEAD has no other name than `HEAD`.
        let branch = lines.next().filter(|name| *name != "HEAD").map(short);
        return Ok((Some(head.to_string()), branch));
    }
    // No commit yet. The branch already has its name.
    let branch = git.try_text(["symbolic-ref", "-q", "HEAD"])?;
    Ok((None, branch.as_deref().map(short)))
}

/// The index commit. Commits that an operation in progress depends on (the other side of a
/// merge, say) become its extra parents, so they stay reachable if their branch goes away.
/// They must not be parents of the snapshot commit: `git stash` reads a third parent there
/// as untracked files.
fn commit_index(
    wt: &Worktree,
    git: &Git,
    head: Option<&str>,
    index: &IndexTree,
    progress: &Progress,
) -> Result<String> {
    let tree = match (&index.tree, head) {
        (Some(tree), _) => tree.clone(),
        (None, Some(head)) => git.text(["rev-parse", &format!("{head}^{{tree}}")])?,
        (None, None) => String::from_utf8_lossy(&git.run_stdin(["mktree"], b"")?)
            .trim()
            .to_string(),
    };
    let mut args = vec!["commit-tree".to_string(), "--no-gpg-sign".to_string(), tree];
    let extra = progress.commits.iter().map(String::as_str);
    for parent in head.into_iter().chain(extra.filter(|c| Some(*c) != head)) {
        args.push("-p".to_string());
        args.push(parent.to_string());
    }
    args.extend(["-F".to_string(), "-".to_string()]);
    let mut message = format!("wt-guard: index of {}\n", wt.slug);
    if let Some(listing) = &index.unmerged {
        message.push_str(&format!(
            "\nUnmerged entries (git ls-files -u):\n{listing}\n"
        ));
    }
    commit(git, &args, &message)
}

struct IndexTree {
    tree: Option<String>,
    state: IndexState,
    /// `git ls-files -u` output when the index has conflict entries.
    unmerged: Option<String>,
}

/// The index as a tree, written from a private copy of the real index.
fn index_tree(wt: &Worktree, git: &Git, state: &Path) -> Result<IndexTree> {
    let unreadable = IndexTree {
        tree: None,
        state: IndexState::Unreadable,
        unmerged: None,
    };
    let dir = state.join("tmp");
    fs::create_dir_all(&dir)?;
    let copy = TempFile(dir.join(format!("{}.{}.index", wt.slug, std::process::id())));
    if shadow::copy_index(&wt.real_index(), &copy.0).is_err() {
        return Ok(unreadable);
    }
    let igit = git.with_index(&copy.0);
    let out = igit.exec(["write-tree"], None)?;
    if out.ok {
        return Ok(IndexTree {
            tree: Some(out.text()),
            state: IndexState::Clean,
            unmerged: None,
        });
    }
    // `write-tree` refuses an index with conflict entries (experiment E3a).
    match igit.try_text(["ls-files", "-u"])? {
        Some(listing) if !listing.is_empty() => Ok(IndexTree {
            tree: None,
            state: IndexState::Unmerged,
            unmerged: Some(listing),
        }),
        _ => Ok(unreadable),
    }
}

/// Brings entries the shadow already knows up to date: edits and deletions. Returns whether
/// the shadow had to be rebuilt.
fn update_tracked(
    wt: &Worktree,
    shadow: &Shadow,
    sgit: &Git,
    notes: &mut Vec<String>,
) -> Result<bool> {
    // `--ignore-errors`: one unreadable file must not stop the others from being saved.
    const ADD: [&str; 5] = ["add", "-u", "--ignore-errors", "--", "."];
    let mut out = sgit.exec(ADD, None)?;
    if out.ok {
        return Ok(false);
    }
    let mut rebuilt = false;
    if !sgit.ok(["ls-files"])? {
        // Git cannot read the shadow at all. Rebuild it, from nothing if the real index is
        // unreadable too. Otherwise the failure is about single files, and the shadow stays.
        if shadow.seed(wt).is_err() {
            shadow.clear()?;
        }
        rebuilt = true;
        out = sgit.exec(ADD, None)?;
    }
    if !out.ok {
        notes.push(format!(
            "some tracked files could not be read: {}",
            out.error_line()
        ));
    }
    Ok(rebuilt)
}

/// Files on disk that the shadow does not know and that are not ignored, NUL-separated.
fn list_untracked(sgit: &Git) -> Result<Vec<u8>> {
    sgit.run(["ls-files", "-z", "--others", "--exclude-standard"])
}

/// Sorts the paths the shadow does not know yet into those to add and those to leave out.
fn classify<'a>(
    top: &Path,
    listed: &'a [u8],
    max_file_bytes: u64,
) -> (Vec<&'a [u8]>, Vec<Skipped>) {
    let mut accepted = Vec::new();
    let mut skipped = Vec::new();
    for path in listed.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let skip = |reason| Skipped {
            path: lossy(path),
            reason,
        };
        // Git lists an untracked repository as one entry with a trailing slash. Adding it
        // would store only a commit id, and fails outright when it has no commits (E3b, E3c).
        if path.ends_with(b"/") {
            skipped.push(skip(Reason::NestedRepo));
            continue;
        }
        // A file that vanished since the listing is simply gone; agents delete temp files.
        let full = top.join(OsStr::from_bytes(path));
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        let kind = meta.file_type();
        if kind.is_symlink() {
            accepted.push(path);
        } else if !kind.is_file() {
            skipped.push(skip(Reason::Special));
        } else if meta.len() > max_file_bytes {
            skipped.push(skip(Reason::LargeFile(meta.len())));
        } else if File::open(&full).is_err() {
            // Known now, so git is not handed a batch that this one file would fail.
            skipped.push(skip(Reason::Unreadable));
        } else {
            accepted.push(path);
        }
    }
    (accepted, skipped)
}

/// Adds paths to the shadow index. A path that git refuses is reported, not fatal.
fn add_paths(
    sgit: &Git,
    paths: &[&[u8]],
    skipped: &mut Vec<Skipped>,
    notes: &mut Vec<String>,
) -> Result<()> {
    // `--remove` makes a file that vanished in the meantime a no-op instead of an error.
    // `--replace` lets a new file take the place of a directory the shadow still lists, and
    // the other way round.
    const UPDATE: [&str; 6] = [
        "update-index",
        "--add",
        "--remove",
        "--replace",
        "-z",
        "--stdin",
    ];
    let mut refused: Vec<&[u8]> = Vec::new();
    let mut said: Vec<u8> = Vec::new();
    // One call for all of them: every call reads and rewrites the whole index.
    let mut attempt = |batch: &[&[u8]]| -> Result<bool> {
        let mut input = Vec::new();
        for path in batch {
            input.extend_from_slice(path);
            input.push(0);
        }
        let out = sgit.exec(UPDATE, Some(&input))?;
        if out.ok {
            said.extend_from_slice(&out.stderr);
        }
        Ok(out.ok)
    };
    isolate_refused(paths, &mut attempt, &mut refused)?;

    // Git leaves out a path it considers unsafe (a symlink named `.gitmodules`, a `.git`
    // look-alike) with one line on standard error and still reports success. Left unread,
    // that file would be missing from the snapshot without a word (found by a probe).
    for line in said.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        match line.strip_prefix(b"Ignoring path ") {
            Some(path) if paths.contains(&path) => refused.push(path),
            _ => {
                let note = format!("git, while adding files: {}", lossy(line));
                if !notes.contains(&note) {
                    notes.push(note);
                }
            }
        }
    }
    skipped.extend(refused.into_iter().map(|path| Skipped {
        path: lossy(path),
        reason: Reason::Refused,
    }));
    Ok(())
}

/// Runs `attempt` on all the paths. A refused batch has changed nothing, so it is halved
/// until each refused path stands alone; one bad path among a thousand costs about twenty
/// attempts, not a thousand.
fn isolate_refused<'a>(
    paths: &[&'a [u8]],
    attempt: &mut dyn FnMut(&[&'a [u8]]) -> Result<bool>,
    refused: &mut Vec<&'a [u8]>,
) -> Result<()> {
    if paths.is_empty() || attempt(paths)? {
        return Ok(());
    }
    if let [path] = paths {
        refused.push(path);
        return Ok(());
    }
    let (left, right) = paths.split_at(paths.len() / 2);
    isolate_refused(left, attempt, refused)?;
    isolate_refused(right, attempt, refused)
}

/// Adds files that are in the real index but that the shadow missed: an ignored file staged
/// with `git add -f`, or anything staged after the shadow had classified it as skipped.
/// What the user chose to track is always captured. Returns whether the shadow changed.
fn add_staged_only(
    wt: &Worktree,
    sgit: &Git,
    work_tree: &str,
    index_tree: &str,
    skipped: &mut Vec<Skipped>,
    notes: &mut Vec<String>,
) -> Result<bool> {
    let only_in_index = sgit.run([
        "diff-tree",
        "-r",
        "-z",
        "--name-only",
        "--diff-filter=A",
        work_tree,
        index_tree,
    ])?;
    let mut paths: Vec<&[u8]> = Vec::new();
    for path in only_in_index.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let full = wt.top.join(OsStr::from_bytes(path));
        let Ok(meta) = full.symlink_metadata() else {
            continue;
        };
        let kind = meta.file_type();
        if kind.is_file() || kind.is_symlink() || (kind.is_dir() && full.join(".git").exists()) {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Ok(false);
    }
    let before = skipped.len();
    add_paths(sgit, &paths, skipped, notes)?;
    let failed: Vec<String> = skipped[before..].iter().map(|s| s.path.clone()).collect();
    let added: Vec<String> = paths
        .iter()
        .map(|p| lossy(p))
        .filter(|p| !failed.contains(p))
        .collect();
    let mut position = 0;
    skipped.retain(|s| {
        let earlier = position < before;
        position += 1;
        !(earlier && added.iter().any(|a| a == s.path.trim_end_matches('/')))
    });
    Ok(true)
}

struct Progress {
    labels: Vec<&'static str>,
    commits: Vec<String>,
}

/// Operations git is in the middle of, and the commits they need to be resumed.
fn in_progress(git: &Git, git_dir: &Path) -> Result<Progress> {
    let mut candidates: Vec<String> = Vec::new();
    let mut read_ids = |name: &str| match fs::read_to_string(git_dir.join(name)) {
        Ok(text) => {
            candidates.extend(
                text.split_whitespace()
                    .filter(|w| w.len() >= 40 && w.bytes().all(|b| b.is_ascii_hexdigit()))
                    .map(str::to_string),
            );
            true
        }
        Err(_) => false,
    };
    let mut labels = Vec::new();
    if read_ids("MERGE_HEAD") {
        labels.push("merge");
    }
    if read_ids("CHERRY_PICK_HEAD") {
        labels.push("cherry-pick");
    }
    if read_ids("REVERT_HEAD") {
        labels.push("revert");
    }
    if git_dir.join("rebase-merge").is_dir() || git_dir.join("rebase-apply").is_dir() {
        labels.push("rebase");
        for file in [
            "rebase-merge/orig-head",
            "rebase-merge/onto",
            "rebase-apply/orig-head",
            "rebase-apply/onto",
        ] {
            read_ids(file);
        }
    }
    if git_dir.join("BISECT_LOG").exists() {
        labels.push("bisect");
    }
    let mut commits = Vec::new();
    for id in candidates {
        if !commits.contains(&id) && git.ok(["cat-file", "-e", &format!("{id}^{{commit}}")])? {
            commits.push(id);
        }
    }
    Ok(Progress { labels, commits })
}

/// One value for everything a snapshot records. Two snapshots with the same key would be
/// identical, so the second is skipped. HEAD and the branch are part of it: after a commit
/// the working tree is unchanged, but the new commit still has to be anchored (experiment E2c).
fn dedupe_key(
    head: Option<&str>,
    branch: Option<&str>,
    index: &IndexTree,
    work_tree: &str,
    progress: &Progress,
    skipped: &[Skipped],
    vault: Option<&str>,
) -> String {
    let index_part = match (&index.tree, &index.unmerged) {
        (Some(tree), _) => tree.clone(),
        (None, Some(listing)) => fingerprint(listing.as_bytes()),
        (None, None) => "-".to_string(),
    };
    let mut material = String::from("wt-guard key v2\n");
    material.push_str(&format!("head {}\n", head.unwrap_or("none")));
    material.push_str(&format!("branch {}\n", branch.unwrap_or("(detached)")));
    material.push_str(&format!("index {} {index_part}\n", index.state.as_str()));
    material.push_str(&format!("work {work_tree}\n"));
    material.push_str(&format!("state {}\n", progress.labels.join(",")));
    for s in skipped {
        material.push_str(&format!("skip {} {}\n", s.reason.label(), s.path));
    }
    // Only when there is one, so a worktree without ignored files keeps the key it had.
    if let Some(manifest) = vault {
        material.push_str(&format!("vault {manifest}\n"));
    }
    fingerprint(material.as_bytes())
}

fn commit(git: &Git, args: &[String], message: &str) -> Result<String> {
    let out = git.run_stdin(args, message.as_bytes())?;
    let id = String::from_utf8_lossy(&out).trim().to_string();
    if id.len() < 40 {
        return Err(Error::new("git commit-tree returned no commit id"));
    }
    Ok(id)
}

fn count_nul(bytes: &[u8]) -> usize {
    bytes.iter().filter(|b| **b == 0).count()
}

fn lossy(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

fn one_line(text: &str) -> String {
    text.replace(['\n', '\r'], " ")
}

/// A scratch file that is removed when it goes out of scope, with any lock git left beside it.
struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
        let _ = fs::remove_file(with_suffix(&self.0, ".lock"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Stands in for git: refuses every batch that holds one of the bad paths.
    fn isolate(paths: &[&'static [u8]], bad: &[&[u8]]) -> (Vec<Vec<u8>>, usize, Vec<Vec<u8>>) {
        let mut attempts = 0;
        let mut taken: Vec<Vec<u8>> = Vec::new();
        let mut refused = Vec::new();
        let mut attempt = |batch: &[&[u8]]| -> Result<bool> {
            attempts += 1;
            if batch.iter().any(|p| bad.contains(p)) {
                return Ok(false);
            }
            taken.extend(batch.iter().map(|p| p.to_vec()));
            Ok(true)
        };
        isolate_refused(paths, &mut attempt, &mut refused).unwrap();
        let refused = refused.into_iter().map(<[u8]>::to_vec).collect();
        (refused, attempts, taken)
    }

    #[test]
    fn a_refused_batch_is_halved_until_the_bad_paths_stand_alone() {
        let names: Vec<String> = (0..1000).map(|i| format!("f{i:04}")).collect();
        let leaked: &'static [String] = Box::leak(names.into_boxed_slice());
        let paths: Vec<&'static [u8]> = leaked.iter().map(|n| n.as_bytes()).collect();

        let (refused, attempts, taken) = isolate(&paths, &[]);
        assert!(refused.is_empty());
        assert_eq!(attempts, 1, "one call when nothing is wrong");
        assert_eq!(taken.len(), 1000);

        let (refused, attempts, taken) = isolate(&paths, &[b"f0421"]);
        assert_eq!(refused, vec![b"f0421".to_vec()]);
        assert!(
            attempts <= 21,
            "{attempts} attempts for one bad path in a thousand"
        );
        assert_eq!(taken.len(), 999, "every other path is still added, once");

        let (refused, _, taken) = isolate(&paths, &[b"f0000", b"f0999", b"f0500"]);
        assert_eq!(refused.len(), 3);
        assert_eq!(taken.len(), 997);

        let (refused, attempts, _) = isolate(&[], &[]);
        assert!(refused.is_empty());
        assert_eq!(attempts, 0, "nothing to add, nothing to run");
    }
}
