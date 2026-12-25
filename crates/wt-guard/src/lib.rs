//! wt-guard: worktree insurance.
//!
//! Snapshots a git worktree to refs that survive its deletion, and restores one. The design
//! and the experiments behind it are in `docs/plan.md` and `docs/analysis.md`.
//!
//! Rules every module keeps:
//! - git is started only through [`git::Git`];
//! - the real index and the working tree are read, never written, except by `restore` into
//!   a directory that is new or empty;
//! - inside a repository wt-guard writes objects and refs under `refs/agent-backup/`, and
//!   nothing else. Only [`gc`] deletes snapshots or vault files. Its own files live in the
//!   state directory, and so do copies of ignored files (the vault), which must not end up
//!   where a push could send them;
//! - outside those two places it writes the agent's settings, in [`init`], and the scheduler's
//!   files, in [`timer`]. Both only after the person agreed.

pub mod danger;
pub mod error;
pub mod gc;
pub mod git;
pub mod hook;
pub mod init;
pub mod json_edit;
pub mod lock;
pub mod log;
pub mod reach;
pub mod registry;
pub mod repo;
pub mod restore;
pub mod shadow;
pub mod snapshot;
pub mod store;
pub mod timer;
pub mod util;
pub mod vault;
