//! The only place that signals anything.
//!
//! From sweepup-mcp, `src/signal.rs`.

use crate::platform::{self, Pid, Process};

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Sent,
    /// The recorded process has exited, or its pid now belongs to a different process.
    Gone,
    /// A pid this tool must never signal, whatever the record says.
    Refused,
    /// The system would not allow it.
    Failed(String),
}

/// Sends `signal` to a recorded process, if it is still that process.
///
/// The check and the signal are two system calls. For the wrong process to be hit, the recorded
/// one would have to exit and its pid be handed out again in the microseconds between them.
/// macOS hands out pids in order, so that takes a full round of the pid range.
pub fn deliver(recorded: &Process, signal: i32) -> Outcome {
    if off_limits(recorded.pid) {
        return Outcome::Refused;
    }
    match platform::process(recorded.pid) {
        Some(now) if !now.exited && same(recorded, &now) => {}
        _ => return Outcome::Gone,
    }
    match platform::kill(recorded.pid, signal) {
        Ok(()) => Outcome::Sent,
        Err(e) => Outcome::Failed(e.to_string()),
    }
}

/// 0 and negative numbers mean process groups to `kill`, -1 means everything, and 1 is launchd.
fn off_limits(pid: Pid) -> bool {
    pid <= 1 || pid == platform::own_pid()
}

fn same(recorded: &Process, now: &Process) -> bool {
    recorded.pid == now.pid && recorded.started == now.started
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn a_pid_that_belongs_to_another_process_now_is_not_signalled() {
        let mut child = Command::new("/bin/sleep").arg("30").spawn().unwrap();
        let real = platform::process(child.id() as Pid).unwrap();
        let mut old = real.clone();
        old.started -= 1;
        assert_eq!(deliver(&old, libc::SIGKILL), Outcome::Gone);
        assert!(child.try_wait().unwrap().is_none());
        assert_eq!(deliver(&real, libc::SIGKILL), Outcome::Sent);
        child.wait().unwrap();
        assert_eq!(deliver(&real, libc::SIGKILL), Outcome::Gone);
    }

    #[test]
    fn groups_launchd_and_ourselves_are_refused() {
        let own = platform::process(platform::own_pid()).unwrap();
        for pid in [-1, 0, 1, own.pid] {
            let target = Process { pid, ..own.clone() };
            assert_eq!(deliver(&target, 0), Outcome::Refused, "{pid}");
        }
    }
}
