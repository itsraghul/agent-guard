//! The watcher: a process of its own, outside the terminal's session, one for each `run`.

use crate::ledger::{self, Identity, Ledger};
use crate::platform::{self, Event, Events, Pid};
use crate::sweep;
use crate::teardown::{TICK, Teardown};
use crate::tracker::{Member, Tracker};
use std::ffi::OsString;
use std::io::Write;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// Full scan when nothing happens. Only a fallback for a missed event, and cheap: about 0.3 ms.
const POLL: Duration = Duration::from_secs(2);

/// Least time between two writes of the ledger while the session runs.
const WRITE_PAUSE: Duration = Duration::from_millis(100);

/// Never stopped, and it needs no help: wt-guard may be saving the agent's last work just when
/// the agent exits, and ends by itself within a minute.
const ALWAYS_KEEP: &str = "wt-guard";

/// What `run` tells the watcher.
#[derive(Debug, PartialEq)]
pub struct Order {
    pub session: String,
    /// The process that is about to become the agent.
    pub pid: Pid,
    pub id: u64,
    pub grace: Duration,
    pub name: String,
    pub cwd: String,
    pub keep: Vec<String>,
}

impl Order {
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            self.session.clone(),
            self.pid.to_string(),
            self.id.to_string(),
            self.grace.as_millis().to_string(),
            self.name.clone(),
            self.cwd.clone(),
        ];
        args.extend(self.keep.iter().cloned());
        args
    }

    pub fn from_args(args: &[OsString]) -> Option<Order> {
        let args: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let [session, pid, id, grace, name, cwd, keep @ ..] = args.as_slice() else {
            return None;
        };
        Some(Order {
            session: session.clone(),
            pid: pid.parse().ok()?,
            id: id.parse().ok()?,
            grace: Duration::from_millis(grace.parse().ok()?),
            name: name.clone(),
            cwd: cwd.clone(),
            keep: keep.to_vec(),
        })
    }
}

/// The step in between: leaves the terminal, starts the watcher and exits.
pub fn detach(order: &Order) -> Result<(), String> {
    platform::leave_terminal();
    let own = platform::lineage(platform::own_pid()).ok_or("cannot find this process")?;
    let program = std::env::current_exe().map_err(|e| format!("cannot find itself: {e}"))?;
    Command::new(program)
        .arg("__watch")
        .arg(own.id.to_string())
        .args(order.to_args())
        .current_dir("/")
        .stdin(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|e| format!("cannot start the watcher: {e}"))
}

/// The watcher itself. `between` is the unique id of the step in between.
pub fn watch(between: u64, order: Order) {
    match Watcher::set_up(between, order) {
        Ok(watcher) => watcher.run(),
        Err(e) => say(&e),
    }
}

/// Answers `run`, which waits for one line.
fn say(line: &str) {
    let _ = writeln!(std::io::stdout(), "{line}");
}

struct Watcher {
    events: Events,
    tracker: Tracker,
    ledger: Ledger,
    grace: Duration,
}

