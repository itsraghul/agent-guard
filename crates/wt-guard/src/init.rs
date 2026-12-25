//! `wt-guard init`: adds wt-guard to Claude Code's hooks.
//!
//! The settings file is someone else's, so:
//! - nothing is written before the person has seen the exact addition and agreed to it;
//! - only the addition is written: every other byte stays, and the old file is kept beside it;
//! - the result is compared with what it should mean before it replaces anything. A file this
//!   code does not understand is reported and left alone.
//!
//! Where Claude Code keeps the file, how it runs a hook command and which hooks may run in the
//! background are from its documentation, read on 2026-12-25.

use crate::error::{Context, Error, Result, bail};
use crate::json_edit;
use crate::util;
use serde_json::{Value, json};
use std::ffi::OsString;
use std::fs::{self, OpenOptions, Permissions};
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The hook events wt-guard uses, in the order a session meets them, and how each is set up.
/// Claude Code waits for the two with a timeout, so they get one; the others run in the
/// background.
const EVENTS: [(&str, Option<&str>, Mode); 5] = [
    ("SessionStart", None, Mode::Background),
    ("PreToolUse", Some("Bash"), Mode::Waits(15)),
    ("Stop", None, Mode::Background),
    ("SubagentStop", None, Mode::Background),
    ("SessionEnd", None, Mode::Waits(15)),
];

#[derive(Clone, Copy)]
enum Mode {
    Background,
    Waits(u32),
}

/// One hook that is to be added.
#[derive(Debug)]
struct Addition {
    event: &'static str,
    /// The entry as one line of JSON.
    entry: String,
}

/// What `init` would do to one settings file.
#[derive(Debug)]
pub struct Plan {
    /// The file as the person knows it; it may be a symlink.
    pub file: PathBuf,
    additions: Vec<Addition>,
    /// Events that already call wt-guard and are left as they are.
    pub present: Vec<&'static str>,
    /// `disableAllHooks` is set in this file, so nothing would run.
    pub disabled: bool,
    before: Option<Vec<u8>>,
    after: String,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.additions.is_empty()
    }

    pub fn count(&self) -> usize {
        self.additions.len()
    }

    /// The additions as JSON, the way they would stand in an empty settings file.
    pub fn preview(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        for a in &self.additions {
            lines.push(format!("    \"{}\": [{}]", a.event, a.entry));
        }
        format!("{{\n  \"hooks\": {{\n{}\n  }}\n}}", lines.join(",\n"))
    }
}

/// Claude Code's own settings file for this person.
pub fn claude_settings() -> Result<PathBuf> {
    let dir = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    dir("CLAUDE_CONFIG_DIR")
        .or_else(|| dir("HOME").map(|home| home.join(".claude")))
        .map(|dir| dir.join("settings.json"))
        .ok_or_else(|| Error::new("cannot find Claude Code's settings: HOME is not set"))
}

/// The path to have others start wt-guard by: this program by its full path, because an app started
/// from the desktop does not have the `PATH` of a terminal. When the `wt-guard` on `PATH` is
/// this same program, its path there is used, which stays right when a package manager
/// replaces what it links to.
pub fn program() -> Result<String> {
    let this = std::env::current_exe().context("cannot tell where wt-guard is installed")?;
    let real = this.canonicalize().unwrap_or_else(|_| this.clone());
    let path = std::env::var_os("PATH").unwrap_or_default();
    let on_path = std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join("wt-guard"))
        .find(|p| p.canonicalize().is_ok_and(|p| p == real));
    let program = on_path.unwrap_or(this);
    program
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::new("the path wt-guard is installed at is not valid UTF-8"))
}

/// The command to put in the settings.
pub fn hook_command() -> Result<String> {
    Ok(format!("{} hook claude", shell_word(&program()?)))
}

/// `text` as one word for `sh`, quoted only when it has to be.
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-+@%:,=".contains(c);
    if !text.is_empty() && text.chars().all(plain) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

