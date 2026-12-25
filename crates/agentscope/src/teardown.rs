//! The order in which the processes of a session are stopped: they get time to exit by
//! themselves, then SIGTERM, then SIGKILL. Every step looks again at what is running, because
//! processes start others while they are being stopped.

use crate::platform::Events;
use crate::signal::{self, Outcome};
use crate::tracker::{Member, Tracker};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Between SIGTERM and SIGKILL.
const TERM_WAIT: Duration = Duration::from_secs(5);

/// After this long of repeated SIGKILL, what is left cannot be killed.
const GIVE_UP: Duration = Duration::from_secs(5);

/// How often to look in the meantime.
pub const TICK: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, PartialEq)]
enum Phase {
    Grace { until: Instant },
    Terminate { until: Instant },
    Kill { until: Instant },
}

/// A process that was sent a signal, and the last one it got.
#[derive(Clone, Debug, PartialEq)]
pub struct Stopped {
    pub pid: i32,
    pub name: String,
    pub signal: &'static str,
}

pub struct Teardown {
    phase: Phase,
    /// What the environment of everything in the session has in it.
    mark: String,
    /// What was running at the last pass, by unique id. `None` before the first one.
    last: Option<Vec<u64>>,
    /// By unique id. Each process gets SIGTERM once.
    pub stopped: BTreeMap<u64, Stopped>,
    pub problems: Vec<String>,
}

impl Teardown {
    /// `grace` is how long processes may take to exit by themselves.
    pub fn begin(grace: Duration, mark: String) -> Teardown {
        Teardown {
            phase: Phase::Grace {
                until: Instant::now() + grace,
            },
            mark,
            last: None,
            stopped: BTreeMap::new(),
            problems: Vec::new(),
        }
    }

    /// Ends the grace period.
    pub fn hurry(&mut self) {
        if let Phase::Grace { .. } = self.phase {
            self.phase = Phase::Grace {
                until: Instant::now(),
            };
        }
    }

    /// One pass, right after a full scan. True when there is nothing left to do.
    ///
    /// Processes that nothing but the mark connects to the session are looked for at the start,
    /// and again whenever one has gone: it may have started another before it went, and on a
    /// busy machine we can be too late to see how.
    pub fn step(&mut self, tracker: &mut Tracker, events: &Events) -> bool {
        let mut running = to_stop(tracker);
        let gone = |id: &u64| !running.iter().any(|m| m.id == *id);
        if self.last.as_ref().is_none_or(|last| last.iter().any(gone)) {
            tracker.find_marked(&self.mark, events);
            running = to_stop(tracker);
        }
        self.last = Some(running.iter().map(|m| m.id).collect());
        if running.is_empty() {
            return true;
        }
        let now = Instant::now();
        match self.phase {
            Phase::Grace { until } if now < until => {}
            Phase::Grace { .. } => {
                self.phase = Phase::Terminate {
                    until: now + TERM_WAIT,
                };
                self.terminate(&running);
            }
            Phase::Terminate { until } if now < until => self.terminate(&running),
            // The next pass, a moment later, begins with it.
            Phase::Terminate { .. } => {
                self.phase = Phase::Kill {
                    until: now + GIVE_UP,
                };
            }
            Phase::Kill { until } => {
                if now >= until {
                    for m in &running {
                        self.problem(format!("could not be stopped: {}", label(m)));
                    }
                    return true;
                }
                self.send(&running, libc::SIGKILL, "KILL");
            }
        }
        false
    }

    /// Scans and steps until done, for a session nobody is watching any more.
    pub fn finish(&mut self, tracker: &mut Tracker, events: &Events) {
        loop {
            tracker.scan(events);
            if self.step(tracker, events) {
                return;
            }
            events.wait(TICK);
        }
    }

    /// SIGTERM to every process that has not had one, including any that appeared since.
    fn terminate(&mut self, running: &[Member]) {
        let new: Vec<Member> = running
            .iter()
            .filter(|m| !self.stopped.contains_key(&m.id))
            .cloned()
            .collect();
        self.send(&new, libc::SIGTERM, "TERM");
    }

    fn send(&mut self, members: &[Member], sig: i32, name: &'static str) {
        for m in members {
            match signal::deliver(&m.process, sig) {
                Outcome::Sent => {}
                Outcome::Gone => continue,
                Outcome::Refused => self.problem(format!("refused to signal {}", label(m))),
                Outcome::Failed(e) => self.problem(format!("cannot signal {}: {e}", label(m))),
            }
            let stopped = Stopped {
                pid: m.process.pid,
                name: m.process.command.clone(),
                signal: name,
            };
            self.stopped.insert(m.id, stopped);
        }
    }

    fn problem(&mut self, text: String) {
        if !self.problems.contains(&text) {
            self.problems.push(text);
        }
    }
}

fn to_stop(tracker: &Tracker) -> Vec<Member> {
    let running = tracker.running().into_iter();
    running.filter(|m| !m.kept).collect()
}

fn label(m: &Member) -> String {
    format!("{} ({})", m.process.command, m.process.pid)
}