impl Watcher {
    fn set_up(between: u64, order: Order) -> Result<Watcher, String> {
        platform::check_support()?;
        let events = Events::new().map_err(|e| format!("cannot create an event queue: {e}"))?;
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            platform::catch(sig);
            events
                .watch_signal(sig)
                .map_err(|e| format!("cannot watch signals: {e}"))?;
        }
        let monitor = Identity::of(platform::own_pid()).ok_or("cannot find this process")?;
        let agent = Identity::of(order.pid)
            .filter(|a| a.id == order.id)
            .ok_or("the agent's process is gone")?;
        let mut keep = order.keep;
        keep.push(ALWAYS_KEEP.to_string());
        let mut tracker = Tracker::new(keep.clone(), vec![monitor.id, between]);
        tracker.start_from(agent.pid, agent.id, false, &events);
        let ledger = Ledger {
            session: order.session,
            agent_name: order.name,
            agent,
            monitor,
            boot: platform::boot_session().ok_or("cannot tell when the machine was started")?,
            cwd: order.cwd,
            keep,
            started: ledger::now(),
            processes: Vec::new(),
            ended: None,
        };
        ledger.write()?;
        Ok(Watcher {
            events,
            tracker,
            ledger,
            grace: order.grace,
        })
    }

    fn run(mut self) {
        // Whatever takes time is done by other threads, at ordinary priority. This one has to
        // answer a fork within a fraction of a millisecond.
        let (changes, inbox) = mpsc::channel();
        let writer = thread::spawn(move || write_changes(&inbox));
        let sweeper = thread::spawn(|| {
            let _ = sweep::sweep(false);
        });
        platform::react_fast();

        let (reason, teardown) = self.follow(&changes);

        drop(changes);
        let _ = writer.join();
        self.ledger.end(reason, &teardown, &self.tracker);
        let _ = self.ledger.write();
        let _ = sweeper.join();
    }

    /// Follows the session to its end.
    fn follow(&mut self, changes: &Sender<Ledger>) -> (&'static str, Teardown) {
        let mut ending: Option<(&'static str, Teardown)> = None;
        let mark = self.ledger.mark();
        let mut recorded: Vec<Member> = Vec::new();
        let mut next_scan = Instant::now() + POLL;
        self.tracker.scan(&self.events);
        // Last, with nothing left to do but wait for events: the agent may detach something as
        // its first act, and anything done in between would make this thread late for it.
        say("ready");
        loop {
            let now = Instant::now();
            if ending.is_some() || now >= next_scan {
                self.tracker.scan(&self.events);
                next_scan = now + POLL;
            }
            if ending.is_none() && !self.tracker.is_running(self.ledger.agent.id) {
                ending = Some((
                    "the agent exited",
                    Teardown::begin(self.grace, self.ledger.mark()),
                ));
                // What it started last may have come after the scan above.
                self.tracker.scan(&self.events);
            }
            if let Some((_, teardown)) = &mut ending
                && teardown.step(&mut self.tracker, &self.events)
                && let Some(done) = ending.take()
            {
                return done;
            }
            let members = self.tracker.running();
            if members != recorded {
                self.ledger.set_processes(&members);
                let _ = changes.send(self.ledger.clone());
                recorded = members;
            }

            let timeout = if ending.is_some() {
                TICK
            } else {
                next_scan.saturating_duration_since(Instant::now())
            };
            let events = self.events.wait(timeout);
            let forked: Vec<Pid> = events
                .iter()
                .filter_map(|e| match e {
                    Event::Forked(pid) => Some(*pid),
                    _ => None,
                })
                .collect();
            // First, because a middle process may be gone in a fraction of a millisecond.
            if !forked.is_empty() {
                self.tracker.forked(forked, &self.events);
                self.tracker.scan(&self.events);
            }
            for event in events {
                match event {
                    Event::Exited(pid) if pid == self.ledger.agent.pid => next_scan = now,
                    Event::Signal(libc::SIGTERM | libc::SIGINT) => {
                        ending
                            .get_or_insert_with(|| {
                                ("stopped", Teardown::begin(Duration::ZERO, mark.clone()))
                            })
                            .1
                            .hurry();
                    }
                    _ => {}
                }
            }
        }
    }
}

/// Writes the newest state of the ledger, and skips states that were replaced in the meantime.
fn write_changes(inbox: &Receiver<Ledger>) {
    while let Ok(mut newest) = inbox.recv() {
        while let Ok(newer) = inbox.try_recv() {
            newest = newer;
        }
        let _ = newest.write();
        thread::sleep(WRITE_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_order_survives_the_command_line() {
        let order = Order {
            session: "as_X".into(),
            pid: 7,
            id: 1 << 40,
            grace: Duration::from_millis(1500),
            name: "claude".into(),
            cwd: String::new(),
            keep: vec!["a b".into(), "--".into()],
        };
        let args: Vec<OsString> = order.to_args().into_iter().map(Into::into).collect();
        assert_eq!(Order::from_args(&args), Some(order));
        assert_eq!(Order::from_args(&args[..5]), None);
    }
}
