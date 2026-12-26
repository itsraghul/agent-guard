//! `run`: sets up the watcher, then turns this process into the agent.
//!
//! The agent keeps the pid the shell started, so there is nothing in between that could get the
//! terminal, Ctrl-Z, window sizes or the exit code wrong.

use crate::brand;
use crate::ledger;
use crate::monitor::Order;
use crate::platform;
use std::ffi::OsString;
use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

/// How long the watcher may take to report that it is ready. Normally a few milliseconds.
const READY: Duration = Duration::from_secs(3);

/// Returns only if the agent could not be started: the exit code a shell would give.
pub fn run(agent: &[OsString], keep: Vec<String>, grace: Duration) -> u8 {
    let mut command = Command::new(&agent[0]);
    command.args(&agent[1..]);
    match watch(&agent[0], keep, grace) {
        Ok(session) => {
            command.env(brand::SESSION_VAR, session);
        }
        // The agent matters more than what it may leave behind.
        Err(e) => {
            command.env_remove(brand::SESSION_VAR);
            eprintln!("{}: {e}; nothing will be cleaned up", brand::NAME);
        }
    }
    let error = command.exec();
    eprintln!(
        "{}: cannot run '{}': {error}",
        brand::NAME,
        agent[0].to_string_lossy()
    );
    match error.kind() {
        std::io::ErrorKind::NotFound => 127,
        _ => 126,
    }
}

/// Starts the watcher and waits until it is watching this process, so that nothing the agent
/// starts is missed. Returns the session id.
fn watch(agent: &OsString, keep: Vec<String>, grace: Duration) -> Result<String, String> {
    platform::check_support()?;
    let pid = platform::own_pid();
    let session = ledger::new_session_id()?;
    let name = std::path::Path::new(agent)
        .file_name()
        .unwrap_or(agent)
        .to_string_lossy()
        .into_owned();
    let order = Order {
        session: session.clone(),
        pid,
        id: platform::lineage(pid).ok_or("cannot find this process")?.id,
        grace,
        name,
        cwd: std::env::current_dir()
            .map(|d| d.to_string_lossy().into_owned())
            .unwrap_or_default(),
        keep,
    };
    let program = std::env::current_exe().map_err(|e| format!("cannot find itself: {e}"))?;
    // This first child starts the watcher and exits, which hands the watcher to launchd. As a
    // child of ours it would become a child of the agent, which knows nothing about it.
    let mut child = Command::new(program)
        .arg("__detach")
        .args(order.to_args())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot start the watcher: {e}"))?;
    let mut said = String::new();
    if let Some(out) = child.stdout.take()
        && platform::readable(&out, READY)
    {
        let _ = BufReader::new(out).read_line(&mut said);
    } else {
        let _ = child.kill();
        said.push_str("the watcher did not start in time");
    }
    // Collected here, or the agent would have a dead child it never started.
    let _ = child.wait();
    match said.trim_end() {
        "ready" => Ok(session),
        "" => Err("the watcher ended early".to_string()),
        problem => Err(problem.to_string()),
    }
}
