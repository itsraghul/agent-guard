//! Putting a snapshot back, as a new worktree. Verified in experiment E2a.
//!
//! Restore only ever writes into a directory that is new or empty. It never changes an
//! existing worktree, so it cannot overwrite newer work.
//!
//! Ignored files come back from the vault after the worktree itself. A problem there is
//! reported and does not undo the rest: what git held is restored either way.

use crate::error::{Context, Result, bail};
use crate::git::Git;
use crate::lock::{self, Hold};
use crate::repo::Worktree;
use crate::store::Record;
use crate::vault::Vault;
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub struct Options {
    pub to: PathBuf,
    /// Branch to create at the restored commit. Default: `wt-restored/<worktree name>`.
    pub branch: Option<String>,
    pub dry_run: bool,
}

/// Restores `rec` and returns the lines to show the user.
pub fn restore(repo: &Worktree, rec: &Record, opts: &Options) -> Result<Vec<String>> {
    let git = repo.git();
    let to = absolute(&opts.to)?;
    check_target(&to)?;

    let head = rec
        .trailer("Head")
        .filter(|h| *h != "none")
        .map(str::to_string);
    // A snapshot taken before the first commit has no HEAD to go back to. The snapshot
    // commit itself is the closest base.
    let base = head.clone().unwrap_or_else(|| rec.commit.clone());
    let index_state = rec.trailer("Index-State").unwrap_or("clean");
    let index = rec
        .trailer("Index")
        .filter(|_| index_state == "clean")
        .map(str::to_string);
    let branch = pick_branch(&git, rec, opts.branch.as_deref())?;
    let notes = caveats(rec, head.is_some(), index_state);

    if opts.dry_run {
        let changed = rec.trailer("Changed").unwrap_or("?");
        let mut lines = vec![
            format!(
                "would: git worktree add --detach {} {}",
                to.display(),
                short(&base)
            ),
            format!("would: check out the snapshot tree ({changed} changed or untracked files)"),
            match &index {
                Some(_) => "would: reset the index to what was staged".to_string(),
                None => "would: leave the index at the base commit".to_string(),
            },
            format!("would: create branch {branch}"),
        ];
        if let Some(files) = rec.trailer("Vault-Files").filter(|n| *n != "0") {
            lines.push(format!(
                "would: copy {files} ignored file(s) from the vault"
            ));
        }
        lines.extend(notes);
        return Ok(lines);
    }

    // A cleanup must not remove the ignored files while they are being copied. Asked for before
    // anything is created, so there is nothing to undo when the answer is no.
    let _vault_lock = match (rec.trailer("Vault"), repo.state_dir()) {
        (Some(_), Ok(state)) => {
            let Some(lock) = lock::vault(&state, Hold::Shared, Duration::from_secs(10))? else {
                return bail("a cleanup is running in this repository; try again when it is done");
            };
            Some(lock)
        }
        _ => None,
    };

    let mut add: Vec<OsString> = ["worktree", "add", "--detach", "--no-checkout"]
        .map(OsString::from)
        .to_vec();
    add.push(to.clone().into_os_string());
    add.push(OsString::from(&base));
    git.run(&add)?;

    // From here on a failure leaves the new directory in place for inspection. wt-guard
    // does not delete.
    let target = Git::at(&to);
    target
        .run([
            "read-tree",
            "-u",
            "--reset",
            &format!("{}^{{tree}}", rec.commit),
        ])
        .context("the worktree was created but its files could not be checked out")?;
    // Second pass: only the index changes, so staged and unstaged come back as they were.
    let index_tree = format!("{}^{{tree}}", index.as_deref().unwrap_or(&base));
    target.run(["read-tree", &index_tree])?;
    target.run(["branch", "--no-track", &branch, &base])?;
    target.run([
        "symbolic-ref",
        "-m",
        "wt-guard restore",
        "HEAD",
        &format!("refs/heads/{branch}"),
    ])?;

    let mut lines = vec![format!(
        "restored {} to {} (branch {branch})",
        rec.id(),
        to.display()
    )];
    lines.extend(ignored_files(repo, &git, rec, &to));
    lines.extend(notes);
    Ok(lines)
}

