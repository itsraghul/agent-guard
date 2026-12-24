//! The shadow index: wt-guard's private picture of a working tree.
//!
//! `git add` needs an index to add into, and the real one must never be touched. The shadow
//! starts as a copy of the real index and is then kept between snapshots, so each snapshot
//! only hashes what changed since the last one (experiment E5: about 120 ms instead of 750 ms
//! with 3,000 untracked files).

use crate::error::{Context, Result};
use crate::git::Git;
use crate::repo::Worktree;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Copies an index file and gives the copy the original's modification time.
///
/// The time matters. Git treats an entry as possibly modified when the file's timestamp is not
/// older than the index's own, and compares contents in that case. A copy with a fresh
/// timestamp switches that check off, and a same-size edit made in the same second as the last
/// `git add` is then silently left out (experiment E9a).
///
/// Returns `false`, leaving nothing at `dst`, when there is no index to copy. Git reads a
/// missing index file as an empty index.
pub fn copy_index(src: &Path, dst: &Path) -> Result<bool> {
    let mut file = match File::open(src) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            remove_if_present(dst)?;
            return Ok(false);
        }
        Err(e) => return Err(e).context(format!("cannot read {}", src.display())),
    };
    // Same open file for the timestamp and the bytes: git replaces the index by rename, so
    // this handle keeps reading one complete version.
    let mtime = file.metadata()?.modified()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;

    let tmp = with_suffix(dst, &format!(".new{}", std::process::id()));
    let mut out = File::create(&tmp).context(format!("cannot write {}", tmp.display()))?;
    out.write_all(&bytes)?;
    out.set_modified(mtime)?;
    drop(out);
    fs::rename(&tmp, dst)?;
    Ok(true)
}

pub struct Shadow {
    path: PathBuf,
    keep: bool,
}

impl Shadow {
    /// Opens the shadow index of a worktree, seeding it from the real index when there is
    /// none yet. The caller must hold the worktree's snapshot lock.
    ///
    /// With `keep` false the shadow is seeded fresh and deleted when dropped. That is the
    /// rule for sparse checkouts, where a kept shadow's skip-worktree bits would go stale.
    pub fn open(wt: &Worktree, state: &Path, keep: bool) -> Result<Shadow> {
        let dir = state.join("shadow");
        fs::create_dir_all(&dir)?;
        let name = if keep {
            format!("{}.index", wt.slug)
        } else {
            format!("{}.{}.once.index", wt.slug, std::process::id())
        };
        let shadow = Shadow {
            path: dir.join(name),
            keep,
        };
        // A git process killed in mid-write leaves `<index>.lock` behind. We hold the
        // worktree lock, so nobody else can own it.
        let _ = fs::remove_file(with_suffix(&shadow.path, ".lock"));
        if !keep || !looks_like_index(&shadow.path) {
            shadow.seed(wt)?;
        }
        Ok(shadow)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Replaces the shadow with a copy of the real index, then clears the flags that would
    /// make `git add` skip files (experiment E9b).
    pub fn seed(&self, wt: &Worktree) -> Result<()> {
        copy_index(&wt.real_index(), &self.path)?;
        self.clear_skip_flags(wt)
    }

    /// Makes the shadow an empty index. Every file then counts as untracked and is added
    /// again: slow, but it works when the real index cannot be read.
    pub fn clear(&self) -> Result<()> {
        remove_if_present(&self.path)
    }

    fn clear_skip_flags(&self, wt: &Worktree) -> Result<()> {
        let git = Git::at(&wt.top).with_index(&self.path);
        // `-v` prints one tag per entry: lower case for assume-unchanged, `S` for skip-worktree.
        let listing = git.run(["ls-files", "-v", "-z"])?;
        let mut assume = Vec::new();
        let mut skip = Vec::new();
        for entry in listing.split(|b| *b == 0) {
            let [tag, b' ', path @ ..] = entry else {
                continue;
            };
            if tag.is_ascii_lowercase() {
                assume.extend_from_slice(path);
                assume.push(0);
            }
            // Keep the bit where the file is absent: that is a real sparse exclusion, and
            // clearing it would record the file as deleted.
            let on_disk = wt
                .top
                .join(OsStr::from_bytes(path))
                .symlink_metadata()
                .is_ok();
            if tag.eq_ignore_ascii_case(&b'S') && on_disk {
                skip.extend_from_slice(path);
                skip.push(0);
            }
        }
        if !assume.is_empty() {
            git.run_stdin(
                ["update-index", "--no-assume-unchanged", "-z", "--stdin"],
                &assume,
            )?;
        }
        if !skip.is_empty() {
            git.run_stdin(
                ["update-index", "--no-skip-worktree", "-z", "--stdin"],
                &skip,
            )?;
        }
        Ok(())
    }
}

impl Drop for Shadow {
    fn drop(&mut self) {
        if !self.keep {
            let _ = fs::remove_file(&self.path);
            let _ = fs::remove_file(with_suffix(&self.path, ".lock"));
        }
    }
}

fn looks_like_index(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .is_ok()
        && &magic == b"DIRC"
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).context(format!("cannot remove {}", path.display())),
    }
}

pub(crate) fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}
