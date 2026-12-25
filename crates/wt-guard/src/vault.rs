//! The vault: gitignored files, saved beside a snapshot and outside git.
//!
//! A snapshot commit holds what git would track. Files such as `.env` are ignored on purpose
//! and are the first thing lost with a worktree, so they are copied here instead. They are
//! kept out of the object database because refs can be pushed (`git push --mirror` sends
//! every ref), and a secret must not travel that way.
//!
//! Layout, under `<state>/vault/` (mode 0700):
//! - `objects/ab/cdef…`  file contents, named by the id `git hash-object` gives them. The
//!   same content is stored once, whichever worktree or snapshot it came from.
//! - `manifests/<id>`    one text file per distinct set of saved files: paths, modes, ids,
//!   and what was left out and why. A snapshot names its manifest in the `Vault` trailer.
//! - `cache/<worktree>`  what each file looked like when it was last hashed.
//! - `tmp/`              copies on their way into `objects/`.

use crate::error::{Context, Error, Result, bail};
use crate::git::Git;
use crate::util::fingerprint;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// What the vault takes. The defaults are the spec's.
#[derive(Clone, Debug)]
pub struct Limits {
    pub max_file_bytes: u64,
    pub max_total_bytes: u64,
    pub max_files: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits {
            max_file_bytes: 5 * 1024 * 1024,
            max_total_bytes: 50 * 1024 * 1024,
            max_files: 2_000,
        }
    }
}

/// Ignored directories that are rebuilt from other files and are too big to copy on every
/// snapshot. They are never walked, only reported. Everything else that is ignored is saved,
/// within the limits: a list of what to keep cannot know every project's scratch directory.
const HEAVY_DIRS: &[&str] = &[
    "node_modules",
    "bower_components",
    "target",
    "dist",
    "build",
    "coverage",
    "DerivedData",
    "Pods",
    ".next",
    ".nuxt",
    ".svelte-kit",
    ".angular",
    ".turbo",
    ".parcel-cache",
    ".cache",
    ".gradle",
    ".terraform",
    ".direnv",
    ".venv",
    "venv",
    ".tox",
    "__pycache__",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
];

/// Files that go in first when a limit is reached: the ones nothing can regenerate.
fn comes_first(path: &[u8]) -> bool {
    let name = path.rsplit(|b| *b == b'/').next().unwrap_or(path);
    name == b".env" || name.starts_with(b".env.") || name.ends_with(b".local")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    File {
        path: Vec<u8>,
        /// Permission bits, so a 0600 secret comes back 0600.
        mode: u32,
        size: u64,
        id: String,
    },
    Link {
        path: Vec<u8>,
        target: Vec<u8>,
    },
}

impl Item {
    pub fn path(&self) -> &[u8] {
        match self {
            Item::File { path, .. } | Item::Link { path, .. } => path,
        }
    }
}

/// An ignored path that was not saved.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Left {
    pub path: Vec<u8>,
    pub reason: String,
}

impl std::fmt::Display for Left {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, lossy(&self.path))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Manifest {
    pub items: Vec<Item>,
    pub left: Vec<Left>,
}

const HEADER: &[u8] = b"wt-guard vault 1";

