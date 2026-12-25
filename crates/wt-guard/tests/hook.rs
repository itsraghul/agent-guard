//! `wt-guard hook claude`: what Claude Code's hooks call.

mod common;

use common::*;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

/// Runs the hook the way Claude Code does: the event as JSON on standard input. The process
/// starts outside every repository, so only the `cwd` in the event can tell it where to look.
fn hook_with(sb: &Sandbox, input: &str, env: &[(&str, &str)]) -> Run {
    let mut cmd = sb.wtg_cmd(&sb.root);
    cmd.args(["hook", "claude"])
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// Runs the hook and holds it to its contract: exit 0, nothing printed.
fn hook(sb: &Sandbox, input: &str) {
    let r = hook_with(sb, input, &[]);
    assert!(r.ok, "the hook failed on {input}");
    assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("", ""), "{input}");
}

fn event(name: &str, cwd: &Path) -> String {
    format!(
        r#"{{"session_id":"sess-42","transcript_path":"/t.jsonl","cwd":"{}","permission_mode":"default","hook_event_name":"{name}"}}"#,
        cwd.display()
    )
}

fn bash(cwd: &Path, command: &str) -> String {
    let command = command
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!(
        r#"{{"session_id":"sess-42","cwd":"{}","hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{{"command":"{command}","description":"d"}},"tool_use_id":"toolu_1"}}"#,
        cwd.display()
    )
}

fn log(sb: &Sandbox) -> String {
    std::fs::read_to_string(sb.root.join("state/wt-guard/hook.log")).unwrap_or_default()
}

/// The newest snapshot ref of the worktree whose directory is called `name`.
fn newest_ref(sb: &Sandbox, repo: &Path, name: &str) -> Option<String> {
    let refs = sb.git(
        repo,
        &[
            "for-each-ref",
            "--sort=-refname",
            "--format=%(refname)",
            "refs/agent-backup",
        ],
    );
    refs.lines()
        .find(|r| r.starts_with(&format!("refs/agent-backup/{name}-")))
        .map(str::to_string)
}

fn latest(sb: &Sandbox, repo: &Path, name: &str) -> Option<String> {
    Some(sb.message(repo, &newest_ref(sb, repo, name)?))
}

fn dirty_repo(sb: &Sandbox) -> PathBuf {
    let r = sb.repo("main");
    write(r.join("f.txt"), "one\n");
    write(r.join(".gitignore"), ".env\n");
    sb.commit_all(&r, "base");
    write(r.join("f.txt"), "edited\n");
    write(r.join(".env"), "KEY=1\n");
    r
}

/// Adds a worktree with an uncommitted edit and an untracked file in it.
fn add_worktree(sb: &Sandbox, main: &Path, dir: &Path, branch: &str) {
    sb.git(
        main,
        &["worktree", "add", "-q", "-b", branch, dir.to_str().unwrap()],
    );
    write(dir.join("f.txt"), &format!("work in {branch}\n"));
    write(dir.join("notes.txt"), &format!("notes of {branch}\n"));
}

#[test]
fn each_session_event_snapshots_the_worktree_and_prints_nothing() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    for (n, (name, trigger)) in [
        ("SessionStart", "claude:session-start"),
        ("Stop", "claude:stop"),
        ("SubagentStop", "claude:subagent-stop"),
        ("SessionEnd", "claude:session-end"),
    ]
    .into_iter()
    .enumerate()
    {
        write(r.join("f.txt"), &format!("edit {n}\n"));
        hook(&sb, &event(name, &r));
        assert_eq!(sb.snapshot_count(&r), n + 1, "{name}");
        let message = latest(&sb, &r, "main").unwrap();
        assert!(
            message.contains(&format!("Trigger: {trigger}\n")),
            "{message}"
        );
        assert!(message.contains("Session: sess-42\n"), "{message}");
        assert!(
            message.contains("Vault-Files: 1\n"),
            "ignored files are saved too: {message}"
        );
    }
    // Nothing changed since the last one: no new snapshot, and still no complaint.
    hook(&sb, &event("Stop", &r));
    assert_eq!(sb.snapshot_count(&r), 4);

    let log = log(&sb);
    assert_eq!(log.lines().count(), 5, "{log}");
    assert!(log.contains("SessionEnd session=sess-42"), "{log}");
    assert!(
        log.lines().last().unwrap().contains("unchanged since s_"),
        "{log}"
    );
}

