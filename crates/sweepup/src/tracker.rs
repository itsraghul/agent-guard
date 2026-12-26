//! The set of processes that descend from the agent.
//!
//! From sweepup-mcp, `src/tracker.rs`, with processes to keep and a start from the ledger added.
//!
//! macOS keeps, for every process, the unique id of the process that forked it. It does not
//! change when that parent exits and the process moves to launchd, so a process belongs to the
//! session exactly when its original parent does. Two things have to be caught in time. A middle
//! process may live for a fraction of a millisecond, and once it has been reaped, nothing
//! connects what it started to the agent. And when a process execs after it has moved to
//! launchd, the record of its original parent is overwritten. What has been recorded here stays
//! recorded, because a process keeps its own id through both. That is why a fork event is
//! answered at once, on a real-time thread, first by looking at the children of the process
//! that forked.

use crate::platform::{self, Events, Pid, Process};
use std::collections::HashMap;

/// Limits, so that an agent that forks without end cannot keep us from noticing that it is time
/// to stop. What is left over is picked up on the next round.
const FORK_LIMIT: usize = 256;
const SCAN_LIMIT: usize = 5;

struct Entry {
    pid: Pid,
    /// The unique id of the process that started it.
    parent_id: u64,
    /// `None` for a process that runs as another user. It cannot be checked or signalled, but
    /// what it starts can be ours again, so its id is kept.
    process: Option<Process>,
    running: bool,
    /// To be left alone: its name is on the list, or a process above it is kept.
    kept: bool,
}

/// A running process of the session.
#[derive(Clone, Debug, PartialEq)]
pub struct Member {
    pub id: u64,
    pub process: Process,
    pub kept: bool,
}

#[derive(Default)]
pub struct Tracker {
    /// By unique id. Exited processes stay until a full scan has collected their children.
    known: HashMap<u64, Entry>,
    /// Our own processes, which the agent's process started too.
    ours: Vec<u64>,
    keep: Vec<String>,
}

impl Tracker {
    pub fn new(keep: Vec<String>, ours: Vec<u64>) -> Tracker {
        Tracker {
            known: HashMap::new(),
            ours,
            keep,
        }
    }

    /// Starts with a process whose unique id is known. If it has exited since, what it started
    /// is still found. False if the pid belongs to something else now.
    pub fn start_from(&mut self, pid: Pid, id: u64, kept: bool, events: &Events) -> bool {
        let parent_id = platform::lineage(pid).map_or(0, |l| l.parent_id);
        self.add(pid, id, parent_id, kept, events);
        self.known[&id].running
    }

    /// Records `pid` if it is a new descendant.
    fn consider(&mut self, pid: Pid, events: &Events) -> bool {
        let Some(l) = platform::lineage(pid) else {
            return false;
        };
        if self.known.contains_key(&l.id) || self.ours.contains(&l.id) {
            return false;
        }
        match self.known.get(&l.parent_id).map(|parent| parent.kept) {
            Some(kept) => {
                self.add(pid, l.id, l.parent_id, kept, events);
                true
            }
            None => false,
        }
    }

    fn add(&mut self, pid: Pid, id: u64, parent_id: u64, kept: bool, events: &Events) {
        // Watch first and read second: a fork in between is then reported, not missed. Watching
        // fails when the process has exited already, which the next lines find out as well.
        let _ = events.watch_process(pid);
        let process = platform::process(pid);
        // The pid could have been reused between the calls. Then this is not the process whose
        // ancestry was checked, and it must not be recorded.
        let running = platform::lineage(pid).is_some_and(|l| l.id == id)
            && !process.as_ref().is_some_and(|p| p.exited);
        let process = process.filter(|_| running);
        let kept = kept || process.as_ref().is_some_and(|p| is_named(&self.keep, p));
        self.known.insert(
            id,
            Entry {
                pid,
                parent_id,
                process,
                running,
                kept,
            },
        );
    }

    /// Answers fork events: reads the children of the processes that forked, then their
    /// children. A few system calls, so it usually gets there before a middle process is gone.
    pub fn forked(&mut self, mut parents: Vec<Pid>, events: &Events) {
        for _ in 0..FORK_LIMIT {
            let Some(parent) = parents.pop() else { return };
            for child in platform::child_pids(parent) {
                if self.consider(child, events) {
                    parents.push(child);
                    // It may be one of several, and more may have come since.
                    parents.push(parent);
                }
            }
        }
    }