impl Manifest {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty() && self.left.is_empty()
    }

    /// One line per entry, fields separated by tabs. Paths are bytes; the few that would
    /// break a line are written as `%XX`.
    pub fn encode(&self) -> Vec<u8> {
        let mut out = HEADER.to_vec();
        out.push(b'\n');
        for item in &self.items {
            match item {
                Item::File {
                    path,
                    mode,
                    size,
                    id,
                } => {
                    out.extend_from_slice(format!("f\t{mode:o}\t{size}\t{id}\t").as_bytes());
                    out.extend_from_slice(&escape(path));
                }
                Item::Link { path, target } => {
                    out.extend_from_slice(b"l\t");
                    out.extend_from_slice(&escape(target));
                    out.push(b'\t');
                    out.extend_from_slice(&escape(path));
                }
            }
            out.push(b'\n');
        }
        for left in &self.left {
            out.extend_from_slice(b"x\t");
            out.extend_from_slice(&escape(left.reason.as_bytes()));
            out.push(b'\t');
            out.extend_from_slice(&escape(&left.path));
            out.push(b'\n');
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Manifest> {
        let mut lines = bytes.split(|b| *b == b'\n');
        if lines.next() != Some(HEADER) {
            return bail("not a vault manifest this version can read");
        }
        let bad = || Error::new("the vault manifest is damaged");
        let text = |field: &[u8]| String::from_utf8(field.to_vec()).map_err(|_| bad());
        let mut manifest = Manifest::default();
        for line in lines.filter(|l| !l.is_empty()) {
            let fields: Vec<&[u8]> = line.split(|b| *b == b'\t').collect();
            match fields.as_slice() {
                [b"f", mode, size, id, path] => manifest.items.push(Item::File {
                    path: unescape(path).ok_or_else(bad)?,
                    mode: u32::from_str_radix(&text(mode)?, 8).map_err(|_| bad())?,
                    size: text(size)?.parse().map_err(|_| bad())?,
                    id: text(id)?,
                }),
                [b"l", target, path] => manifest.items.push(Item::Link {
                    path: unescape(path).ok_or_else(bad)?,
                    target: unescape(target).ok_or_else(bad)?,
                }),
                [b"x", reason, path] => manifest.left.push(Left {
                    path: unescape(path).ok_or_else(bad)?,
                    reason: text(&unescape(reason).ok_or_else(bad)?)?,
                }),
                _ => return Err(bad()),
            }
        }
        Ok(manifest)
    }

    /// Names the manifest file and goes into the snapshot's dedupe key: a change to any
    /// saved file, mode, or left-out path changes it.
    pub fn id(&self) -> String {
        fingerprint(&self.encode())
    }

    pub fn files(&self) -> usize {
        self.items.len()
    }
}

fn escape(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for &b in bytes {
        if b == b'%' || b < 0x20 || b == 0x7f {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        } else {
            out.push(b);
        }
    }
    out
}

fn unescape(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut rest = bytes;
    while let [first, tail @ ..] = rest {
        if *first == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            out.push(*first);
            rest = tail;
        }
    }
    Some(out)
}

fn lossy(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// `5 MiB`, `512 KiB`, `40 bytes`.
pub fn human(bytes: u64) -> String {
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= 1024 && bytes.is_multiple_of(1024) {
        format!("{} KiB", bytes / 1024)
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} bytes")
    }
}

/// A file or symlink that is to be saved, as it looked when it was found.
#[derive(Clone, Debug)]
struct Candidate {
    path: Vec<u8>,
    link: bool,
    size: u64,
    mode: u32,
    stamp: Stamp,
}

/// What must be equal for a file to count as unchanged since it was last hashed. The change
/// time is part of it because, unlike the modification time, a copy cannot set it back.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Stamp {
    size: u64,
    mtime: (i64, i64),
    ctime: (i64, i64),
    ino: u64,
}

impl Candidate {
    fn from(path: Vec<u8>, meta: &fs::Metadata) -> Candidate {
        Candidate {
            path,
            link: meta.file_type().is_symlink(),
            size: meta.len(),
            mode: meta.permissions().mode() & 0o7777,
            stamp: Stamp {
                size: meta.len(),
                mtime: (meta.mtime(), meta.mtime_nsec()),
                ctime: (meta.ctime(), meta.ctime_nsec()),
                ino: meta.ino(),
            },
        }
    }
}

fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut path = dir.to_vec();
    path.push(b'/');
    path.extend_from_slice(name);
    path
}

fn on_disk(top: &Path, rel: &[u8]) -> PathBuf {
    top.join(OsStr::from_bytes(rel))
}

fn is_heavy(name: &[u8]) -> bool {
    HEAVY_DIRS.iter().any(|heavy| heavy.as_bytes() == name)
}

/// The part of `rel` up to and including its first heavy directory, if it has one.
/// `dirs_only` leaves the last component out of the test: it is a file's own name.
fn heavy_prefix(rel: &[u8], dirs_only: bool) -> Option<Vec<u8>> {
    let parts: Vec<&[u8]> = rel.split(|b| *b == b'/').collect();
    let tested = if dirs_only {
        parts.len().saturating_sub(1)
    } else {
        parts.len()
    };
    let at = parts.iter().take(tested).position(|part| is_heavy(part))?;
    let mut prefix = parts[..=at].join(&b'/');
    prefix.push(b'/');
    Some(prefix)
}

fn left(path: Vec<u8>, reason: impl Into<String>) -> Left {
    Left {
        path,
        reason: reason.into(),
    }
}

fn dir_path(rel: &[u8]) -> Vec<u8> {
    let mut path = rel.to_vec();
    path.push(b'/');
    path
}