#[test]
fn a_harmless_command_starts_no_work() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    for command in [
        "cargo test",
        "ls -la && git status",
        "rm notes.txt",
        "git checkout main",
    ] {
        hook(&sb, &bash(&r, command));
    }
    // An edit by another tool is not a shell command, whatever its input looks like.
    hook(
        &sb,
        &bash(&r, "rm -rf build").replace("\"tool_name\":\"Bash\"", "\"tool_name\":\"Write\""),
    );
    assert_eq!(sb.snapshot_count(&r), 0);
    assert!(
        files_under(&sb.root.join("state")).is_empty(),
        "no log, no lock, no git: the hook decided from the text alone"
    );
}

#[test]
fn a_destructive_command_is_preceded_by_a_snapshot() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    write(r.join("build/out.txt"), "generated, untracked\n");

    hook(&sb, &bash(&r, "API_TOKEN=hunter2 rm -rf build \"$HOME/x\""));

    let message = latest(&sb, &r, "main").expect("a snapshot before the command");
    assert!(message.contains("Trigger: claude:pre-bash\n"), "{message}");
    assert!(
        message.contains("taken before a command matching: rm -r\n"),
        "{message}"
    );
    // The command itself is not kept: it can hold secrets, and refs can be pushed.
    assert!(!message.contains("hunter2") && !log(&sb).contains("hunter2"));
    assert!(
        log(&sb).contains("PreToolUse before `rm -r` session=sess-42"),
        "{}",
        log(&sb)
    );

    // What the command then destroys is in the snapshot.
    std::fs::remove_dir_all(r.join("build")).unwrap();
    let commit = sb.git(
        &r,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/agent-backup",
        ],
    );
    assert_eq!(
        sb.blob(&r, commit.trim(), "build/out.txt"),
        "generated, untracked"
    );
}

#[test]
fn a_worktree_named_by_the_command_is_snapshotted_and_can_be_restored() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    let (one, two) = (sb.root.join("one"), sb.root.join("two"));
    add_worktree(&sb, &main, &one, "one");
    add_worktree(&sb, &main, &two, "two");
    write(one.join(".env"), "KEY=one\n");
    let before = tree(&one);

    // The agent sits in the main checkout and removes a sibling worktree.
    let command = "git worktree remove --force ../one && git branch -D one";
    hook(&sb, &bash(&main, command));

    assert!(
        latest(&sb, &main, "main").is_some(),
        "where the command runs"
    );
    assert!(
        latest(&sb, &main, "one").is_some(),
        "what the command names"
    );
    assert!(
        latest(&sb, &main, "two").is_none(),
        "a worktree it does not touch"
    );

    sb.git(
        &main,
        &["worktree", "remove", "--force", one.to_str().unwrap()],
    );
    sb.git(&main, &["branch", "-q", "-D", "one"]);
    let listing = sb.wtg_ok(&main, &["ls"]);
    let id = listing
        .lines()
        .find(|l| l.contains("worktree MISSING"))
        .and_then(|l| l.split_whitespace().next())
        .unwrap_or_else(|| panic!("{listing}"));
    let back = sb.root.join("back");
    sb.wtg_ok(&main, &["restore", id, "--to", back.to_str().unwrap()]);
    assert_eq!(tree(&back), before, "the .env included");
}