/// Reads the settings and works out what has to be added. Nothing is written.
pub fn plan(file: &Path, command: &str) -> Result<Plan> {
    let before = match fs::read(file) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A link to nowhere is most likely a dotfiles directory that is not there now.
            if file.symlink_metadata().is_ok() {
                return bail(format!(
                    "{} is a link to a file that does not exist",
                    file.display()
                ));
            }
            None
        }
        Err(e) => return Err(e).context(format!("cannot read {}", file.display())),
    };
    let text = match &before {
        Some(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| Error::new(format!("{} is not valid UTF-8", file.display())))?,
        None => "",
    };
    let text = if text.trim().is_empty() { "{}\n" } else { text };
    let old: Value = serde_json::from_str(text).context(format!(
        "{} is not valid JSON, so it was left alone",
        file.display()
    ))?;
    let unexpected = |what: &str| {
        Error::new(format!(
            "{what} in {} is not what Claude Code documents, so the file was left alone",
            file.display()
        ))
    };
    if !old.is_object() {
        return Err(unexpected("the top level"));
    }

    let mut additions = Vec::new();
    let mut present = Vec::new();
    let mut after = text.to_string();
    let mut wanted = old.clone();
    for (event, matcher, mode) in EVENTS {
        let hooks = wanted.get("hooks");
        if hooks.is_some_and(|h| !h.is_object()) {
            return Err(unexpected("\"hooks\""));
        }
        let groups = hooks.and_then(|h| h.get(event));
        if groups.is_some_and(|g| !g.is_array()) {
            return Err(unexpected(&format!("\"{event}\"")));
        }
        if groups.is_some_and(calls_wt_guard) {
            present.push(event);
            continue;
        }
        let (value, entry) = entry(matcher, mode, command);
        let edited = if hooks.is_none() {
            json_edit::append(&after, &[], "\"hooks\": {}")
                .and_then(|t| json_edit::append(&t, &["hooks"], &format!("\"{event}\": [{entry}]")))
        } else if groups.is_none() {
            json_edit::append(&after, &["hooks"], &format!("\"{event}\": [{entry}]"))
        } else {
            json_edit::append(&after, &["hooks", event], &entry)
        };
        after = edited.ok_or_else(|| unexpected("\"hooks\""))?;
        let list = &mut wanted["hooks"][event];
        match list.as_array_mut() {
            Some(list) => list.push(value),
            None => *list = json!([value]),
        }
        additions.push(Addition { event, entry });
    }

    // The text was edited and the meaning was edited, separately. They have to agree.
    let meaning: Option<Value> = serde_json::from_str(&after).ok();
    if meaning.as_ref() != Some(&wanted) {
        return Err(unexpected("something"));
    }
    Ok(Plan {
        file: file.to_path_buf(),
        additions,
        present,
        disabled: old.get("disableAllHooks") == Some(&Value::Bool(true)),
        before,
        after,
    })
}

/// One entry for a hook event, as a value and as the line of JSON that goes into the file.
fn entry(matcher: Option<&str>, mode: Mode, command: &str) -> (Value, String) {
    let how = match mode {
        Mode::Background => "\"async\": true".to_string(),
        Mode::Waits(seconds) => format!("\"timeout\": {seconds}"),
    };
    let matcher = matcher
        .map(|m| format!("\"matcher\": {}, ", util::json_string(m)))
        .unwrap_or_default();
    let line = format!(
        "{{ {matcher}\"hooks\": [{{ \"type\": \"command\", \"command\": {}, {how} }}] }}",
        util::json_string(command)
    );
    let value = serde_json::from_str(&line).unwrap_or(Value::Null);
    (value, line)
}