/// Decides what to save from git's listing of ignored paths (`git ls-files --others
/// --ignored --exclude-standard --directory`, NUL-separated; an entry ending in `/` is a
/// directory in which everything is ignored).
fn select(top: &Path, listing: &[u8], limits: &Limits) -> (Vec<Candidate>, Vec<Left>) {
    let mut found: Vec<Candidate> = Vec::new();
    let mut out: BTreeSet<Left> = BTreeSet::new();
    for raw in listing.split(|b| *b == 0).filter(|p| !p.is_empty()) {
        let (rel, is_dir) = match raw.strip_suffix(b"/") {
            Some(rel) => (rel, true),
            None => (raw, false),
        };
        if let Some(prefix) = heavy_prefix(rel, !is_dir) {
            out.insert(left(prefix, "heavy directory"));
            continue;
        }
        if !is_dir {
            consider(top, rel.to_vec(), &mut found, &mut out);
            continue;
        }
        if on_disk(top, rel).join(".git").symlink_metadata().is_ok() {
            out.insert(left(dir_path(rel), "nested repo"));
            continue;
        }
        // A directory nobody listed as heavy can still be huge. Stop counting at the limit
        // and take nothing from it, so a snapshot never spends its time walking one.
        let mut inside = Vec::new();
        let mut inside_out = BTreeSet::new();
        let mut budget = limits.max_files;
        if walk(top, rel, &mut inside, &mut inside_out, &mut budget) {
            found.append(&mut inside);
            out.append(&mut inside_out);
        } else {
            let reason = format!("more than {} files", limits.max_files);
            out.insert(left(dir_path(rel), reason));
        }
    }

    // Under a limit, what cannot be regenerated goes in first; after that, path order, so
    // the same files are chosen every time.
    found.sort_by(|a, b| (!comes_first(&a.path), &a.path).cmp(&(!comes_first(&b.path), &b.path)));
    let mut kept = Vec::new();
    let (mut total, mut over_count, mut over_total) = (0u64, 0usize, 0usize);
    for c in found {
        if !c.link && c.size > limits.max_file_bytes {
            let reason = format!("larger than {}", human(limits.max_file_bytes));
            out.insert(left(c.path, reason));
        } else if kept.len() >= limits.max_files {
            over_count += 1;
        } else if !c.link && total + c.size > limits.max_total_bytes {
            over_total += 1;
        } else {
            if !c.link {
                total += c.size;
            }
            kept.push(c);
        }
    }
    // Thousands of lines would bury the ones that matter, so these two are counted.
    if over_count > 0 {
        let reason = format!("over the limit of {} files", limits.max_files);
        out.insert(left(
            format!("{over_count} more file(s)").into_bytes(),
            reason,
        ));
    }
    if over_total > 0 {
        let reason = format!(
            "over the total size limit of {}",
            human(limits.max_total_bytes)
        );
        out.insert(left(format!("{over_total} file(s)").into_bytes(), reason));
    }
    kept.sort_by(|a, b| a.path.cmp(&b.path));
    (kept, out.into_iter().collect())
}

fn consider(top: &Path, rel: Vec<u8>, found: &mut Vec<Candidate>, out: &mut BTreeSet<Left>) {
    // A file that vanished since the listing is simply gone.
    let Ok(meta) = on_disk(top, &rel).symlink_metadata() else {
        return;
    };
    let kind = meta.file_type();
    if kind.is_file() || kind.is_symlink() {
        found.push(Candidate::from(rel, &meta));
    } else if !kind.is_dir() {
        out.insert(left(rel, "special file"));
    }
}

/// Collects the files under an ignored directory. Returns `false` when there are more than
/// the budget allows.
fn walk(
    top: &Path,
    dir: &[u8],
    found: &mut Vec<Candidate>,
    out: &mut BTreeSet<Left>,
    budget: &mut usize,
) -> bool {
    let Ok(entries) = fs::read_dir(on_disk(top, dir)) else {
        out.insert(left(dir_path(dir), "unreadable"));
        return true;
    };
    let mut names: Vec<Vec<u8>> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().as_bytes().to_vec())
        .collect();
    names.sort();
    for name in names {
        let rel = join(dir, &name);
        let Ok(meta) = on_disk(top, &rel).symlink_metadata() else {
            continue;
        };
        let kind = meta.file_type();
        if kind.is_dir() {
            if is_heavy(&name) {
                out.insert(left(dir_path(&rel), "heavy directory"));
            } else if on_disk(top, &rel).join(".git").symlink_metadata().is_ok() {
                out.insert(left(dir_path(&rel), "nested repo"));
            } else if !walk(top, &rel, found, out, budget) {
                return false;
            }
        } else if kind.is_file() || kind.is_symlink() {
            if *budget == 0 {
                return false;
            }
            *budget -= 1;
            found.push(Candidate::from(rel, &meta));
        } else {
            out.insert(left(rel, "special file"));
        }
    }
    true
}

/// The vault of one repository.
pub struct Vault {
    dir: PathBuf,
}

/// A manifest that is stored and ready to be named by a snapshot.
#[derive(Debug)]
pub struct Saved {
    pub id: String,
    pub manifest: Manifest,
}