#[test]
fn removing_a_directory_snapshots_every_worktree_under_it() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    write(main.join(".git/info/exclude"), ".claude/\n");
    let inside = main.join(".claude/worktrees");
    add_worktree(&sb, &main, &inside.join("fox"), "fox");
    add_worktree(&sb, &main, &inside.join("owl"), "owl");
    let elsewhere = sb.root.join("elsewhere");
    add_worktree(&sb, &main, &elsewhere, "elsewhere");

    let commands = [
        ("rm -rf .claude/worktrees", &main),
        ("rm -rf .claude/worktrees/*", &main),
        ("cd .claude && rm -rf worktrees", &main),
        ("rm -rf main/.claude/worktrees", &sb.root),
        ("bash -c \"rm -rf '.claude/worktrees'\"", &main),
        ("find .claude -delete", &main),
        ("git clean -ffdx", &main),
    ];
    for (n, (command, cwd)) in commands.into_iter().enumerate() {
        // Each worktree has new work, so a snapshot of it cannot be skipped as unchanged.
        for name in ["fox", "owl"] {
            write(
                inside.join(name).join("notes.txt"),
                &format!("{name} {n}\n"),
            );
        }
        let before = sb.snapshot_count(&main);
        hook(&sb, &bash(cwd, command));
        for name in ["fox", "owl"] {
            let newest =
                newest_ref(&sb, &main, name).unwrap_or_else(|| panic!("{command}: {name}"));
            assert_eq!(
                sb.blob(&main, &newest, "notes.txt"),
                format!("{name} {n}"),
                "{command}"
            );
        }
        assert!(sb.snapshot_count(&main) >= before + 2, "{command}");
        assert!(latest(&sb, &main, "elsewhere").is_none(), "{command}");
    }
}

// `rm -rf build` cannot reach a nested worktree, and neither can `git checkout -- .`.
#[test]
fn nested_worktrees_a_command_cannot_reach_are_left_out() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    write(main.join(".git/info/exclude"), ".claude/\n");
    add_worktree(&sb, &main, &main.join(".claude/worktrees/fox"), "fox");
    write(main.join("build/x"), "x\n");
    for command in ["rm -rf build", "git checkout -- .", "git reset --hard"] {
        hook(&sb, &bash(&main, command));
    }
    assert!(latest(&sb, &main, "main").is_some());
    assert!(latest(&sb, &main, "fox").is_none());
}

#[test]
fn a_worktree_is_found_however_the_command_refers_to_it() {
    for (command, from) in [
        ("git worktree remove -f fox", "main"),
        ("git worktree remove -f trees/fox/", "main"),
        ("cd ../other && rm -rf ../trees/fox", "main"),
        // The `cd` fails, and the shell stays where it was.
        ("cd /no/such/dir ; rm -rf ../trees", "main"),
        ("rm -rf trees", "."),
        ("git -C main worktree remove --force ../trees/fox", "."),
    ] {
        let sb = Sandbox::new();
        let main = dirty_repo(&sb);
        std::fs::create_dir_all(sb.root.join("other")).unwrap();
        add_worktree(&sb, &main, &sb.root.join("trees/fox"), "fox");
        hook(&sb, &bash(&sb.root.join(from), command));
        assert!(
            latest(&sb, &main, "fox").is_some(),
            "{command}\n{}",
            log(&sb)
        );
    }
}

// This happened: a command that removed one small directory and had a `cd ..` in it made the
// hook snapshot every repository in the parent directory, 19 worktrees and 150 MB.
#[test]
fn a_directory_the_command_only_passes_through_is_not_a_target() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    let neighbour = sb.repo("neighbour");
    write(neighbour.join("new.txt"), "x\n");
    add_worktree(&sb, &main, &sb.root.join("fox"), "fox");
    std::fs::create_dir_all(sb.root.join("state-of-test/one")).unwrap();
    for command in [
        "cd ../state-of-test/one && ls && cd .. && rm -rf one; ls ..",
        "cd ../state-of-test/one && [ \"$(cat x)\" = \"K=1\" ] && cd .. && rm -rf one",
        "ls .. && rm -rf build",
        "cp -r ../neighbour/src ../copy; rm -rf build",
        "D=$(mktemp -d); ls ..; rm -rf \"$D\"",
        "cd .. && git -C main clean -fd",
        "cd .. && rm -rf \"$SOMEWHERE\"",
    ] {
        hook(&sb, &bash(&main, command));
        assert!(latest(&sb, &main, "main").is_some(), "{command}");
        assert_eq!(sb.snapshot_count(&neighbour), 0, "{command}\n{}", log(&sb));
        assert!(latest(&sb, &main, "fox").is_none(), "{command}");
    }
    // Aimed at the parent directory itself, the same hook covers all of it.
    hook(&sb, &bash(&main, "cd .. && rm -rf ./*"));
    assert_eq!(sb.snapshot_count(&neighbour), 1, "{}", log(&sb));
    assert!(latest(&sb, &main, "fox").is_some());
}

