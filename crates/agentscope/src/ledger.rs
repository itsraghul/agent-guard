//! The record of a session: one JSON file, readable by the person only.
//!
//! It is what a later sweep works from when the watcher was killed, and what `ps` shows. Only
//! the names of processes are kept, never their arguments, which can hold tokens.

use crate::brand;
use crate::platform::{self, Pid, Process};
use crate::teardown::Teardown;
use crate::tracker::{Member, Tracker};
use serde_json::{Value, json};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Records of sessions that ended longer ago than this are removed.
const FORGET_AFTER: u64 = 30 * 24 * 3_600;

/// Which process, beyond doubt: pids are reused, the other two are not.
#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub pid: Pid,
    pub id: u64,
    /// Microseconds since 1970.
    pub started: u64,
}

impl Identity {
    pub fn of(pid: Pid) -> Option<Identity> {
        let id = platform::lineage(pid)?.id;
        let started = platform::process(pid).filter(|p| !p.exited)?.started;
        Some(Identity { pid, id, started })
    }

    pub fn is_alive(&self) -> bool {
        Identity::of(self.pid).as_ref() == Some(self)
    }

    fn to_json(&self) -> Value {
        json!({ "pid": self.pid, "id": self.id, "started": self.started })
    }

    fn from_json(v: &Value) -> Option<Identity> {
        Some(Identity {
            pid: Pid::try_from(v["pid"].as_i64()?).ok()?,
            id: v["id"].as_u64()?,
            started: v["started"].as_u64()?,
        })
    }
}

/// A process as the ledger has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Recorded {
    pub identity: Identity,
    pub name: String,
    pub kept: bool,
}

impl Recorded {
    /// The process, if it still is the one that was recorded.
    pub fn now(&self) -> Option<Process> {
        platform::process(self.identity.pid).filter(|_| self.identity.is_alive())
    }
}

#[derive(Clone, Debug)]
pub struct Ledger {
    pub session: String,
    pub agent_name: String,
    /// The process that became the agent.
    pub agent: Identity,
    pub monitor: Identity,
    pub boot: String,
    pub cwd: String,
    pub keep: Vec<String>,
    /// Seconds since 1970.
    pub started: u64,
    pub processes: Vec<Recorded>,
    /// `None` while the session runs.
    pub ended: Option<Value>,
}

impl Ledger {
    /// What the environment of everything in the session has in it.
    pub fn mark(&self) -> String {
        format!("{}={}", brand::SESSION_VAR, self.session)
    }

    /// Whether process ids in it mean anything: they do not after a restart.
    pub fn is_this_boot(&self) -> bool {
        platform::boot_session().as_deref() == Some(&self.boot)
    }

    pub fn agent_alive(&self) -> bool {
        self.is_this_boot() && self.agent.is_alive()
    }

    pub fn monitor_alive(&self) -> bool {
        self.is_this_boot() && self.monitor.is_alive()
    }

    pub fn set_processes(&mut self, members: &[Member]) {
        self.processes = members
            .iter()
            .map(|m| Recorded {
                identity: Identity {
                    pid: m.process.pid,
                    id: m.id,
                    started: m.process.started,
                },
                name: m.process.command.clone(),
                kept: m.kept,
            })
            .collect();
    }

    pub fn end(&mut self, reason: &str, teardown: &Teardown, tracker: &Tracker) {
        let left = tracker.running();
        let mut problems = teardown.problems.clone();
        let foreign = tracker.out_of_reach();
        if !foreign.is_empty() {
            problems.push(format!("left running, owned by another user: {foreign:?}"));
        }
        let stopped: Vec<Value> = teardown
            .stopped
            .values()
            .map(|s| json!({ "pid": s.pid, "name": s.name, "signal": s.signal }))
            .collect();
        self.set_processes(&left);
        self.ended = Some(json!({
            "at": agent_session::utc_iso(now()),
            "reason": reason,
            "stopped": stopped,
            "problems": problems,
        }));
    }

    pub fn to_json(&self) -> Value {
        let processes: Vec<Value> = self
            .processes
            .iter()
            .map(|p| {
                let mut v = p.identity.to_json();
                v["name"] = json!(p.name);
                v["kept"] = json!(p.kept);
                v
            })
            .collect();
        json!({
            "version": 1,
            "session_id": self.session,
            "agent": { "name": self.agent_name, "process": self.agent.to_json() },
            "monitor": self.monitor.to_json(),
            "boot_session": self.boot,
            "cwd": self.cwd,
            "keep": self.keep,
            "started_at": agent_session::utc_iso(self.started),
            "started": self.started,
            "processes": processes,
            "state": if self.ended.is_some() { "ended" } else { "running" },
            "ended": self.ended,
        })
    }

