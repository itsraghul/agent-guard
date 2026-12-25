//! `wt-guard init`: the hooks are added, and the settings file is otherwise as it was.

mod common;

use common::*;
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const EVENTS: [&str; 5] = [
    "SessionStart",
    "PreToolUse",
    "Stop",
    "SubagentStop",
    "SessionEnd",
];

/// Settings of the kind people have: their own order, indentation, hooks and a key.
const THEIRS: &str = r#"{
    "model": "opus",
    "env": { "SOME_TOKEN": "very-secret-value" },
    "hooks": {
        "Stop": [
            { "hooks": [{ "type": "command", "command": "say done" }] }
        ],
        "Notification": []
    },
    "allow": ["b", "a"]
}
"#;

fn claude_dir(sb: &Sandbox) -> PathBuf {
    let dir = sb.root.join("home/.claude");
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn settings(sb: &Sandbox, text: &str) -> PathBuf {
    let file = claude_dir(sb).join("settings.json");
    write(&file, text);
    file
}

fn json(file: &Path) -> Value {
    serde_json::from_str(&read(file)).unwrap()
}

/// The command wt-guard put in for an event.
fn command(settings: &Value, event: &str) -> String {
    settings["hooks"][event]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|group| group["hooks"][0]["command"].as_str())
        .find(|c| c.contains("hook claude"))
        .unwrap_or_else(|| panic!("{event} does not call wt-guard: {settings:#}"))
        .to_string()
}

fn mode(file: &Path) -> u32 {
    fs::metadata(file).unwrap().permissions().mode() & 0o777
}