#[test]
fn a_target_the_command_works_out_is_followed() {
    for command in [
        "T=../trees; rm -rf \"$T/fox\"",
        "for t in fox owl; do rm -rf \"../trees/$t\"; done",
        "rm -rf ../trees/{fox,owl}",
        "rm -rf ../trees/f*",
        "rm -rf ../tr*/fox",
        "ls -d ../trees/* | xargs rm -rf",
        "find ../trees -maxdepth 1 -name fox -exec rm -rf {} +",
        "rm -rf $(ls -d ../trees/fox)",
        "ls ../trees | while read t; do rm -rf \"../trees/$t\"; done",
        "git worktree list | grep fox | cut -d' ' -f1 | xargs git worktree remove --force",
        "cat > n.txt <<EOF\nit's a note\nEOF\nrm -rf ../trees/fox",
    ] {
        let sb = Sandbox::new();
        let main = dirty_repo(&sb);
        add_worktree(&sb, &main, &sb.root.join("trees/fox"), "fox");
        hook(&sb, &bash(&main, command));
        assert!(
            latest(&sb, &main, "fox").is_some(),
            "{command}\n{}",
            log(&sb)
        );
    }
}

#[test]
fn a_wildcard_reaches_only_what_it_matches() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    for name in ["fox-1", "fox-2", "owl"] {
        add_worktree(&sb, &main, &sb.root.join("trees").join(name), name);
    }
    hook(&sb, &bash(&main, "rm -rf ../trees/fox-*"));
    assert!(latest(&sb, &main, "fox-1").is_some() && latest(&sb, &main, "fox-2").is_some());
    assert!(latest(&sb, &main, "owl").is_none(), "{}", log(&sb));
}

// The worktrees of one repository share a vault. Snapshotting them side by side must not mix
// up their files.
#[test]
fn worktrees_snapshotted_together_keep_their_own_ignored_files() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    let trees = sb.root.join("trees");
    let all: Vec<String> = (0..8).map(|n| format!("wt{n}")).collect();
    for name in &all {
        add_worktree(&sb, &main, &trees.join(name), name);
        write(trees.join(name).join(".env"), &format!("KEY={name}\n"));
    }
    hook(&sb, &bash(&main, "rm -rf ../trees"));
    for name in &all {
        let message = latest(&sb, &main, name).unwrap();
        assert!(!message.contains("were not saved"), "{message}");
        let commit = sb.git(
            &main,
            &["rev-parse", &newest_ref(&sb, &main, name).unwrap()],
        );
        let back = sb.root.join(format!("back-{name}"));
        let id = format!("s_{}", &commit[..7]);
        sb.wtg_ok(&main, &["restore", &id, "--to", back.to_str().unwrap()]);
        assert_eq!(read(back.join(".env")), format!("KEY={name}\n"));
    }
}

#[test]
fn a_command_run_outside_any_repository_still_covers_the_worktree_it_names() {
    let sb = Sandbox::new();
    let main = dirty_repo(&sb);
    let one = sb.root.join("one");
    add_worktree(&sb, &main, &one, "one");

    hook(&sb, &bash(&sb.root, &format!("rm -rf {}", one.display())));

    assert!(latest(&sb, &main, "one").is_some());
    assert!(latest(&sb, &main, "main").is_none());
}

// The timer can be in the middle of a worktree when a command is about to delete it, and may
// have read a file before its last change.
#[test]
fn the_hook_waits_for_a_snapshot_that_is_being_taken() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    hook(&sb, &event("Stop", &r));
    let state = sb.root.join("state");
    let lock = files_under(&state)
        .into_iter()
        .find(|f| f.contains("lock/main-"))
        .unwrap();
    let held = std::fs::OpenOptions::new()
        .write(true)
        .open(state.join(lock))
        .unwrap();
    held.lock().unwrap();
    write(r.join("late.txt"), "written meanwhile\n");

    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(700));
            held.unlock().unwrap();
        });
        hook(&sb, &bash(&r, "git clean -fd"));
    });

    let newest = newest_ref(&sb, &r, "main").unwrap();
    assert!(sb.has(&r, &newest, "late.txt"), "{}", log(&sb));
}