/// Whether any hook in these groups runs wt-guard, wherever it is installed and whichever way
/// the command is written.
fn calls_wt_guard(groups: &Value) -> bool {
    let list = |v: &Value, key: &str| -> Vec<Value> {
        v.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    groups.as_array().into_iter().flatten().any(|group| {
        list(group, "hooks").iter().any(|hook| {
            let mut line = hook["command"].as_str().unwrap_or_default().to_string();
            for arg in list(hook, "args") {
                line.push(' ');
                line.push_str(arg.as_str().unwrap_or_default());
            }
            line.contains("wt-guard") && line.contains("hook claude")
        })
    })
}

/// Writes the planned settings. Returns where the old ones are kept, if there were any.
pub fn apply(plan: &Plan) -> Result<Option<PathBuf>> {
    // Through a symlink, so that a file kept in a dotfiles repository stays where it is.
    let real = match &plan.before {
        Some(_) => plan
            .file
            .canonicalize()
            .context(format!("cannot find {}", plan.file.display()))?,
        None => plan.file.clone(),
    };
    let dir = real
        .parent()
        .ok_or_else(|| Error::new("the settings file has no directory"))?;
    if !dir.is_dir() {
        return bail(format!(
            "{} does not exist; start Claude Code once, then run this again",
            dir.display()
        ));
    }
    let mode = match &plan.before {
        Some(_) => fs::metadata(&real)?.permissions().mode() & 0o777,
        None => 0o600,
    };
    let beside = |suffix: &str| {
        let mut name = OsString::from(real.file_name().unwrap_or_default());
        name.push(suffix);
        dir.join(name)
    };

    let stamp = util::utc_stamp_micros(util::since_epoch());
    let backup = match &plan.before {
        Some(bytes) => {
            let backup = beside(&format!(".before-wt-guard-{stamp}"));
            write_new(&backup, bytes, mode)?;
            Some(backup)
        }
        None => None,
    };
    let fresh = beside(&format!(".new-{stamp}"));
    write_new(&fresh, plan.after.as_bytes(), mode)?;

    // Claude Code writes this file too. If it did since the plan was made, start over.
    let now = match fs::read(&real) {
        Ok(bytes) => Some(bytes),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context(format!("cannot read {}", real.display())),
    };
    let placed = if now == plan.before {
        fs::rename(&fresh, &real).context(format!("cannot replace {}", real.display()))
    } else {
        bail(format!(
            "{} was changed by something else just now; nothing was written, run this again",
            plan.file.display()
        ))
    };
    if placed.is_err() {
        let _ = fs::remove_file(&fresh);
        if let Some(backup) = &backup {
            let _ = fs::remove_file(backup);
        }
    }
    placed.map(|()| backup)
}

/// Settings can hold keys, so a copy is never readable by more people than the original, not
/// even for a moment.
fn write_new(file: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let write = || -> std::io::Result<()> {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file)?;
        out.write_all(bytes)?;
        out.set_permissions(Permissions::from_mode(mode))?;
        out.sync_all()
    };
    write().context(format!("cannot write {}", file.display()))
}

/// Whether what a person typed at `[y/N]` means yes.
pub fn is_yes(answer: &str) -> bool {
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_becomes_one_shell_word() {
        assert_eq!(
            shell_word("/Users/x/.cargo/bin/wt-guard"),
            "/Users/x/.cargo/bin/wt-guard"
        );
        assert_eq!(shell_word("/a b/wt-guard"), "'/a b/wt-guard'");
        assert_eq!(shell_word("/it's/$HOME"), "'/it'\\''s/$HOME'");
    }

    #[test]
    fn only_a_clear_yes_is_a_yes() {
        for yes in ["y\n", "Y", " yes \r\n"] {
            assert!(is_yes(yes), "{yes:?}");
        }
        for no in ["", "\n", "n\n", "yep", "no yes", "yy"] {
            assert!(!is_yes(no), "{no:?}");
        }
    }

    #[test]
    fn existing_hooks_are_recognised_however_they_are_written() {
        let hook =
            |hook: Value| json!([{ "hooks": [{ "command": "other" }] }, { "hooks": [hook] }]);
        for ours in [
            json!({ "command": "wt-guard hook claude" }),
            json!({ "command": "'/a b/wt-guard' hook claude || true" }),
            json!({ "command": "/opt/wt-guard", "args": ["hook", "claude"] }),
        ] {
            assert!(calls_wt_guard(&hook(ours.clone())), "{ours}");
        }
        for other in [
            json!({ "command": "wt-guard snap" }),
            json!({ "command": "echo hook claude" }),
            json!({ "type": "prompt" }),
        ] {
            assert!(!calls_wt_guard(&hook(other.clone())), "{other}");
        }
        assert!(!calls_wt_guard(&json!(["odd", 1, { "hooks": 3 }])));
    }
}