#[test]
fn the_hooks_are_added_and_every_other_byte_stays() {
    let sb = Sandbox::new();
    let file = settings(&sb, THEIRS);
    chmod(&file, 0o640);
    let out = sb.wtg_ok(&sb.root, &["init", "--yes"]);
    assert!(out.contains("added 5 hook(s)"), "{out}");
    assert!(!out.contains("very-secret-value"), "{out}");

    let wtg = env!("CARGO_BIN_EXE_wt-guard");
    let background = format!(
        r#"{{ "hooks": [{{ "type": "command", "command": "{wtg} hook claude", "async": true }}] }}"#
    );
    let waits = |matcher: &str| {
        format!(
            r#"{{ {matcher}"hooks": [{{ "type": "command", "command": "{wtg} hook claude", "timeout": 15 }}] }}"#
        )
    };
    let bash = waits(r#""matcher": "Bash", "#);
    let end = waits("");
    let expected = THEIRS
        .replace(
            r#""command": "say done" }] }"#,
            &format!("\"command\": \"say done\" }}] }},\n            {background}"),
        )
        .replace(
            "\"Notification\": []",
            &format!(
                "\"Notification\": [],\n        \"SessionStart\": [{background}],\n        \"PreToolUse\": [{bash}],\n        \"SubagentStop\": [{background}],\n        \"SessionEnd\": [{end}]"
            ),
        );
    assert_eq!(read(&file), expected);
    assert_eq!(mode(&file), 0o640);

    // The old file is beside it, no easier to read than it was.
    let names = names(&claude_dir(&sb));
    assert_eq!(names.len(), 2, "{names:?}");
    let backup = claude_dir(&sb).join(names.iter().find(|n| *n != "settings.json").unwrap());
    assert_eq!(read(&backup), THEIRS);
    assert_eq!(mode(&backup), 0o640);
    assert!(out.contains(backup.to_str().unwrap()), "{out}");

    // A second time there is nothing to do, not even a backup.
    let again = sb.wtg_ok(&sb.root, &["init", "--yes"]);
    assert!(again.contains("already set up"), "{again}");
    assert_eq!(read(&file), expected);
    assert_eq!(common::names(&claude_dir(&sb)).len(), 2);
}

/// The settings people are told to paste and the ones `init` writes must not drift apart.
#[test]
fn it_writes_what_the_readme_and_the_docs_page_say() {
    let sb = Sandbox::new();
    claude_dir(&sb);
    sb.wtg_ok(&sb.root, &["init", "--yes"]);
    let file = sb.root.join("home/.claude/settings.json");
    assert_eq!(mode(&file), 0o600);
    let wtg = env!("CARGO_BIN_EXE_wt-guard");
    let ours: Value = serde_json::from_str(&read(&file).replace(wtg, "wt-guard")).unwrap();

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let between = |text: String, from: &str, to: &str| {
        let start = text.find(from).unwrap() + from.len();
        let len = text[start..].find(to).unwrap();
        text[start..start + len].to_string()
    };
    let readme = between(read(root.join("README.md")), "```json\n", "```");
    let page = read(root.join("docs/site/index.html"));
    let at = page.find("\"SessionStart\"").unwrap();
    let page = between(
        page[page[..at].rfind("<pre").unwrap()..].to_string(),
        ">",
        "</pre>",
    );
    for (name, text) in [("README", readme), ("docs page", page)] {
        let told: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(told, ours, "{name}");
    }
}

#[test]
fn nothing_is_written_without_a_yes() {
    let sb = Sandbox::new();
    let file = settings(&sb, THEIRS);
    let out = sb.wtg_ok(&sb.root, &["init", "--dry-run"]);
    for event in EVENTS {
        assert!(out.contains(&format!("\"{event}\": [{{")), "{out}");
    }
    assert!(out.contains("nothing was changed"));
    assert!(!out.contains("very-secret-value") && !out.contains("say done"));
    // `--dry-run` wins over `--yes`.
    sb.wtg_ok(&sb.root, &["init", "--yes", "--dry-run"]);
    // From a script there is nobody to say yes, whatever is on standard input.
    let mut piped = sb
        .wtg_cmd(&sb.root)
        .arg("init")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = piped.stdin.take().unwrap().write_all(b"y\n");
    let piped = piped.wait_with_output().unwrap();
    assert!(!piped.status.success());
    assert!(String::from_utf8_lossy(&piped.stderr).contains("--yes"));
    assert!(!sb.wtg(&sb.root, &["init", "--yse"]).ok);

    assert_eq!(read(&file), THEIRS);
    assert_eq!(names(&claude_dir(&sb)), ["settings.json"]);
}

/// Runs `init` in a terminal, which `script` provides, and types `answer`.
fn answered(sb: &Sandbox, answer: &str) -> String {
    let wtg = env!("CARGO_BIN_EXE_wt-guard");
    let mut cmd = Command::new("script");
    if cfg!(target_os = "macos") {
        cmd.args(["-q", "/dev/null", wtg, "init"]);
    } else {
        cmd.args(["-qec", &format!("{wtg} init"), "/dev/null"]);
    }
    let mut child = cmd
        .current_dir(&sb.root)
        .env("HOME", sb.root.join("home"))
        .env_remove("CLAUDE_CONFIG_DIR")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(answer.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    drop(stdin);
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn in_a_terminal_it_asks_and_takes_no_for_an_answer() {
    let sb = Sandbox::new();
    let file = settings(&sb, THEIRS);
    for no in ["n\n", "\n"] {
        let out = answered(&sb, no);
        assert!(out.contains("Add 5 hook(s)? [y/N]"), "{out}");
        assert!(out.contains("nothing was changed"), "{out}");
        assert_eq!(read(&file), THEIRS);
    }
    let out = answered(&sb, "y\n");
    assert!(out.contains("added 5 hook(s)"), "{out}");
    command(&json(&file), "Stop");
}

#[test]
fn hooks_that_are_already_there_are_kept_and_not_doubled() {
    let sb = Sandbox::new();
    // Set up by hand for one event, in another way than `init` would.
    let file = settings(
        &sb,
        r#"{"hooks":{"PreToolUse":[{"matcher":"Bash|Write","hooks":[{"type":"command","command":"/old/wt-guard hook claude"}]}]}}"#,
    );
    let out = sb.wtg_ok(&sb.root, &["init", "--yes"]);
    assert!(out.contains("left as it is: PreToolUse"), "{out}");
    assert!(out.contains("added 4 hook(s)"), "{out}");
    let now = json(&file);
    assert_eq!(now["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
    assert_eq!(command(&now, "PreToolUse"), "/old/wt-guard hook claude");
    for event in EVENTS {
        command(&now, event);
    }
}

#[test]
fn a_file_it_does_not_understand_is_left_alone() {
    let sb = Sandbox::new();
    for (text, why) in [
        ("{ \"model\": \"opus\", }", "not valid JSON"),
        ("{ // a comment\n}", "not valid JSON"),
        ("[]", "the top level"),
        ("{ \"hooks\": [] }", "\"hooks\""),
        ("{ \"hooks\": { \"Stop\": {} } }", "\"Stop\""),
        ("{ \"hooks\": null }", "\"hooks\""),
    ] {
        let file = settings(&sb, text);
        let run = sb.wtg(&sb.root, &["init", "--yes"]);
        assert!(!run.ok, "{text}");
        assert!(run.stderr.contains(why), "{text}: {}", run.stderr);
        assert_eq!(read(&file), text);
        assert_eq!(names(&claude_dir(&sb)), ["settings.json"], "{text}");
    }
    fs::write(claude_dir(&sb).join("settings.json"), b"{\"a\": \"\xff\"}").unwrap();
    assert!(!sb.wtg(&sb.root, &["init", "--yes"]).ok);
}

#[test]
fn an_empty_or_missing_file_becomes_one_with_the_hooks() {
    let sb = Sandbox::new();
    let run = sb.wtg(&sb.root, &["init", "--yes"]);
    assert!(!run.ok, "Claude Code has never run here");
    assert!(run.stderr.contains("start Claude Code once"));
    assert!(!sb.root.join("home/.claude").exists());

    for text in ["", "\n", "{}"] {
        let file = settings(&sb, text);
        sb.wtg_ok(&sb.root, &["init", "--yes"]);
        assert_eq!(json(&file)["hooks"].as_object().unwrap().len(), 5);
    }
}

#[test]
fn a_symlink_to_a_dotfiles_directory_stays_a_symlink() {
    let sb = Sandbox::new();
    let link = claude_dir(&sb).join("settings.json");
    let real = sb.root.join("dotfiles/claude.json");
    symlink(&real, &link).unwrap();
    let run = sb.wtg(&sb.root, &["init", "--yes"]);
    assert!(!run.ok && run.stderr.contains("does not exist"));

    write(&real, THEIRS);
    sb.wtg_ok(&sb.root, &["init", "--yes"]);
    assert_eq!(fs::read_link(&link).unwrap(), real);
    command(&json(&real), "SessionEnd");
    assert_eq!(names(&claude_dir(&sb)), ["settings.json"]);
}

#[test]
fn another_configuration_directory_is_respected() {
    let sb = Sandbox::new();
    let usual = settings(&sb, THEIRS);
    let other = sb.root.join("work-account");
    fs::create_dir(&other).unwrap();
    let out = run(sb
        .wtg_cmd(&sb.root)
        .args(["init", "--yes"])
        .env("CLAUDE_CONFIG_DIR", &other));
    assert!(out.ok, "{}", out.stderr);
    command(&json(&other.join("settings.json")), "Stop");
    assert_eq!(read(&usual), THEIRS);
}

#[test]
fn it_says_when_hooks_are_switched_off() {
    let sb = Sandbox::new();
    settings(&sb, "{ \"disableAllHooks\": true }");
    for _ in 0..2 {
        let out = sb.wtg_ok(&sb.root, &["init", "--yes"]);
        assert!(out.contains("\"disableAllHooks\" is true"), "{out}");
    }
}

/// Claude Code may write the file while someone is reading the question.
#[test]
fn a_change_made_meanwhile_is_not_overwritten() {
    let sb = Sandbox::new();
    let file = settings(&sb, THEIRS);
    let plan = wt_guard::init::plan(&file, "wt-guard hook claude").unwrap();
    write(&file, "{ \"model\": \"changed\" }");
    let err = wt_guard::init::apply(&plan).unwrap_err().to_string();
    assert!(err.contains("changed by something else"), "{err}");
    assert_eq!(read(&file), "{ \"model\": \"changed\" }");
    assert_eq!(names(&claude_dir(&sb)), ["settings.json"]);
}

/// What counts in the end: Claude Code hands the command to `sh -c`, from an app that does not
/// have the terminal's `PATH`, and a snapshot is taken.
#[test]
fn the_command_it_writes_takes_a_snapshot() {
    let sb = Sandbox::new();
    let file = settings(&sb, "{}");
    let program = sb.root.join("it's my tools/wt-guard");
    fs::create_dir(program.parent().unwrap()).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_wt-guard"), &program).unwrap();
    let home = sb.root.join("home");
    let ok = Command::new(&program)
        .args(["init", "--yes"])
        .env_clear()
        .env("HOME", &home)
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(ok.success());

    let r = sb.repo("r");
    write(r.join("a.txt"), "one\n");
    sb.commit_all(&r, "base");
    for (n, event) in EVENTS.iter().enumerate() {
        write(r.join("a.txt"), &format!("{event}\n"));
        let mut hook = Command::new("sh")
            .args(["-c", &command(&json(&file), event)])
            .current_dir(&r)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("XDG_STATE_HOME", sb.root.join("state"))
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let input = serde_json::json!({
            "hook_event_name": event, "session_id": "s", "cwd": r,
            "tool_name": "Bash", "tool_input": { "command": "rm -rf ." },
        });
        let mut stdin = hook.stdin.take().unwrap();
        stdin.write_all(input.to_string().as_bytes()).unwrap();
        drop(stdin);
        assert!(hook.wait().unwrap().success());
        assert_eq!(sb.snapshot_count(&r), n + 1, "{event}");
    }
}

#[test]
fn a_link_on_the_path_is_preferred_to_what_it_points_at() {
    let sb = Sandbox::new();
    let file = settings(&sb, "{}");
    let bin = sb.root.join("bin");
    fs::create_dir(&bin).unwrap();
    symlink(env!("CARGO_BIN_EXE_wt-guard"), bin.join("wt-guard")).unwrap();
    let mut cmd = sb.wtg_cmd(&sb.root);
    cmd.args(["init", "--yes"]).env("PATH", &bin);
    assert!(run(&mut cmd).ok);
    let expected = format!("{} hook claude", bin.join("wt-guard").display());
    assert_eq!(command(&json(&file), "Stop"), expected);
}