#[test]
fn nothing_it_is_given_makes_the_hook_fail() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let no_repo = sb.root.join("plain");
    std::fs::create_dir_all(&no_repo).unwrap();
    for input in [
        String::new(),
        "not json at all".to_string(),
        "{}".to_string(),
        "[1, 2, 3]".to_string(),
        r#"{"hook_event_name": 7}"#.to_string(),
        r#"{"hook_event_name":"Stop"}"#.to_string(),
        r#"{"hook_event_name":"Stop","cwd":"/nonexistent/dir/anywhere"}"#.to_string(),
        event("Stop", &no_repo),
        bash(&no_repo, "rm -rf ."),
        bash(Path::new("/nonexistent/dir"), "git clean -fdx"),
        r#"{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":null}"#.to_string(),
        event("SomeEventFromTheFuture", &r),
        "\u{0}\u{1}\u{2}".to_string(),
    ] {
        hook(&sb, &input);
    }
    let log = log(&sb);
    assert!(log.contains("error: the hook input is not JSON"), "{log}");
    assert!(log.contains("is not in a git worktree"), "{log}");
    // An event this version does not know is treated like the others: one snapshot.
    assert!(
        latest(&sb, &r, "main")
            .unwrap()
            .contains("Trigger: claude:some-event-from-the-future")
    );

    // A typo in the settings file must not block the agent either: exit 2 would.
    for args in [
        &["hook"][..],
        &["hook", "cluade"],
        &["hook", "claude", "--async", "extra"],
    ] {
        let run = sb.wtg(&sb.root, args);
        assert!(run.ok, "{args:?}: {}", run.stderr);
        assert_eq!(run.stdout, "", "{args:?}");
    }
}

#[test]
fn the_hook_gives_up_when_its_time_runs_out() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let run = hook_with(
        &sb,
        &event("SessionEnd", &r),
        &[("WT_GUARD_HOOK_BUDGET_MS", "0")],
    );
    assert!(run.ok);
    assert_eq!((run.stdout.as_str(), run.stderr.as_str()), ("", ""));
    assert!(log(&sb).contains("gave up after 0 ms"), "{}", log(&sb));
    // Cut short, it leaves nothing half-made: no ref, and the next run works.
    assert_eq!(sb.snapshot_count(&r), 0);
    hook(&sb, &event("SessionEnd", &r));
    assert_eq!(sb.snapshot_count(&r), 1);
}

#[test]
fn the_hook_leaves_the_worktree_and_index_alone() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    sb.git(&r, &["add", "f.txt"]);
    write(r.join("f.txt"), "edited again\n");
    let index = std::fs::read(r.join(".git/index")).unwrap();
    let (status, files) = (sb.status(&r), tree(&r));

    hook(&sb, &event("Stop", &r));
    hook(&sb, &bash(&r, "git reset --hard"));

    assert_eq!(std::fs::read(r.join(".git/index")).unwrap(), index);
    assert_eq!((sb.status(&r), tree(&r)), (status, files));
}

// Input recorded from Claude Code 2.1.334 on 2026-12-24, with ids and paths replaced.
#[test]
fn recorded_claude_code_input_is_understood() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    for (recorded, trigger) in [
        (
            include_str!("fixtures/claude/PreToolUse-harmless.json"),
            None,
        ),
        (
            include_str!("fixtures/claude/SessionStart.json"),
            Some("claude:session-start"),
        ),
        (
            include_str!("fixtures/claude/PreToolUse-destructive.json"),
            Some("claude:pre-bash"),
        ),
        (
            include_str!("fixtures/claude/Stop.json"),
            Some("claude:stop"),
        ),
        (
            include_str!("fixtures/claude/SessionEnd.json"),
            Some("claude:session-end"),
        ),
    ] {
        let before = sb.snapshot_count(&r);
        write(r.join("f.txt"), &format!("before {trigger:?}\n"));
        hook(&sb, &recorded.replace("/work/shop", r.to_str().unwrap()));
        match trigger {
            None => assert_eq!(sb.snapshot_count(&r), before),
            Some(trigger) => {
                assert_eq!(sb.snapshot_count(&r), before + 1, "{trigger}");
                let message = latest(&sb, &r, "main").unwrap();
                assert!(
                    message.contains(&format!("Trigger: {trigger}\n")),
                    "{message}"
                );
                assert!(message.contains("Session: 00000000-0000-4000-8000-000000000001\n"));
            }
        }
    }
}
