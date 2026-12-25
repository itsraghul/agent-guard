//! What runs when a coding agent calls wt-guard from one of its hooks.
//!
//! Three rules, each because of how Claude Code treats a hook (hooks reference, read on
//! 2026-12-24):
//! - **Never fail.** Exit status 2 blocks the command the agent was about to run, or stops it
//!   from ending its turn. So whatever goes wrong, the caller exits 0 and the reason goes to
//!   `hook.log` in the state directory.
//! - **Print nothing.** What a `SessionStart` hook prints is added to the model's context.
//! - **Give up in time.** A hook that hangs holds the agent. Work runs under a time budget;
//!   when it runs out the hook returns and says so in the log. A snapshot that was cut short
//!   leaves no ref behind, so nothing half-made is ever listed.
//!
//! What each event does:
//! - `PreToolUse` for the Bash tool: nothing, unless the command matches a rule in
//!   [`crate::danger`]. Then the worktree the session is in is snapshotted, and so is every
//!   worktree the command could reach, which [`crate::reach`] works out.
//! - `PreToolUse` for any other tool: nothing.
//! - Every other event (`SessionStart`, `Stop`, `SubagentStop`, `SessionEnd`): one snapshot of
//!   the worktree the session is in. An unchanged worktree costs a comparison and adds nothing.

use crate::danger;
use crate::error::{Context, Error, Result};
use crate::reach::{self, World};
use crate::repo::Worktree;
use crate::snapshot::{self, Outcome};
use crate::store;
use crate::util;
use crate::vault;
use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// What an agent told the hook. Only the fields wt-guard uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// `hook_event_name`, as sent: `Stop`, `PreToolUse`, …
    pub name: String,
    pub session: Option<String>,
    /// The session's working directory when the hook fired. It follows `cd`.
    pub cwd: Option<PathBuf>,
    pub tool: Option<String>,
    /// `tool_input.command`, for the Bash tool.
    pub command: Option<String>,
}