/// Brings back the ignored files the snapshot saved, and says what happened to them.
fn ignored_files(repo: &Worktree, git: &Git, rec: &Record, to: &Path) -> Vec<String> {
    let Some(id) = rec.trailer("Vault") else {
        return Vec::new();
    };
    let saved = rec.trailer("Vault-Files").unwrap_or("0");
    let mut lines = Vec::new();
    let outcome = repo.state_dir().and_then(|state| {
        let vault = Vault::at(&state);
        match vault.load(id)? {
            Some(manifest) => vault.restore(git, &manifest, to).map(Some),
            None => Ok(None),
        }
    });
    match outcome {
        Ok(Some(done)) => {
            if done.written > 0 {
                lines.push(format!(
                    "restored {} ignored file(s) from the vault",
                    done.written
                ));
            }
            if done.present > 0 {
                lines.push(format!(
                    "note: {} ignored path(s) were already in place and were left as they are",
                    done.present
                ));
            }
            lines.extend(done.problems.into_iter().map(|p| format!("note: {p}")));
        }
        Ok(None) if saved != "0" => lines.push(format!(
            "note: {saved} ignored file(s) were saved with this snapshot, but its vault is not on this machine; they are not restored"
        )),
        Ok(None) => {}
        Err(e) => lines.push(format!("note: ignored files were not restored: {e}")),
    }
    if let Some(left) = rec.trailer("Vault-Left").filter(|n| *n != "0") {
        lines.push(format!(
            "note: {left} ignored path(s) were not saved; see `wt-guard show {}`",
            rec.id()
        ));
    }
    lines
}

fn caveats(rec: &Record, has_head: bool, index_state: &str) -> Vec<String> {
    let mut notes = Vec::new();
    if !has_head {
        notes.push("note: the snapshot was taken before the first commit, so the new branch starts at the snapshot commit".to_string());
    }
    match (index_state, rec.trailer("In-Progress")) {
        ("unmerged", what) => notes.push(format!(
            "note: a {} had stopped on conflicts; the files come back with their conflict markers, the operation does not",
            what.unwrap_or("merge")
        )),
        (_, Some(what)) => notes.push(format!("note: a {what} was in progress; it is not resumed")),
        _ => {}
    }
    if index_state == "unreadable" {
        notes.push(
            "note: the index could not be read when the snapshot was taken; nothing is staged"
                .to_string(),
        );
    }
    let skipped = rec
        .trailer("Skipped")
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    if skipped > 0 {
        notes.push(format!(
            "note: {skipped} path(s) were not in the snapshot; see `wt-guard show {}`",
            rec.id()
        ));
    }
    notes
}

fn check_target(to: &Path) -> Result<()> {
    if !to.exists() {
        return Ok(());
    }
    if !to.is_dir() {
        return bail(format!("{} exists and is not a directory", to.display()));
    }
    let mut entries = std::fs::read_dir(to).context(format!("cannot read {}", to.display()))?;
    if entries.next().is_some() {
        return bail(format!(
            "{} is not empty; restore only writes into a new or empty directory",
            to.display()
        ));
    }
    Ok(())
}

fn pick_branch(git: &Git, rec: &Record, wanted: Option<&str>) -> Result<String> {
    let exists = |name: &str| {
        git.ok([
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ])
    };
    if let Some(name) = wanted {
        if !git.ok(["check-ref-format", "--branch", name])? {
            return bail(format!("'{name}' is not a valid branch name"));
        }
        if exists(name)? {
            return bail(format!(
                "branch {name} already exists; choose another with --branch"
            ));
        }
        return Ok(name.to_string());
    }
    let name: String = rec
        .worktree()
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| rec.slug.clone())
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = if name.trim_matches('-').is_empty() {
        rec.slug.clone()
    } else {
        name
    };
    for n in 1..1000 {
        let candidate = if n == 1 {
            format!("wt-restored/{name}")
        } else {
            format!("wt-restored/{name}-{n}")
        };
        if !exists(&candidate)? {
            return Ok(candidate);
        }
    }
    bail("could not find a free branch name; pass --branch")
}

/// An absolute path without `.` or `..`, for a target that may not exist yet.
fn absolute(path: &Path) -> Result<PathBuf> {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("cannot read the current directory")?
            .join(path)
    };
    // Resolve through the parent when it exists, so symlinks are followed the way git will.
    if let (Some(parent), Some(name)) = (joined.parent(), joined.file_name())
        && let Ok(parent) = parent.canonicalize()
    {
        return Ok(parent.join(name));
    }
    let mut clean = PathBuf::new();
    for part in joined.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    Ok(clean)
}

fn short(id: &str) -> &str {
    &id[..id.len().min(7)]
}