    /// Looks at every process on the machine, usually until a pass finds nothing new. This is
    /// what finds processes that have already moved to launchd.
    pub fn scan(&mut self, events: &Events) {
        self.refresh();
        let finished: Vec<u64> = self
            .known
            .iter()
            .filter(|(_, e)| !e.running)
            .map(|(id, _)| *id)
            .collect();
        for _ in 0..SCAN_LIMIT {
            let mut found = false;
            for pid in platform::all_pids() {
                found |= self.consider(pid, events);
            }
            if !found {
                break;
            }
        }
        // These had exited before the scan began, so they cannot have children it did not see.
        // Without this, an agent that keeps starting short commands would grow the map forever.
        for id in finished {
            self.known.remove(&id);
        }
    }

    /// Adds orphans that were started with `variable` in their environment. The backstop for a
    /// process whose way back to the agent is lost.
    ///
    /// The variable alone proves nothing. `open` hands the caller's environment to the app it
    /// opens, so a browser opened for a login has it, and an editor may hand it to a new window.
    /// Those have a parent that is still there, or were started by launchd itself. A process
    /// that was missed has lost the one that started it.
    pub fn find_marked(&mut self, variable: &str, events: &Events) {
        for pid in platform::all_pids() {
            let Some(l) = platform::lineage(pid) else {
                continue;
            };
            if !self.known.contains_key(&l.id)
                && !self.ours.contains(&l.id)
                && platform::is_orphan(pid)
                && platform::has_variable(pid, variable)
            {
                self.add(pid, l.id, l.parent_id, false, events);
            }
        }
    }

    /// Notes which processes have exited, and what the others are called now: many start as a
    /// copy of their parent and exec something else.
    fn refresh(&mut self) {
        for (id, entry) in self.known.iter_mut().filter(|(_, e)| e.running) {
            let now = platform::process(entry.pid);
            // Asked second, so that a match means `now` is about the same process.
            let same = platform::lineage(entry.pid).is_some_and(|l| l.id == *id);
            entry.running = same && !now.as_ref().is_some_and(|p| p.exited);
            entry.process = now.filter(|_| entry.running);
            entry.kept |= entry
                .process
                .as_ref()
                .is_some_and(|p| is_named(&self.keep, p));
        }
        // A process can start another before we have seen its new name. Older ones come first,
        // so that this reaches grandchildren too.
        let mut ids: Vec<u64> = self.known.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            let parent = self.known[&id].parent_id;
            if self.known.get(&parent).is_some_and(|p| p.kept)
                && let Some(entry) = self.known.get_mut(&id)
            {
                entry.kept = true;
            }
        }
    }

    /// Descendants that are running and can be signalled, oldest first, so that a parent that
    /// restarts its children is dealt with before they are.
    pub fn running(&self) -> Vec<Member> {
        let mut all: Vec<Member> = self
            .known
            .iter()
            .filter(|(_, e)| e.running)
            .filter_map(|(id, e)| {
                Some(Member {
                    id: *id,
                    process: e.process.clone()?,
                    kept: e.kept,
                })
            })
            .collect();
        all.sort_by_key(|m| m.id);
        all
    }

    /// Running descendants that belong to another user, which we have no permission to signal.
    pub fn out_of_reach(&self) -> Vec<Pid> {
        self.known
            .values()
            .filter(|e| e.running && e.process.is_none())
            .map(|e| e.pid)
            .collect()
    }

    pub fn is_running(&self, id: u64) -> bool {
        self.known.get(&id).is_some_and(|e| e.running)
    }
}

/// Whether the process has one of these names. The system cuts long names short, so a name that
/// was cut matches everything it could have been: sparing too much is the safe side.
fn is_named(names: &[String], process: &Process) -> bool {
    let command = &process.command;
    let cut = command.len() >= platform::NAME_LIMIT;
    names
        .iter()
        .any(|name| name == command || (cut && name.starts_with(command.as_str())))
}