impl Vault {
    /// The vault under a repository's state directory. Nothing is created.
    pub fn at(state: &Path) -> Vault {
        Vault {
            dir: state.join("vault"),
        }
    }

    fn ensure(&self) -> Result<()> {
        for sub in ["objects", "manifests", "cache", "tmp"] {
            let dir = self.dir.join(sub);
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)
                .context(format!("cannot create {}", dir.display()))?;
        }
        // The mode above is subject to the umask and does not apply to a directory that
        // already existed, so it is set again here.
        fs::set_permissions(&self.dir, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    fn object(&self, id: &str) -> PathBuf {
        let (head, tail) = id.split_at(id.len().min(2));
        self.dir.join("objects").join(head).join(tail)
    }

    /// The manifest a snapshot names, or `None` when it is not on this machine.
    pub fn load(&self, id: &str) -> Result<Option<Manifest>> {
        if !is_id(id) {
            return bail(format!("'{id}' is not a vault manifest id"));
        }
        match fs::read(self.dir.join("manifests").join(id)) {
            Ok(bytes) => Manifest::decode(&bytes).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).context("cannot read the vault manifest"),
        }
    }

    /// Saves the ignored files of a worktree and returns their manifest, or `None` when
    /// nothing in the worktree is ignored. `listing` is git's list of ignored paths.
    pub fn save(
        &self,
        git: &Git,
        top: &Path,
        slug: &str,
        listing: &[u8],
        limits: &Limits,
    ) -> Result<Option<Saved>> {
        let started = SystemTime::now();
        let (candidates, mut out) = select(top, listing, limits);
        if candidates.is_empty() && out.is_empty() {
            return Ok(None);
        }
        self.ensure()?;
        self.sweep_tmp();
        let cache_file = self.dir.join("cache").join(slug);
        let cache = read_cache(&cache_file);

        // Each file ends as an item, or in `out` when it cannot be read. A file that looks
        // exactly as it did when it was last hashed, and whose content is still stored,
        // needs no work. The others are copied first and the copies are hashed, so what is
        // stored under an id is exactly what was hashed, even if the file changes meanwhile.
        let mut items: Vec<Item> = Vec::new();
        let mut copies = Scratch::default();
        let mut waiting: Vec<(&Candidate, PathBuf)> = Vec::new();
        for c in &candidates {
            let source = on_disk(top, &c.path);
            if c.link {
                match fs::read_link(&source) {
                    Ok(target) => items.push(Item::Link {
                        path: c.path.clone(),
                        target: target.as_os_str().as_bytes().to_vec(),
                    }),
                    Err(_) => out.push(left(c.path.clone(), "unreadable")),
                }
                continue;
            }
            if let Some((stamp, id)) = cache.get(&c.path)
                && *stamp == c.stamp
                && self.object(id).is_file()
            {
                items.push(Item::File {
                    path: c.path.clone(),
                    mode: c.mode,
                    size: c.size,
                    id: id.clone(),
                });
                continue;
            }
            let copy = self.dir.join("tmp").join(unique());
            copies.0.push(copy.clone());
            match fs::copy(&source, &copy) {
                Ok(_) => {
                    fs::set_permissions(&copy, fs::Permissions::from_mode(0o600))?;
                    waiting.push((c, copy));
                }
                Err(_) => out.push(left(c.path.clone(), "unreadable")),
            }
        }

        let mut fresh: BTreeMap<Vec<u8>, (Stamp, String)> = BTreeMap::new();
        let ids = hash_files(git, waiting.iter().map(|(_, copy)| copy.as_path()))?;
        for ((c, copy), id) in waiting.iter().zip(ids) {
            let size = fs::metadata(copy)?.len();
            let stored = self.object(&id);
            if !stored.is_file() {
                if let Some(parent) = stored.parent() {
                    fs::DirBuilder::new()
                        .recursive(true)
                        .mode(0o700)
                        .create(parent)?;
                }
                fs::rename(copy, &stored)?;
            }
            // Only a file that was at rest when it was copied may skip hashing next time. One
            // touched in the two seconds before could be changed again within the same clock
            // tick and look the same.
            if at_rest(&c.stamp, started) && size == c.stamp.size {
                fresh.insert(c.path.clone(), (c.stamp.clone(), id.clone()));
            }
            items.push(Item::File {
                path: c.path.clone(),
                mode: c.mode,
                size,
                id,
            });
        }
        drop(copies);

        items.sort_by(|a, b| a.path().cmp(b.path()));
        out.sort();
        out.dedup();
        let manifest = Manifest { items, left: out };
        let id = manifest.id();
        let file = self.dir.join("manifests").join(&id);
        if file.is_file() {
            // Cleanup goes by when a manifest was last used, not when it was first written.
            let _ = fs::OpenOptions::new()
                .append(true)
                .open(&file)
                .and_then(|f| f.set_modified(SystemTime::now()));
        } else {
            write_atomic(&file, &manifest.encode())?;
        }

        // Keep what is still true from the old cache and add what was hashed just now.
        let mut next: BTreeMap<Vec<u8>, (Stamp, String)> = BTreeMap::new();
        for c in &candidates {
            if let Some(entry) = fresh.remove(&c.path) {
                next.insert(c.path.clone(), entry);
            } else if let Some(entry) = cache.get(&c.path)
                && entry.0 == c.stamp
            {
                next.insert(c.path.clone(), entry.clone());
            }
        }
        // Best effort: without the cache the next snapshot hashes these files again.
        let _ = write_atomic(&cache_file, &encode_cache(&next));
        Ok(Some(Saved { id, manifest }))
    }

