//! Everything that depends on the operating system. Only macOS is implemented.

mod macos;
pub use macos::*;

pub type Pid = i32;

/// One row of the process table.
#[derive(Clone, Debug, PartialEq)]
pub struct Process {
    pub pid: Pid,
    /// The current parent. It changes to 1 when the real parent exits.
    pub parent: Pid,
    pub group: Pid,
    pub session: Pid,
    /// Microseconds since 1970. With the pid, this identifies the process: pids are reused.
    pub started: u64,
    /// The short command name, for messages. Never used to choose a process.
    pub command: String,
    /// Exited, but its parent has not collected the exit status yet.
    pub exited: bool,
}

/// Ties a process to the one that forked it, even when it was re-parented since.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Lineage {
    /// Unique for as long as the machine is up. Unlike a pid it is never reused.
    pub id: u64,
    /// The process that forked this one. macOS overwrites it with launchd's id when a process
    /// that has been re-parented execs.
    pub parent_id: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Event {
    Forked(Pid),
    Exited(Pid),
    Signal(i32),
}