    fn from_json(v: &Value) -> Option<Ledger> {
        let text = |v: &Value| v.as_str().map(str::to_string);
        (v["version"] == 1).then_some(())?;
        Some(Ledger {
            session: text(&v["session_id"])?,
            agent_name: text(&v["agent"]["name"])?,
            agent: Identity::from_json(&v["agent"]["process"])?,
            monitor: Identity::from_json(&v["monitor"])?,
            boot: text(&v["boot_session"])?,
            cwd: text(&v["cwd"])?,
            keep: v["keep"].as_array()?.iter().filter_map(text).collect(),
            started: v["started"].as_u64()?,
            processes: v["processes"]
                .as_array()?
                .iter()
                .map(|p| {
                    Some(Recorded {
                        identity: Identity::from_json(p)?,
                        name: text(&p["name"])?,
                        kept: p["kept"].as_bool()?,
                    })
                })
                .collect::<Option<Vec<Recorded>>>()?,
            ended: Some(v["ended"].clone()).filter(|e| !e.is_null()),
        })
    }

    /// Replaces the file in one step, so a reader never sees half of it.
    pub fn write(&self) -> Result<(), String> {
        let dir = dir()?;
        let file = dir.join(format!("{}.json", self.session));
        let fresh = dir.join(format!("{}.new{}", self.session, platform::own_pid()));
        let write = || -> std::io::Result<()> {
            let mut out = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&fresh)?;
            out.write_all(format!("{:#}\n", self.to_json()).as_bytes())?;
            fs::rename(&fresh, &file)
        };
        write().map_err(|e| format!("cannot write {}: {e}", file.display()))
    }

    pub fn read(session: &str) -> Option<Ledger> {
        load(&dir().ok()?.join(format!("{session}.json")))
    }
}

fn load(file: &Path) -> Option<Ledger> {
    let ledger = Ledger::from_json(&serde_json::from_slice(&fs::read(file).ok()?).ok()?)?;
    // A copy under another name would be cleaned up twice.
    (file.file_stem()?.to_str()? == ledger.session).then_some(ledger)
}

fn dir() -> Result<PathBuf, String> {
    let base = agent_session::state_dir(brand::NAME)
        .ok_or("cannot find a state directory: set HOME or XDG_STATE_HOME")?;
    let dir = base.join("sessions");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Every session on record, oldest first. Files that cannot be read are passed over.
pub fn all() -> Result<Vec<Ledger>, String> {
    let entries = fs::read_dir(dir()?).map_err(|e| format!("cannot list the sessions: {e}"))?;
    let mut all: Vec<Ledger> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "json"))
        .filter_map(|p| load(&p))
        .collect();
    all.sort_by(|a, b| a.session.cmp(&b.session));
    Ok(all)
}

/// Removes the records of sessions that ended long ago.
pub fn forget_old() {
    for ledger in all().unwrap_or_default() {
        if ledger.ended.is_some()
            && now().saturating_sub(ledger.started) > FORGET_AFTER
            && let Ok(dir) = dir()
        {
            let _ = fs::remove_file(dir.join(format!("{}.json", ledger.session)));
        }
    }
}

/// Held by a sweep, so that two do not clean up the same session. `None` if one is running.
pub fn sweep_lock() -> Option<File> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir().ok()?.join("sweep.lock"))
        .ok()?;
    file.try_lock().is_ok().then_some(file)
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A ULID: the time first, so that ids sort in the order the sessions were started.
pub fn new_session_id() -> Result<String, String> {
    let mut random = [0u8; 10];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut random))
        .map_err(|e| format!("cannot make a session id: {e}"))?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    Ok(ulid(millis, random))
}

fn ulid(millis: u128, random: [u8; 10]) -> String {
    let digits = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
    let random = random.iter().fold(0u128, |n, b| n << 8 | u128::from(*b));
    let value = millis << 80 | random;
    let text: String = (0..26)
        .rev()
        .map(|i| digits[(value >> (i * 5) & 31) as usize] as char)
        .collect();
    format!("{}{text}", brand::ID_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_ids_are_ulids_and_sort_by_time() {
        // The example from the ULID specification.
        let id = ulid(1_469_918_176_385, [0; 10]);
        assert_eq!(id, "as_01ARYZ6S410000000000000000");
        assert!(ulid(5, [255; 10]) < ulid(6, [0; 10]));
        assert_eq!(ulid(0, [255; 10]), "as_0000000000ZZZZZZZZZZZZZZZZ");
    }

    #[test]
    fn a_ledger_survives_being_written_and_read() {
        let identity = |pid| Identity {
            pid,
            id: u64::MAX - 1,
            started: 1_766_000_000_123_456,
        };
        let ledger = Ledger {
            session: "as_X".into(),
            agent_name: "claude".into(),
            agent: identity(10),
            monitor: identity(11),
            boot: "B".into(),
            cwd: "/a \"b\"".into(),
            keep: vec!["postgres".into()],
            started: 1_766_000_000,
            processes: vec![Recorded {
                identity: identity(12),
                name: "node".into(),
                kept: true,
            }],
            ended: None,
        };
        let back = Ledger::from_json(&ledger.to_json()).unwrap();
        assert_eq!(back.to_json(), ledger.to_json());
        assert_eq!(back.processes, ledger.processes);

        // Anything missing or from another version is not a ledger this code acts on.
        for (path, value) in [
            ("/version", json!(2)),
            ("/agent/process/id", json!(null)),
            ("/processes/0/started", json!("x")),
            ("/processes/0/pid", json!(1u64 << 40)),
        ] {
            let mut bad = ledger.to_json();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(Ledger::from_json(&bad).is_none(), "{path}");
        }
    }
}