    /// Removes copies that a killed run left behind.
    fn sweep_tmp(&self) {
        let Ok(entries) = fs::read_dir(self.dir.join("tmp")) else {
            return;
        };
        for entry in entries.filter_map(|e| e.ok()) {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(3600));
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    /// Removes manifests no snapshot needs, then stored files no remaining manifest needs.
    /// The caller holds the vault lock alone, unless this is a dry run.
    ///
    /// `named` are the manifests that snapshots name; `released` are those of snapshots that
    /// were removed just now. A manifest in neither lost its snapshots some other way: they
    /// were deleted by hand, or the whole repository was and another took its place. These may
    /// then be the last copies of someone's files, so it stays for thirty days after its last
    /// use.
    pub fn sweep(
        &self,
        named: &BTreeSet<String>,
        released: &BTreeSet<String>,
        dry_run: bool,
    ) -> Result<Swept> {
        let mut swept = Swept::default();
        let mut needed: BTreeSet<String> = BTreeSet::new();
        let mut unreadable = 0;
        let mut spare = Vec::new();
        for (id, path) in files_in(&self.dir.join("manifests"))? {
            if !is_id(&id) {
                continue; // not a name this code gives a manifest
            }
            if !named.contains(&id) {
                if released.contains(&id) || unused_for(&path, ORPHAN_DAYS) {
                    spare.push(path);
                    continue;
                }
                swept.orphans += 1;
            }
            match self.load(&id) {
                Ok(Some(manifest)) => {
                    needed.extend(manifest.items.into_iter().filter_map(|item| match item {
                        Item::File { id, .. } => Some(id),
                        Item::Link { .. } => None,
                    }))
                }
                _ => unreadable += 1,
            }
        }
        if unreadable > 0 {
            swept.problems.push(format!(
                "{unreadable} list(s) of saved ignored files cannot be read, so it is not known which files are still needed; none were removed"
            ));
            return Ok(swept);
        }

        let mut stored = Vec::new();
        for (head, dir) in dirs_in(&self.dir.join("objects"))? {
            for (tail, path) in files_in(&dir)? {
                let id = format!("{head}{tail}");
                if head.len() == 2 && is_id(&id) && !needed.contains(&id) {
                    stored.push(path);
                }
            }
        }
        if !dry_run {
            self.sweep_tmp();
            // Manifests first. If this stops halfway, a file is left that no manifest names,
            // and the next cleanup removes it.
            for path in &spare {
                fs::remove_file(path).context(format!("cannot remove {}", path.display()))?;
            }
        }
        for path in stored {
            let size = path.symlink_metadata().map(|m| m.len()).unwrap_or(0);
            if !dry_run {
                fs::remove_file(&path).context(format!("cannot remove {}", path.display()))?;
                // Only succeeds once the directory is empty.
                if let Some(parent) = path.parent() {
                    let _ = fs::remove_dir(parent);
                }
            }
            swept.files += 1;
            swept.bytes += size;
        }
        Ok(swept)
    }

    /// Copies the saved files into a restored worktree. A file that is already there is
    /// left as it is, and nothing is written outside `to`.
    pub fn restore(&self, git: &Git, manifest: &Manifest, to: &Path) -> Result<Restored> {
        let mut done = Restored::default();

        // Check every stored file against its id before any of them is written.
        let mut wanted: BTreeSet<&str> = BTreeSet::new();
        for item in &manifest.items {
            if let Item::File { id, path, .. } = item {
                if is_id(id) && self.object(id).is_file() {
                    wanted.insert(id);
                } else {
                    done.problems
                        .push(format!("missing from the vault: {}", lossy(path)));
                }
            }
        }
        let wanted: Vec<&str> = wanted.into_iter().collect();
        let paths: Vec<PathBuf> = wanted.iter().map(|id| self.object(id)).collect();
        let actual = hash_files(git, paths.iter().map(PathBuf::as_path))?;
        let intact: BTreeSet<&str> = wanted
            .iter()
            .zip(&actual)
            .filter(|(id, actual)| **id == actual.as_str())
            .map(|(id, _)| *id)
            .collect();

        for item in &manifest.items {
            let shown = lossy(item.path());
            let Some(target) = safe_target(to, item.path()) else {
                done.problems
                    .push(format!("not written, unsafe path: {shown}"));
                continue;
            };
            if target.symlink_metadata().is_ok() {
                done.present += 1;
                continue;
            }
            match item {
                Item::File { id, mode, .. } => {
                    if !self.object(id).is_file() {
                        continue; // reported above
                    }
                    if !intact.contains(id.as_str()) {
                        done.problems
                            .push(format!("damaged in the vault, not restored: {shown}"));
                        continue;
                    }
                    fs::copy(self.object(id), &target)
                        .context(format!("cannot write {}", target.display()))?;
                    fs::set_permissions(&target, fs::Permissions::from_mode(*mode))?;
                }
                Item::Link {
                    target: points_at, ..
                } => {
                    std::os::unix::fs::symlink(OsStr::from_bytes(points_at), &target)
                        .context(format!("cannot create {}", target.display()))?;
                }
            }
            done.written += 1;
        }
        Ok(done)
    }
}

/// How long a manifest that no snapshot names is kept after its last use.
pub const ORPHAN_DAYS: u64 = 30;

/// What a cleanup removed from the vault, or would remove.
#[derive(Debug, Default)]
pub struct Swept {
    pub files: usize,
    pub bytes: u64,
    /// Manifests that no snapshot names and that are not old enough to go.
    pub orphans: usize,
    pub problems: Vec<String>,
}

fn unused_for(file: &Path, days: u64) -> bool {
    // A time in the future, or none, counts as recent.
    file.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_some_and(|age| age > Duration::from_secs(days * 86_400))
}

/// Names and paths of the regular files directly in `dir`, sorted. None if it does not exist.
fn files_in(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    entries_in(dir, |kind| kind.is_file())
}

fn dirs_in(dir: &Path) -> Result<Vec<(String, PathBuf)>> {
    entries_in(dir, |kind| kind.is_dir())
}

/// Symlinks are never followed: wt-guard does not make any in the vault.
fn entries_in(dir: &Path, want: fn(&fs::FileType) -> bool) -> Result<Vec<(String, PathBuf)>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).context(format!("cannot read {}", dir.display())),
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        if want(&entry.file_type()?)
            && let Ok(name) = entry.file_name().into_string()
        {
            found.push((name, entry.path()));
        }
    }
    found.sort();
    Ok(found)
}

