//! A worktree and where wt-guard keeps its own files for it.

use crate::error::{Context, Error, Result, bail};
use crate::git::Git;
use crate::util::fnv1a64;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub struct Worktree {
    /// Top of the working tree, as git reports it (symlinks resolved).
    pub top: PathBuf,
    /// This worktree's own git dir; for a linked worktree, `<common>/worktrees/<name>`.
    pub git_dir: PathBuf,
    /// The git dir shared by every worktree of the repository. Refs and objects live here,
    /// which is why a snapshot outlives the worktree it was taken from.
    pub common_dir: PathBuf,
    /// Name of this worktree inside `refs/agent-backup/`.
    pub slug: String,
    /// Name of the repository inside wt-guard's state directory.
    pub repo_id: String,
}

impl Worktree {
    /// The worktree that contains `path`.
    pub fn discover(path: &Path) -> Result<Worktree> {
        let out = Git::at(path).exec(
            [
                "rev-parse",
                "--path-format=absolute",
                "--show-toplevel",
                "--absolute-git-dir",
                "--git-common-dir",
            ],
            None,
        )?;
        if !out.ok {
            return bail(format!("not inside a git worktree: {}", path.display()));
        }
        let mut lines = out
            .stdout
            .split(|b| *b == b'\n')
            .map(|line| PathBuf::from(OsStr::from_bytes(line)));
        let mut next = || {
            lines
                .next()
                .filter(|p| p.is_absolute())
                .ok_or_else(|| Error::new("unexpected output from git rev-parse"))
        };
        let top = next()?;
        let git_dir = next()?;
        let common_dir = next()?;
        let common_dir = common_dir.canonicalize().unwrap_or(common_dir);
        let repo_id = id_for(&common_dir);
        let slug = slug_for(&top);
        Ok(Worktree {
            top,
            git_dir,
            common_dir,
            slug,
            repo_id,
        })
    }

    pub fn git(&self) -> Git {
        Git::at(&self.top)
    }

    /// The index git itself uses for this worktree. wt-guard only ever reads it.
    pub fn real_index(&self) -> PathBuf {
        self.git_dir.join("index")
    }

    /// wt-guard's files for this repository. Nothing of ours lives in the git dir except
    /// objects and refs under `refs/agent-backup/`.
    pub fn state_dir(&self) -> Result<PathBuf> {
        let base = agent_session::state_dir("wt-guard").ok_or_else(|| {
            Error::new("cannot find a state directory: set HOME or XDG_STATE_HOME")
        })?;
        let dir = base.join("repos").join(&self.repo_id);
        std::fs::create_dir_all(&dir).context(format!("cannot create {}", dir.display()))?;
        Ok(dir)
    }

    /// The top of every worktree of this repository, this one included.
    pub fn all_worktrees(&self) -> Result<Vec<PathBuf>> {
        list_worktrees(&self.git())
    }

    /// The directory that holds the main checkout, for showing short paths.
    pub fn repo_root(&self) -> Option<&Path> {
        root_of(&self.common_dir)
    }
}

/// What `git worktree list` names, run anywhere in the repository, its git dir included.
pub fn list_worktrees(git: &Git) -> Result<Vec<PathBuf>> {
    let out = git.run(["worktree", "list", "--porcelain", "-z"])?;
    Ok(out
        .split(|b| *b == 0)
        .filter_map(|field| field.strip_prefix(b"worktree "))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect())
}

/// The directory a shared git dir is the `.git` of.
pub fn root_of(common_dir: &Path) -> Option<&Path> {
    if common_dir.file_name() == Some(OsStr::new(".git")) {
        common_dir.parent()
    } else {
        None
    }
}

/// Name of a repository inside wt-guard's state directory.
pub fn id_for(common_dir: &Path) -> String {
    format!("{:016x}", fnv1a64(common_dir.as_os_str().as_bytes()))
}

/// `<directory name>-<8 hex digits of a hash of the full path>`, safe inside a ref name.
/// Two worktrees with the same directory name in different places get different slugs.
pub fn slug_for(top: &Path) -> String {
    let name = top
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut clean: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(40)
        .collect();
    if clean.trim_matches('-').is_empty() {
        clean = "wt".to_string();
    }
    let hash = fnv1a64(top.as_os_str().as_bytes());
    format!("{clean}-{:08x}", hash >> 32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs_are_ref_safe_and_distinguish_paths() {
        let a = slug_for(Path::new("/x/.claude/worktrees/fox"));
        let b = slug_for(Path::new("/y/.claude/worktrees/fox"));
        assert!(a.starts_with("fox-") && b.starts_with("fox-"));
        assert_ne!(a, b);
        assert_eq!(a, slug_for(Path::new("/x/.claude/worktrees/fox")));
        let odd = slug_for(Path::new("/x/my wt..lock"));
        assert!(
            odd.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "{odd}"
        );
        assert!(slug_for(Path::new("/x/...")).starts_with("wt-"));
    }
}
