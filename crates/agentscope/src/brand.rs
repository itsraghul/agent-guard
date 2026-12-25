//! Every string that contains the tool's name, or that other tools may come to rely on. The
//! name is a working name (docs/analysis.md, 4.4); to change it, edit this file and `Cargo.toml`.

pub const NAME: &str = "agentscope";

pub const VERSION: &str = concat!("agentscope ", env!("CARGO_PKG_VERSION"));

/// Tells the agent, and everything it starts, which session it is in.
pub const SESSION_VAR: &str = "AGENTSCOPE_SESSION";

/// What session ids start with.
pub const ID_PREFIX: &str = "as_";

pub const USAGE: &str = "\
agentscope: stops what a coding agent leaves running

usage:
  agentscope run [--keep NAME]... [--grace TIME] -- AGENT [ARGS...]
      Run AGENT as if agentscope were not there. When it exits, crashes or is killed, stop
      every process it started that is still running.
  agentscope ps [--all] [--json]
      List running sessions with their processes and memory. --all adds the ones that ended.
  agentscope show ID
      List the processes of one session, or what was stopped when it ended.
  agentscope stop ID
      End a session now: the agent and everything it started.
  agentscope sweep [--dry-run]
      Clean up after sessions whose agent and watcher are both gone. `run` does this too.
  agentscope --version | --help

options:
  --keep NAME    Leave processes with this name running, and what they started. For example
                 --keep postgres. Can be given more than once.
  --grace TIME   How long processes may take to exit by themselves once the agent is gone.
                 For example 5s, 500ms or 0s. Default: 2s.

ID is a session id, or enough of its last characters to tell it apart.
Exit codes: `run` gives the agent's own; otherwise 0 done, 1 failed, 2 wrong usage.";