#[derive(Debug, Default)]
pub struct Restored {
    pub written: usize,
    /// Paths that already existed in the restored worktree and were left alone.
    pub present: usize,
    pub problems: Vec<String>,
}

/// Where a saved path goes under `to`, with its parent directories created. `None` for a
/// path that would land outside `to`, inside its `.git`, or behind a symlink. git never
/// lists such a path, so one in a manifest means the manifest was edited.
fn safe_target(to: &Path, rel: &[u8]) -> Option<PathBuf> {
    let rel = Path::new(OsStr::from_bytes(rel));
    let parts: Vec<&OsStr> = rel
        .components()
        .map(|part| match part {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<Option<_>>()?;
    let (name, dirs) = parts.split_last()?;
    if parts.iter().any(|p| p.eq_ignore_ascii_case(".git")) {
        return None;
    }
    let mut at = to.to_path_buf();
    for dir in dirs {
        at.push(dir);
        match at.symlink_metadata() {
            Ok(meta) if meta.file_type().is_dir() => {}
            Ok(_) => return None,
            Err(_) => fs::create_dir(&at).ok()?,
        }
    }
    Some(at.join(name))
}

/// Copies in `tmp/` that are removed when this goes out of scope, whether or not they were
/// moved into place.
#[derive(Default)]
struct Scratch(Vec<PathBuf>);

impl Drop for Scratch {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

fn is_id(id: &str) -> bool {
    id.len() >= 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The ids git gives the contents of these files, in order. Nothing is stored in git.
fn hash_files<'a>(git: &Git, files: impl Iterator<Item = &'a Path>) -> Result<Vec<String>> {
    let mut input = Vec::new();
    let mut count = 0;
    for file in files {
        let bytes = file.as_os_str().as_bytes();
        // git reads one path per line, and unquotes a line that starts with a quote.
        if bytes.contains(&b'\n') || !file.is_absolute() {
            return bail(format!("cannot hash a file at {}", file.display()));
        }
        input.extend_from_slice(bytes);
        input.push(b'\n');
        count += 1;
    }
    if count == 0 {
        return Ok(Vec::new());
    }
    // `--no-filters`: the bytes as they are, whatever line-ending rules the repository has.
    let out = git.run_stdin(["hash-object", "--no-filters", "--stdin-paths"], &input)?;
    let ids: Vec<String> = String::from_utf8_lossy(&out)
        .lines()
        .map(str::to_string)
        .collect();
    if ids.len() != count || !ids.iter().all(|id| is_id(id)) {
        return bail("git hash-object returned an unexpected answer");
    }
    Ok(ids)
}

fn at_rest(stamp: &Stamp, scan_started: SystemTime) -> bool {
    let started = scan_started
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    stamp.mtime.0 + 2 <= started && stamp.ctime.0 + 2 <= started
}

fn encode_cache(cache: &BTreeMap<Vec<u8>, (Stamp, String)>) -> Vec<u8> {
    let mut out = Vec::new();
    for (path, (s, id)) in cache {
        let line = format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{id}\t",
            s.size, s.mtime.0, s.mtime.1, s.ctime.0, s.ctime.1, s.ino
        );
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(&escape(path));
        out.push(b'\n');
    }
    out
}

/// A cache that is missing or cannot be read is an empty one: files are hashed again.
fn read_cache(file: &Path) -> BTreeMap<Vec<u8>, (Stamp, String)> {
    let mut cache = BTreeMap::new();
    let Ok(bytes) = fs::read(file) else {
        return cache;
    };
    for line in bytes.split(|b| *b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|b| *b == b'\t').collect();
        let [size, ms, mn, cs, cn, ino, id, path] = fields.as_slice() else {
            continue;
        };
        let number = |f: &[u8]| std::str::from_utf8(f).ok()?.parse::<i128>().ok();
        let (Some(size), Some(ms), Some(mn), Some(cs), Some(cn), Some(ino)) = (
            number(size),
            number(ms),
            number(mn),
            number(cs),
            number(cn),
            number(ino),
        ) else {
            continue;
        };
        let (Some(path), Ok(id)) = (unescape(path), std::str::from_utf8(id)) else {
            continue;
        };
        let stamp = Stamp {
            size: size as u64,
            mtime: (ms as i64, mn as i64),
            ctime: (cs as i64, cn as i64),
            ino: ino as u64,
        };
        cache.insert(path, (stamp, id.to_string()));
    }
    cache
}

/// Part of a file name that nothing else running now uses. The process id alone is not enough:
/// a hook snapshots several worktrees at once from one process, and they share this vault.
fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{}-{n}", std::process::id())
}

