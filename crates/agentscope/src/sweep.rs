//! Ending sessions from outside: on request, and when the watcher was killed as well.

use crate::ledger::{self, Ledger};
use crate::platform::{self, Events};
use crate::signal;
use crate::teardown::Teardown;
use crate::tracker::Tracker;
use std::thread;
use std::time::{Duration, Instant};

/// Longer than a watcher needs for all its steps.
const WATCHER_DONE: Duration = Duration::from_secs(15);

/// Cleans up after every session whose agent and watcher are both gone, and returns those
/// sessions. A session with either of them alive is not touched.
pub fn sweep(dry_run: bool) -> Result<Vec<Ledger>, String> {
    let Some(_lock) = ledger::sweep_lock() else {
        return Ok(Vec::new()); // another sweep is at it
    };
    ledger::forget_old();
    let mut done = Vec::new();
    for mut ledger in ledger::all()? {
        if ledger.ended.is_some() || ledger.agent_alive() || ledger.monitor_alive() {
            continue;
        }
        if !dry_run {
            if ledger.is_this_boot() {
                clean(&mut ledger, "agent and watcher were gone")?;
            } else {
                // Nothing of it can be running, and its pids belong to others now.
                let nothing = Teardown::begin(Duration::ZERO);
                let nobody = Tracker::new(Vec::new(), Vec::new());
                ledger.end("the machine was restarted", &nothing, &nobody);
                ledger.write()?;
            }
        }
        done.push(ledger);
    }
    Ok(done)
}

/// Ends a session now, the agent included.
pub fn stop(mut ledger: Ledger) -> Result<Ledger, String> {
    if ledger.ended.is_some() {
        return Err(format!("{} has ended already", ledger.session));
    }
    if ledger.monitor_alive()
        && let Some(watcher) = platform::process(ledger.monitor.pid)
    {
        match signal::deliver(&watcher, libc::SIGTERM) {
            signal::Outcome::Sent | signal::Outcome::Gone => {}
            other => return Err(format!("cannot reach the watcher: {other:?}")),
        }
        let started = Instant::now();
        while started.elapsed() < WATCHER_DONE {
            match Ledger::read(&ledger.session) {
                Some(now) if now.ended.is_some() => return Ok(now),
                _ if !ledger.monitor_alive() => break,
                _ => thread::sleep(Duration::from_millis(20)),
            }
        }
        // It may have finished between the two looks.
        match Ledger::read(&ledger.session) {
            Some(now) if now.ended.is_some() => return Ok(now),
            Some(now) if !now.monitor_alive() => ledger = now,
            _ => return Err("the watcher did not finish in time".to_string()),
        }
    }
    clean(&mut ledger, "stopped")?;
    Ok(ledger)
}

/// Stops what is left of a session, from the ledger. A process that was started after the last
/// entry is found as well: the kernel remembers which recorded process started it, or it has
/// the session's id in its environment.
fn clean(ledger: &mut Ledger, reason: &str) -> Result<(), String> {
    platform::check_support()?;
    let events = Events::new().map_err(|e| format!("cannot create an event queue: {e}"))?;
    let own = platform::lineage(platform::own_pid()).ok_or("cannot find this process")?;
    let mut tracker = Tracker::new(ledger.keep.clone(), vec![own.id]);
    let agent = &ledger.agent;
    tracker.start_from(agent.pid, agent.id, false, &events);
    for p in &ledger.processes {
        tracker.start_from(p.identity.pid, p.identity.id, p.kept, &events);
    }
    tracker.scan(&events);
    tracker.find_marked(&ledger.mark(), &events);
    let mut teardown = Teardown::begin(Duration::ZERO);
    teardown.finish(&mut tracker, &events);
    ledger.end(reason, &teardown, &tracker);
    ledger.write()
}
