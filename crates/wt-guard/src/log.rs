//! Logs of what runs without anyone watching: `hook.log` and `timer.log`.

use crate::util;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

const LIMIT: u64 = 1024 * 1024;

/// Where a log is, or `None` when there is no state directory.
pub fn path(name: &str) -> Option<PathBuf> {
    Some(agent_session::state_dir("wt-guard")?.join(name))
}

/// Appends one line with the time. A log that cannot be written is not an error: the job is
/// the snapshot.
pub fn append(name: &str, line: &str) {
    let Some(path) = path(name) else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // Keep one old file, so the log never grows past twice the limit.
    if fs::metadata(&path).is_ok_and(|m| m.len() > LIMIT) {
        let _ = fs::rename(&path, path.with_extension("log.1"));
    }
    let clean: String = line
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{} {clean}", util::utc_iso(util::now_secs()));
    }
}

/// The newest line.
pub fn last(name: &str) -> Option<String> {
    let text = fs::read_to_string(path(name)?).ok()?;
    text.lines().last().map(str::to_string)
}