fn write_atomic(file: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = file.with_extension(format!("new{}", unique()));
    fs::write(&tmp, bytes).context(format!("cannot write {}", tmp.display()))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600))?;
    fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    static NEXT: AtomicU32 = AtomicU32::new(0);

    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            let name = format!(
                "wtg-vault-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::SeqCst)
            );
            let dir = std::env::temp_dir().join(name);
            fs::create_dir_all(&dir).unwrap();
            Dir(dir.canonicalize().unwrap())
        }

        fn file(&self, rel: &str, bytes: usize) {
            let path = self.0.join(rel);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, vec![b'x'; bytes]).unwrap();
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn listing(entries: &[&str]) -> Vec<u8> {
        entries.iter().flat_map(|e| e.bytes().chain([0])).collect()
    }

    fn paths(kept: &[Candidate]) -> Vec<String> {
        kept.iter().map(|c| lossy(&c.path)).collect()
    }

    fn reasons(out: &[Left]) -> Vec<String> {
        out.iter().map(Left::to_string).collect()
    }

    #[test]
    fn a_manifest_survives_being_written_and_read() {
        let manifest = Manifest {
            items: vec![
                Item::File {
                    path: b".env".to_vec(),
                    mode: 0o600,
                    size: 12,
                    id: "a".repeat(40),
                },
                Item::File {
                    path: b"odd\tname\nwith 100%\xff".to_vec(),
                    mode: 0o755,
                    size: 0,
                    id: "b".repeat(64),
                },
                Item::Link {
                    path: b"current".to_vec(),
                    target: b"runs/2026\t12".to_vec(),
                },
            ],
            left: vec![left(b"node_modules/".to_vec(), "heavy directory")],
        };
        let bytes = manifest.encode();
        assert_eq!(bytes.iter().filter(|b| **b == b'\n').count(), 5);
        assert_eq!(Manifest::decode(&bytes).unwrap(), manifest);

        let mut other = manifest.clone();
        if let Item::File { mode, .. } = &mut other.items[0] {
            *mode = 0o644;
        }
        assert_ne!(other.id(), manifest.id(), "a mode change is a change");
        assert!(Manifest::decode(b"something else\n").is_err());
        assert!(Manifest::decode(b"wt-guard vault 1\nf\tnot-a-mode\t1\tabc\tp\n").is_err());
    }

    #[test]
    fn heavy_directories_are_reported_and_never_walked() {
        let d = Dir::new();
        d.file(".env", 10);
        d.file("results/run.csv", 10);
        d.file("results/deep/more.csv", 10);
        d.file("results/node_modules/pkg/index.js", 10);
        d.file("node_modules/pkg/index.js", 10);
        d.file("src/build/out.o", 10);
        d.file("docs/build", 10); // a file that happens to be called build
        let (kept, out) = select(
            &d.0,
            &listing(&[
                ".env",
                "results/",
                "node_modules/",
                "src/build/out.o",
                "docs/build",
            ]),
            &Limits::default(),
        );
        assert_eq!(
            paths(&kept),
            [
                ".env",
                "docs/build",
                "results/deep/more.csv",
                "results/run.csv"
            ]
        );
        assert_eq!(
            reasons(&out),
            [
                "heavy directory: node_modules/",
                "heavy directory: results/node_modules/",
                "heavy directory: src/build/",
            ]
        );
    }

    #[test]
    fn limits_are_applied_with_secrets_first() {
        let d = Dir::new();
        d.file("a.bin", 900);
        d.file("b.bin", 900);
        d.file("z/.env", 900);
        d.file("big.bin", 5_000);
        let all = listing(&["a.bin", "b.bin", "big.bin", "z/.env"]);

        let tight = Limits {
            max_file_bytes: 1024,
            max_total_bytes: 2048,
            max_files: 10,
        };
        let (kept, out) = select(&d.0, &all, &tight);
        assert_eq!(
            paths(&kept),
            ["a.bin", "z/.env"],
            "the .env goes in before b.bin"
        );
        assert_eq!(
            reasons(&out),
            [
                "over the total size limit of 2 KiB: 1 file(s)",
                "larger than 1 KiB: big.bin",
            ]
        );

        let few = Limits {
            max_file_bytes: 10_000,
            max_total_bytes: 100_000,
            max_files: 2,
        };
        let (kept, out) = select(&d.0, &all, &few);
        assert_eq!(paths(&kept), ["a.bin", "z/.env"]);
        assert_eq!(reasons(&out), ["over the limit of 2 files: 2 more file(s)"]);
    }

    #[test]
    fn a_directory_with_too_many_files_is_left_out_whole() {
        let d = Dir::new();
        for i in 0..6 {
            d.file(&format!("cache-like/f{i}"), 1);
        }
        d.file("small/one", 1);
        d.file("small/inner/.git/HEAD", 1);
        d.file("small/inner/file", 1);
        d.file("repo/.git/HEAD", 1);
        let limits = Limits {
            max_files: 5,
            ..Limits::default()
        };
        let (kept, out) = select(&d.0, &listing(&["cache-like/", "small/", "repo/"]), &limits);
        assert_eq!(paths(&kept), ["small/one"]);
        assert_eq!(
            reasons(&out),
            [
                "more than 5 files: cache-like/",
                "nested repo: repo/",
                "nested repo: small/inner/",
            ]
        );
    }

    #[test]
    fn restore_targets_stay_inside_the_worktree() {
        let d = Dir::new();
        let to = d.0.join("to");
        fs::create_dir_all(to.join("real")).unwrap();
        std::os::unix::fs::symlink(&d.0, to.join("escape")).unwrap();

        assert_eq!(safe_target(&to, b".env"), Some(to.join(".env")));
        assert_eq!(safe_target(&to, b"new/dir/f"), Some(to.join("new/dir/f")));
        assert!(to.join("new/dir").is_dir(), "missing parents are created");
        for bad in [
            &b"../outside"[..],
            b"/etc/passwd",
            b"real/../../outside",
            b".git/config",
            b"sub/.GIT/hooks/x",
            b"escape/planted",
            b"",
        ] {
            assert_eq!(safe_target(&to, bad), None, "{}", lossy(bad));
        }
        assert!(!d.0.join("planted").exists());
    }

    #[test]
    fn sizes_read_naturally() {
        assert_eq!(human(5 * 1024 * 1024), "5 MiB");
        assert_eq!(human(2048), "2 KiB");
        assert_eq!(human(1_300), "1.3 KiB");
        assert_eq!(human(40), "40 bytes");
    }
}
