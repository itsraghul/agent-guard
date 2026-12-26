//! Every string that contains the tool's name, or that other tools may come to rely on.

pub const NAME: &str = "sweepup";

pub const VERSION: &str = concat!("sweepup ", env!("CARGO_PKG_VERSION"));

/// Tells the agent, and everything it starts, which session it is in.
/// wt-guard notes it in its snapshots, so the name is in the code that both share.
pub use agent_session::SESSION_VAR;

/// What session ids start with.
pub const ID_PREFIX: &str = "su_";

pub const USAGE: &str = "\
sweepup: stops what a coding agent leaves running

usage:
  sweepup run [--keep NAME]... [--grace TIME] -- AGENT [ARGS...]
      Run AGENT as if sweepup were not there. When it exits, crashes or is killed, stop
      every process it started that is still running.
  sweepup ps [--all] [--json]
      List running sessions with their processes and memory. --all adds the ones that ended.
  sweepup show ID
      List the processes of one session, or what was stopped when it ended.
  sweepup stop ID
      End a session now: the agent and everything it started.
  sweepup clean [--dry-run]
      Clean up after sessions whose agent and watcher are both gone. `run` does this too.
  sweepup --version | --help

options:
  --keep NAME    Leave processes with this name running, and what they started. For example
                 --keep postgres. Can be given more than once.
  --grace TIME   How long processes may take to exit by themselves once the agent is gone.
                 For example 5s, 500ms or 0s. Default: 2s.

ID is a session id, or enough of its last characters to tell it apart.
Exit codes: `run` gives the agent's own; otherwise 0 done, 1 failed, 2 wrong usage.";
