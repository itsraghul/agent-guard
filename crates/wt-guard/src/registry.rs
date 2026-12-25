//! The repositories wt-guard has taken a snapshot in, for the timer to go through.
//!
//! There is no list to keep in step: each repository's own state directory says where the
//! repository is. A repository gets there by its first snapshot, whoever asked for it, so the
//! timer never looks at one that wt-guard was not used in.

use crate::error::{Context, Result};
use crate::git::Git;
use crate::repo::{self, Worktree};
use crate::util::since_epoch;
use std::ffi::OsStr;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

/// Holds the shared git dir and one worktree, each followed by a NUL.
const FILE: &str = "repository";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Known {
    pub common_dir: PathBuf,
    /// A worktree a snapshot was taken of. For a submodule `git worktree list` names the git
    /// dir instead of the checkout, so this is the only way back to it.
    pub seen: PathBuf,
    /// wt-guard's own directory for the repository.
    pub state: PathBuf,
}

impl Known {
    /// The repository as people name it: the directory of its main checkout.
    pub fn name(&self) -> &Path {
        repo::root_of(&self.common_dir).unwrap_or(&self.common_dir)
    }

    pub fn exists(&self) -> bool {
        self.common_dir.is_dir()
    }

    /// Every worktree that is there now, and a line for each that cannot be read.
    pub fn worktrees(&self) -> Result<(Vec<Worktree>, Vec<String>)> {
        let mut found: Vec<Worktree> = Vec::new();
        let mut problems = Vec::new();
        let listed = repo::list_worktrees(&Git::at(&self.common_dir))?;
        for path in listed.into_iter().chain([self.seen.clone()]) {
            // Deleted, or the entry of a bare repository.
            if path.join(".git").symlink_metadata().is_err() {
                continue;
            }
            match Worktree::discover(&path) {
                // Another repository can have taken the place of a deleted worktree.
                Ok(wt) if wt.common_dir != self.common_dir => {}
                Ok(wt) if found.iter().any(|f| f.top == wt.top) => {}
                Ok(wt) => found.push(wt),
                Err(e) => problems.push(e.to_string()),
            }
        }
        Ok((found, problems))
    }
}

/// Notes where the repository of `wt` is. Costs one small read when that is known already.
pub fn remember(wt: &Worktree, state: &Path) -> Result<()> {
    let file = state.join(FILE);
    if let Ok(bytes) = fs::read(&file)
        && let Some(known) = parse(&bytes, state)
        && known.common_dir == wt.common_dir
        && known.seen.exists()
    {
        return Ok(());
    }
    let mut bytes = Vec::new();
    for path in [&wt.common_dir, &wt.top] {
        bytes.extend_from_slice(path.as_os_str().as_bytes());
        bytes.push(0);
    }
    // Two worktrees can do this at once, so each writes a file of its own and renames it.
    let fresh = state.join(format!("{FILE}.{}-{}", wt.slug, since_epoch().as_nanos()));
    fs::write(&fresh, bytes).context(format!("cannot write {}", fresh.display()))?;
    fs::rename(&fresh, &file).context(format!("cannot write {}", file.display()))
}

fn parse(bytes: &[u8], state: &Path) -> Option<Known> {
    let mut fields = bytes.strip_suffix(&[0])?.split(|b| *b == 0);
    let mut path = || {
        fields
            .next()
            .map(|f| PathBuf::from(OsStr::from_bytes(f)))
            .filter(|p| p.is_absolute())
    };
    Some(Known {
        common_dir: path()?,
        seen: path()?,
        state: state.to_path_buf(),
    })
}

/// Every repository on record, whether or not it still exists, in order of its path.
pub fn known() -> Vec<Known> {
    let Some(base) = agent_session::state_dir("wt-guard") else {
        return Vec::new();
    };
    let entries = fs::read_dir(base.join("repos")).into_iter().flatten();
    let mut all: Vec<Known> = entries
        .flatten()
        .filter_map(|entry| {
            let known = parse(&fs::read(entry.path().join(FILE)).ok()?, &entry.path())?;
            // The directory is named after the path, so a record that was copied or damaged
            // does not send the timer somewhere else.
            let id = repo::id_for(&known.common_dir);
            (entry.file_name() == OsStr::new(&id)).then_some(known)
        })
        .collect();
    all.sort_by(|a, b| a.common_dir.cmp(&b.common_dir));
    all
}