/// Reads the JSON object Claude Code writes to a hook's standard input. Fields wt-guard does
/// not use are ignored, so a newer Claude Code that adds some still parses.
pub fn parse_claude(input: &[u8]) -> Result<Event> {
    let value: serde_json::Value =
        serde_json::from_slice(input).context("the hook input is not JSON")?;
    let text = |v: &serde_json::Value, key: &str| {
        v.get(key)
            .and_then(|field| field.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let name = text(&value, "hook_event_name")
        .ok_or_else(|| Error::new("the hook input has no hook_event_name"))?;
    Ok(Event {
        name,
        session: text(&value, "session_id"),
        cwd: text(&value, "cwd").map(PathBuf::from),
        tool: text(&value, "tool_name"),
        command: value.get("tool_input").and_then(|t| text(t, "command")),
    })
}

/// What an event calls for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Job {
    /// Snapshot the worktree the session is in.
    Here { trigger: String },
    /// A destructive command is about to run: snapshot everything it could reach.
    Before { rule: danger::Rule, command: String },
}

/// `None` when the event needs no work. Deciding this starts no program and reads no file.
pub fn job_for(event: &Event) -> Option<Job> {
    if event.name == "PreToolUse" {
        if event.tool.as_deref() != Some("Bash") {
            return None;
        }
        let command = event.command.as_deref()?;
        let rule = danger::destructive(command)?;
        return Some(Job::Before {
            rule,
            command: command.to_string(),
        });
    }
    Some(Job::Here {
        trigger: format!("claude:{}", kebab(&event.name)),
    })
}

/// `SubagentStop` → `subagent-stop`.
fn kebab(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars().filter(|c| c.is_ascii_alphanumeric()) {
        if c.is_ascii_uppercase() && !out.is_empty() {
            out.push('-');
        }
        out.push(c.to_ascii_lowercase());
    }
    out
}

/// How long the hook may take. Claude Code waits for `PreToolUse` and `SessionEnd`, so those
/// are kept short; the others are meant to be configured with `"async": true`.
fn budget_for(event: &Event) -> Duration {
    if let Some(ms) = std::env::var("WT_GUARD_HOOK_BUDGET_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Duration::from_millis(ms);
    }
    match event.name.as_str() {
        "PreToolUse" | "SessionEnd" => Duration::from_secs(10),
        _ => Duration::from_secs(60),
    }
}

/// Handles one Claude Code hook call. Returns normally whatever happens.
pub fn claude(input: &[u8]) {
    let started = Instant::now();
    // A panic must not print: on some events Claude Code shows a hook's output to the model.
    std::panic::set_hook(Box::new(|_| {}));
    let event = match parse_claude(input) {
        Ok(event) => event,
        Err(e) => {
            log(&format!("- error: {e}"));
            return;
        }
    };
    let Some(job) = job_for(&event) else {
        return;
    };
    let budget = budget_for(&event);

    let (done, wait) = mpsc::channel();
    let (worker_event, worker_job) = (event.clone(), job.clone());
    thread::spawn(move || {
        let result = std::panic::catch_unwind(|| carry_out(&worker_event, &worker_job));
        let _ = done.send(result);
    });
    let outcome = match wait.recv_timeout(budget) {
        Ok(Ok(Ok(lines))) if lines.is_empty() => "nothing to snapshot".to_string(),
        Ok(Ok(Ok(lines))) => lines.join("; "),
        Ok(Ok(Err(e))) => format!("error: {e}"),
        Ok(Err(_)) => "error: wt-guard failed internally".to_string(),
        // Returning ends the process, and the worker with it.
        Err(_) => format!("gave up after {} ms", budget.as_millis()),
    };
    let what = match &job {
        Job::Here { .. } => event.name.clone(),
        Job::Before { rule, .. } => format!("{} before `{}`", event.name, rule.label),
    };
    log(&format!(
        "{what} session={} {} ms: {outcome}",
        event.session.as_deref().unwrap_or("-"),
        started.elapsed().as_millis()
    ));
}

/// Takes the snapshots a job asks for and describes each in a few words for the log.
fn carry_out(event: &Event, job: &Job) -> Result<Vec<String>> {
    let cwd = match &event.cwd {
        Some(cwd) => cwd.clone(),
        None => std::env::current_dir().context("the hook input has no cwd")?,
    };
    let (worktrees, trigger, note) = match job {
        Job::Here { trigger } => match Worktree::discover(&cwd) {
            Ok(wt) => (vec![wt], trigger.clone(), None),
            Err(_) => return Ok(vec![format!("{} is not in a git worktree", cwd.display())]),
        },
        Job::Before { rule, command } => (
            targets(&cwd, command),
            store::BEFORE_COMMAND.to_string(),
            Some(format!("taken before a command matching: {}", rule.label)),
        ),
    };
    let opts = snapshot::Options {
        trigger,
        max_file_bytes: snapshot::DEFAULT_MAX_FILE_BYTES,
        force: false,
        vault: Some(vault::Limits::default()),
        session: event.session.clone(),
        note,
    };
    let mut lines = Vec::new();
    // Side by side, a few at a time: the agent is waiting, and each snapshot is mostly git.
    for batch in worktrees.chunks(8) {
        let results: Vec<String> = thread::scope(|scope| {
            let running: Vec<_> = batch
                .iter()
                .map(|wt| scope.spawn(|| describe(wt, snapshot::snapshot(wt, &opts))))
                .collect();
            running
                .into_iter()
                .map(|r| r.join().unwrap_or_else(|_| "error: snapshot failed".into()))
                .collect()
        });
        lines.extend(results);
    }
    Ok(lines)
}

fn describe(wt: &Worktree, outcome: Result<Outcome>) -> String {
    let at = wt.top.display();
    match outcome {
        Ok(Outcome::Created(c)) => format!("{} of {at}", c.id),
        Ok(Outcome::Unchanged { id }) => format!("{at} unchanged since {id}"),
        Ok(Outcome::Busy) => format!("{at} is being snapshotted by another process"),
        Err(e) => format!("error for {at}: {e}"),
    }
}

/// More worktrees than this are not snapshotted for one command.
const MAX_TARGETS: usize = 32;

/// The worktrees a destructive command could reach: the one the session is in, any the command
/// is aimed at, and, for a command that deletes directories, any that lie under a directory it
/// is aimed at (`rm -rf .claude/worktrees`).
pub fn targets(cwd: &Path, command: &str) -> Vec<Worktree> {
    // git reports a worktree's top with symlinks resolved, so paths are compared that way.
    let real = |p: &Path| p.canonicalize().ok();
    let cwd = real(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let world = World {
        home: std::env::var_os("HOME").map(PathBuf::from),
        is_dir: &|p| p.is_dir(),
    };
    let reach = reach::reach(command, &cwd, &world);
    let mut aimed: Vec<(PathBuf, bool)> = Vec::new();
    for target in &reach.targets {
        // What is not on disk cannot be destroyed.
        for path in reach::on_disk(&target.path) {
            if let Some(path) = real(&path)
                && !aimed.contains(&(path.clone(), target.sweeps))
            {
                aimed.push((path, target.sweeps));
            }
        }
    }

    // Where to look for a worktree. A directory outside every repository can hold worktrees,
    // so when it is swept the entries directly in it are looked at too.
    let mut look: Vec<PathBuf> = vec![cwd];
    for (path, sweeps) in &aimed {
        look.push(path.clone());
        if *sweeps && path.is_dir() && !path.join(".git").exists() {
            let entries = fs::read_dir(path).into_iter().flatten().flatten();
            look.extend(
                entries
                    .take(MAX_ENTRIES)
                    .map(|e| e.path())
                    .filter(|p| p.join(".git").exists()),
            );
        }
    }

    let mut chosen: Vec<Worktree> = Vec::new();
    let mut listed: Vec<PathBuf> = Vec::new(); // repositories whose worktrees are in `tops`
    let mut tops: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for point in &look {
        let dir = if point.is_dir() {
            point.as_path()
        } else {
            point.parent().unwrap_or(point)
        };
        if !seen.insert(dir.to_path_buf()) {
            continue;
        }
        if let Ok(wt) = Worktree::discover(dir) {
            if !listed.contains(&wt.common_dir) {
                listed.push(wt.common_dir.clone());
                for top in wt.all_worktrees().unwrap_or_default() {
                    tops.extend(real(&top));
                }
            }
            if !chosen.iter().any(|c| c.top == wt.top) {
                chosen.push(wt);
            }
        }
    }

    let reached = |top: &Path| {
        // `git worktree remove fox` takes the end of a path, not only a path.
        reach.names.iter().any(|name| top.ends_with(name))
            || aimed
                .iter()
                .any(|(dir, sweeps)| *sweeps && top.starts_with(dir))
    };
    for top in tops.iter().filter(|top| reached(top)) {
        if !chosen.iter().any(|c| c.top == **top)
            && let Ok(wt) = Worktree::discover(top)
        {
            chosen.push(wt);
        }
    }
    chosen.truncate(MAX_TARGETS);
    chosen
}

/// Entries looked at in a named directory that is not a repository.
const MAX_ENTRIES: usize = 1_000;

const LOG_LIMIT: u64 = 1024 * 1024;

/// The hook's log, or `None` when there is no state directory.
pub fn log_path() -> Option<PathBuf> {
    Some(agent_session::state_dir("wt-guard")?.join("hook.log"))
}

/// Appends one line to the hook log. A log that cannot be written is not an error: the
/// hook's job is the snapshot.
fn log(line: &str) {
    let Some(path) = log_path() else {
        return;
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // Keep one old file, so the log never grows past twice the limit.
    if fs::metadata(&path).is_ok_and(|m| m.len() > LOG_LIMIT) {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn event(json: &str) -> Event {
        parse_claude(json.as_bytes()).unwrap()
    }

    #[test]
    fn only_the_fields_in_use_are_read() {
        let e = event(
            r#"{"session_id":"abc","prompt_id":"p","transcript_path":"/t.jsonl","cwd":"/w/repo",
                "permission_mode":"default","hook_event_name":"PreToolUse","tool_name":"Bash",
                "tool_input":{"command":"npm test","description":"d","timeout":120000},
                "tool_use_id":"toolu_1","a_field_from_the_future":{"x":[1,2]}}"#,
        );
        assert_eq!(e.name, "PreToolUse");
        assert_eq!(e.session.as_deref(), Some("abc"));
        assert_eq!(e.cwd.as_deref(), Some(Path::new("/w/repo")));
        assert_eq!(e.tool.as_deref(), Some("Bash"));
        assert_eq!(e.command.as_deref(), Some("npm test"));

        let bare = event(r#"{"hook_event_name":"Stop"}"#);
        assert_eq!((bare.session, bare.cwd, bare.command), (None, None, None));
        assert!(parse_claude(b"not json").is_err());
        assert!(parse_claude(b"{}").is_err());
        assert!(parse_claude(b"[1]").is_err());
        // Wrong types are treated as missing, not as a failure.
        let odd = event(r#"{"hook_event_name":"Stop","cwd":7,"tool_input":"x"}"#);
        assert_eq!((odd.cwd, odd.command), (None, None));
    }

    #[test]
    fn each_event_gets_the_right_job() {
        let bash = |command: &str| {
            let json = serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash",
                "tool_input": {"command": command}});
            job_for(&event(&json.to_string()))
        };
        assert_eq!(bash("cargo test"), None);
        assert_eq!(bash("ls -la && git status"), None);
        match bash("git worktree remove --force ../wt") {
            Some(Job::Before { rule, command }) => {
                assert_eq!(rule.label, "git worktree remove");
                assert_eq!(command, "git worktree remove --force ../wt");
            }
            other => panic!("{other:?}"),
        }
        // Another tool, or a Bash call with no command, is not ours to judge.
        let edit = r#"{"hook_event_name":"PreToolUse","tool_name":"Edit","tool_input":{"command":"rm -rf x"}}"#;
        assert_eq!(job_for(&event(edit)), None);
        assert_eq!(
            job_for(&event(
                r#"{"hook_event_name":"PreToolUse","tool_name":"Bash"}"#
            )),
            None
        );

        for (name, trigger) in [
            ("SessionStart", "claude:session-start"),
            ("Stop", "claude:stop"),
            ("SubagentStop", "claude:subagent-stop"),
            ("SessionEnd", "claude:session-end"),
        ] {
            let json = format!(r#"{{"hook_event_name":"{name}"}}"#);
            assert_eq!(
                job_for(&event(&json)),
                Some(Job::Here {
                    trigger: trigger.to_string()
                })
            );
        }
    }
}
