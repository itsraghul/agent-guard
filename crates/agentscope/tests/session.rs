//! Real sessions: an agent that leaves processes behind in every way we know, and what is still
//! running afterwards. The tests signal only what they started.
#![cfg(target_os = "macos")]

use agentscope::platform::{self, Pid};
use serde_json::Value;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

static NEXT: AtomicU32 = AtomicU32::new(0);

/// A directory for one test, with the tool's state in it. What is still running at the end is
/// killed, so that a failing test leaves nothing behind either.
struct Bench {
    dir: PathBuf,
}

impl Bench {
    fn new() -> Bench {
        let n = NEXT.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("as-test-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Bench {
            dir: dir.canonicalize().unwrap(),
        }
    }

    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().to_string()
    }

    fn tool(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_agentscope"));
        cmd.args(args)
            .current_dir(&self.dir)
            .env("XDG_STATE_HOME", self.dir.join("state"))
            .env_remove("AGENTSCOPE_SESSION");
        cmd
    }

    /// `run` with the leaker as the agent. A word that starts with `@` is a file in here.
    fn run(&self, options: &[&str], actions: &str) -> Command {
        let mut cmd = self.tool(&["run", "--grace", "200ms"]);
        cmd.args(options).arg("--").arg(leaker());
        cmd.args(self.actions(actions));
        cmd.stdin(Stdio::null());
        cmd
    }

    fn actions(&self, actions: &str) -> Vec<String> {
        actions
            .split_whitespace()
            .map(|word| match word.strip_prefix('@') {
                Some(name) => self.path(name),
                None => word.to_string(),
            })
            .collect()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.tool(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", err(&out));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Waits for the pid a helper writes, and checks that the helper is there.
    fn pid(&self, name: &str) -> Pid {
        let file = self.path(name);
        until(|| fs::exists(&file).unwrap(), &format!("{name} to start"));
        fs::read_to_string(file).unwrap().parse().unwrap()
    }

    fn ledger_file(&self) -> PathBuf {
        let dir = self.dir.join("state/agentscope/sessions");
        let mut files: Vec<PathBuf> = fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .collect();
        assert_eq!(files.len(), 1, "{files:?}");
        files.remove(0)
    }

    fn ledger(&self) -> Value {
        serde_json::from_slice(&fs::read(self.ledger_file()).unwrap()).unwrap()
    }

    /// What the environment of everything in the session has in it.
    fn mark(&self) -> String {
        let ledger = self.ledger();
        format!(
            "AGENTSCOPE_SESSION={}",
            ledger["session_id"].as_str().unwrap()
        )
    }

    fn ended(&self) -> Value {
        until(|| !self.ledger()["ended"].is_null(), "the session to end");
        self.ledger()["ended"].clone()
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        for entry in fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            // Pid files hold a number and nothing else.
            if let Ok(text) = fs::read_to_string(entry.path())
                && let Ok(pid) = text.parse::<Pid>()
                && platform::process(pid).is_some_and(|p| is_helper(&p.command))
            {
                unsafe { libc::kill(pid, libc::SIGKILL) };
            }
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn is_helper(name: &str) -> bool {
    ["leaker", "sleep", "wt-guard", "opened"].contains(&name) || name.starts_with("a-program-with")
}

fn leaker() -> &'static str {
    // Examples are built next to the tests: target/debug/examples.
    static PATH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PATH.get_or_init(|| {
        let deps = std::env::current_exe().unwrap();
        let target = Path::new(env!("CARGO_BIN_EXE_agentscope"))
            .parent()
            .unwrap();
        let path = target.join("examples/leaker");
        assert!(path.exists(), "{} ({})", path.display(), deps.display());
        path.to_str().unwrap().to_string()
    })
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn alive(pid: Pid) -> bool {
    platform::process(pid).is_some_and(|p| !p.exited)
}

fn until(mut condition: impl FnMut() -> bool, what: &str) {
    let started = Instant::now();
    while !condition() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "waited for {what}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn kill(pid: Pid) {
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
    // A signal is only a request. On a busy machine the process is there a moment longer, and a
    // sweep rightly leaves a session alone whose watcher is alive.
    until(|| !alive(pid), "the killed process to be gone");
}

fn number(v: &Value) -> Pid {
    v.as_i64().unwrap() as Pid
}

/// A helper that looks just like the others but was not started by the agent.
struct Decoy(Child);

impl Decoy {
    fn new() -> Decoy {
        Decoy(Command::new(leaker()).arg("linger").spawn().unwrap())
    }

    fn unharmed(mut self) {
        assert!(self.0.try_wait().unwrap().is_none(), "the decoy was hit");
        self.0.kill().unwrap();
        self.0.wait().unwrap();
    }
}

#[test]
fn the_agent_cannot_tell_the_difference() {
    let b = Bench::new();
    let child = b
        .run(&[], "describe exit 7")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    // The very process the shell started, in the same group and session, with no child of ours.
    let (group, session) = unsafe { (libc::getpgrp(), libc::getsid(0)) };
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        format!("pid={pid} group={group} session={session} children=none\n")
    );
    assert_eq!(out.status.code(), Some(7));

    let b = Bench::new();
    let mut echo = b
        .run(&[], "echo")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    std::io::Write::write_all(&mut echo.stdin.take().unwrap(), b"hello\n").unwrap();
    let out = echo.wait_with_output().unwrap();
    assert_eq!(
        (out.stdout.as_slice(), err(&out).as_str()),
        (&b"hello\n"[..], "")
    );

    // A signal that ends the agent is seen as such.
    let b = Bench::new();
    let mut child = b.run(&[], "pid @a linger").spawn().unwrap();
    b.pid("a");
    child.kill().unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn everything_the_agent_leaves_is_stopped_and_nothing_else() {
    let b = Bench::new();
    let decoy = Decoy::new();
    let out = b
        .run(
            &[],
            "detach @a detach-stubborn @b detach-sleep @c child @d detach-respawn @e @f \
             wait-for @a wait-for @b wait-for @c wait-for @d wait-for @e",
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", err(&out));

    let ended = b.ended();
    for name in ["a", "b", "c", "d", "e", "f"] {
        assert!(!alive(b.pid(name)), "{name} is still running: {ended:#}");
    }
    assert_eq!(ended["reason"], "the agent exited");
    let stopped = ended["stopped"].as_array().unwrap();
    // One more when the step in between of a detaching process was caught alive.
    assert!(stopped.len() >= 6, "{ended:#}");
    let signal = |name: &str| {
        let pid = b.pid(name);
        let hit = stopped.iter().find(|s| number(&s["pid"]) == pid).unwrap();
        hit["signal"].as_str().unwrap().to_string()
    };
    assert_eq!((signal("a"), signal("b")), ("TERM".into(), "KILL".into()));
    // Started while the others were being stopped, and asked just as politely.
    assert_eq!(signal("f"), "TERM");
    assert_eq!(ended["problems"].as_array().unwrap().len(), 0, "{ended:#}");
    assert!(b.ledger()["processes"].as_array().unwrap().is_empty());
    decoy.unharmed();
}

/// The other way round: who started it is long gone, and only its environment is left.
#[test]
fn a_sweep_finds_a_process_by_the_session_it_was_started_in() {
    for detach in ["detach", "detach-exec"] {
        let b = Bench::new();
        let actions = format!("{detach} @a pid @agent linger");
        let mut child = b.run(&[], &actions).spawn().unwrap();
        let (a, _) = (b.pid("a"), b.pid("agent"));
        kill(number(&b.ledger()["monitor"]["pid"]));
        child.kill().unwrap();
        child.wait().unwrap();
        let mut ledger = b.ledger();
        ledger["processes"] = Value::Array(Vec::new());
        fs::write(b.ledger_file(), ledger.to_string()).unwrap();

        let out = b.ok(&["sweep"]);
        assert!(!alive(a) && out.contains("stopped leaker"), "{out}");
    }
}

/// `open` hands its environment to the app, as when an agent opens the browser for a login. The
/// app belongs to the person, not to the session.
#[test]
fn an_app_the_agent_opened_is_left_alone() {
    let b = Bench::new();
    let contents = b.path("Opened.app/Contents");
    fs::create_dir_all(format!("{contents}/MacOS")).unwrap();
    let program = format!("{contents}/MacOS/opened");
    let copied = Command::new("cp").arg(leaker()).arg(program).status();
    assert!(copied.unwrap().success());
    let plist = r#"<?xml version="1.0" encoding="UTF-8"?><plist version="1.0"><dict>
        <key>CFBundleExecutable</key><string>opened</string>
        <key>CFBundleIdentifier</key><string>invalid.agentscope.opened</string>
        <key>CFBundlePackageType</key><string>APPL</string>
        <key>LSUIElement</key><true/></dict></plist>"#;
    fs::write(format!("{contents}/Info.plist"), plist).unwrap();
    let script = "/usr/bin/open -g -n Opened.app --args pid \"$PWD/app\" linger; exec sleep 50";
    let mut cmd = b.tool(&["run", "--grace", "0s", "--", "/bin/sh", "-c", script]);
    let mut agent = cmd.spawn().unwrap();
    let app = b.pid("app");
    assert_eq!(platform::process(app).unwrap().parent, 1);
    assert!(platform::has_variable(app, &b.mark()));

    agent.kill().unwrap();
    agent.wait().unwrap();

    let ended = b.ended();
    assert!(alive(app), "the app was closed: {ended:#}");
}

/// An editor that was already running can pass on the environment of the command that asked it
/// for a new window. That window is not the agent's.
#[test]
fn a_marked_process_of_a_running_program_is_left_alone() {
    let b = Bench::new();
    let mut agent = b.run(&[], "pid @agent linger").spawn().unwrap();
    b.pid("agent");
    let mark = b.mark();
    let (name, value) = mark.split_once('=').unwrap();
    let mut cmd = Command::new(leaker()); // we are the running program
    cmd.args(b.actions("pid @window linger")).env(name, value);
    let mut window = Decoy(cmd.spawn().unwrap());
    b.pid("window");

    agent.kill().unwrap();
    agent.wait().unwrap();

    let ended = b.ended();
    let left = window.0.try_wait().unwrap();
    assert!(left.is_none(), "the window was closed: {ended:#}");
    window.unharmed();
}

/// On a busy machine the watcher can be too late to see who started a process. Here it is
/// paused, so that it always is.
#[test]
fn a_process_whose_start_was_missed_during_the_stopping_is_found() {
    let b = Bench::new();
    fs::write(b.path("f.hold"), "").unwrap();
    let mut cmd = b.run(
        &[],
        "detach-stubborn @b detach-respawn @e @f wait-for @b wait-for @e",
    );
    assert!(cmd.status().unwrap().success());
    let e = b.pid("f.asked");
    let watcher = number(&b.ledger()["monitor"]["pid"]);
    assert_eq!(unsafe { libc::kill(watcher, libc::SIGSTOP) }, 0);
    fs::remove_file(b.path("f.hold")).unwrap();
    let f = b.pid("f");
    until(|| !alive(e), "the one that was asked to exit");
    assert_eq!(unsafe { libc::kill(watcher, libc::SIGCONT) }, 0);
    let ended = b.ended();
    assert!(!alive(f), "{ended:#}");
    // Found while another one was still refusing to stop, so there was time to ask it.
    let stopped = ended["stopped"].as_array().unwrap();
    let hit = stopped.iter().find(|s| number(&s["pid"]) == f).unwrap();
    assert_eq!(hit["signal"], "TERM", "{ended:#}");
}

#[test]
fn it_works_when_the_agent_is_killed() {
    let b = Bench::new();
    let mut child = b.run(&[], "detach @a pid @agent linger").spawn().unwrap();
    let (a, agent) = (b.pid("a"), b.pid("agent"));
    // Closing the terminal ends what is in its session, so the watcher must not be.
    let session = |pid| platform::process(pid).unwrap().session;
    let watcher = number(&b.ledger()["monitor"]["pid"]);
    assert_ne!(session(watcher), session(agent));
    child.kill().unwrap();
    child.wait().unwrap();
    b.ended();
    assert!(!alive(a));
}

/// The pid that `run` gave the watcher could belong to somebody else by the time it looks.
#[test]
fn the_watcher_does_not_follow_a_stranger() {
    let b = Bench::new();
    let decoy = Decoy::new();
    let pid = decoy.0.id().to_string();
    let order = ["__watch", "0", "as_X", &pid, "1", "0", "agent", "/"];
    let out = b.tool(&order).output().unwrap();
    let said = String::from_utf8(out.stdout).unwrap();
    assert_eq!(said, "the agent's process is gone\n");
    assert!(b.ok(&["ps", "--all"]).starts_with("no sessions"));
    decoy.unharmed();
}

/// Neither the ledger nor its environment gives this one away, only who started it.
#[test]
fn a_sweep_finds_what_an_agent_that_is_gone_had_started() {
    let b = Bench::new();
    let script = "sleep 50 & printf %s $! > s.new; mv s.new s; wait";
    let mut cmd = b.tool(&["run", "--", "/bin/bash", "-c", script]);
    let mut child = cmd.spawn().unwrap();
    let s = b.pid("s");
    until(|| platform::process(s).unwrap().command == "sleep", "sleep");
    kill(number(&b.ledger()["monitor"]["pid"]));
    child.kill().unwrap();
    child.wait().unwrap();
    let mut ledger = b.ledger();
    ledger["processes"] = Value::Array(Vec::new());
    fs::write(b.ledger_file(), ledger.to_string()).unwrap();

    let out = b.ok(&["sweep"]);
    assert!(!alive(s) && out.contains("stopped sleep"), "{out}");
}

#[test]
fn processes_get_time_to_exit_by_themselves() {
    let b = Bench::new();
    let mut cmd = b.tool(&["run", "--grace", "10s", "--", leaker()]);
    let started = Instant::now();
    cmd.args(b.actions("detach-brief @a wait-for @a"));
    assert!(cmd.status().unwrap().success());
    let ended = b.ended();
    assert_eq!(ended["stopped"].as_array().unwrap().len(), 0, "{ended:#}");
    // And it does not wait longer than there is something to wait for.
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// The watcher and the agent are both killed, so nobody is left to clean up until the next run.
#[test]
fn a_sweep_cleans_up_when_the_watcher_was_killed_too() {
    let b = Bench::new();
    let decoy = Decoy::new();
    let mut child = b
        .run(&[], "detach @a detach-later @b @go @late pid @agent linger")
        .spawn()
        .unwrap();
    let (a, first, agent) = (b.pid("a"), b.pid("b"), b.pid("agent"));
    until(
        || {
            let ledger = b.ledger();
            let known: Vec<Pid> = ledger["processes"]
                .as_array()
                .unwrap()
                .iter()
                .map(|p| number(&p["pid"]))
                .collect();
            [a, first, agent].iter().all(|p| known.contains(p))
        },
        "the ledger to have all three",
    );

    // While either of them lives, a sweep leaves the session alone.
    assert_eq!(b.ok(&["sweep"]), "nothing to clean up\n");
    kill(number(&b.ledger()["monitor"]["pid"]));
    until(
        || b.ok(&["ps"]).contains("NOT WATCHED"),
        "the watcher to be gone",
    );
    assert_eq!(b.ok(&["sweep"]), "nothing to clean up\n");
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(b.ok(&["ps"]).contains("AGENT GONE"));

    // Started when nobody was watching any more, so it is not in the ledger.
    fs::write(b.path("go"), "").unwrap();
    let late = b.pid("late");

    // A copy of the record is not a second session.
    let file = b.ledger_file();
    fs::copy(&file, file.with_file_name("copy.json")).unwrap();
    let dry = b.ok(&["sweep", "--dry-run"]);
    assert!(dry.contains("nothing was changed"), "{dry}");
    assert_eq!(dry.matches("AGENT GONE").count(), 1, "{dry}");
    assert!(alive(a) && alive(first) && alive(late));
    let out = b.ok(&["sweep"]);
    assert!(out.contains("agent and watcher were gone"), "{out}");
    assert!(!alive(a) && !alive(first) && !alive(late), "{out}");
    assert_eq!(b.ok(&["sweep"]), "nothing to clean up\n");
    decoy.unharmed();
}

#[test]
fn the_next_run_sweeps_by_itself() {
    let b = Bench::new();
    let mut child = b.run(&[], "detach @a pid @agent linger").spawn().unwrap();
    let (a, _) = (b.pid("a"), b.pid("agent"));
    let file = b.ledger_file();
    until(
        || {
            fs::read_to_string(&file)
                .unwrap()
                .contains(&format!("\"pid\": {a}"))
        },
        "the ledger",
    );
    kill(number(&b.ledger()["monitor"]["pid"]));
    child.kill().unwrap();
    child.wait().unwrap();

    assert!(b.run(&[], "exit 0").status().unwrap().success());
    until(|| !alive(a), "the sweep");
}

/// After a restart the pids in a ledger belong to other processes, even if everything else
/// about them seems right.
#[test]
fn a_ledger_from_before_a_restart_signals_nobody() {
    let b = Bench::new();
    let mut child = b.run(&[], "detach @a pid @agent linger").spawn().unwrap();
    let (a, _) = (b.pid("a"), b.pid("agent"));
    let file = b.ledger_file();
    until(
        || {
            fs::read_to_string(&file)
                .unwrap()
                .contains(&format!("\"pid\": {a}"))
        },
        "the ledger",
    );
    kill(number(&b.ledger()["monitor"]["pid"]));
    child.kill().unwrap();
    child.wait().unwrap();
    let mut ledger = b.ledger();
    ledger["boot_session"] = "another".into();
    fs::write(&file, ledger.to_string()).unwrap();

    assert!(b.ok(&["sweep"]).contains("the machine was restarted"));
    assert!(alive(a));
}

#[test]
fn stop_ends_the_agent_and_what_it_started() {
    for watched in [true, false] {
        let b = Bench::new();
        let mut child = b.run(&[], "detach @a pid @agent linger").spawn().unwrap();
        let (a, agent) = (b.pid("a"), b.pid("agent"));
        until(|| b.ok(&["ps"]).contains("  2  "), "ps to count both");
        let id = b.ledger()["session_id"].as_str().unwrap().to_string();
        if !watched {
            kill(number(&b.ledger()["monitor"]["pid"]));
        }
        let shown = b.ok(&["show", &id]);
        assert!(shown.contains(&a.to_string()), "{shown}");

        let out = b.ok(&["stop", &id[id.len() - 8..].to_lowercase()]);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGTERM));
        assert!(!alive(a) && !alive(agent), "{out}");
        assert!(out.contains("stopped leaker"), "{out}");
        assert!(b.ok(&["ps"]).starts_with("no sessions"));
        assert!(b.ok(&["ps", "--all"]).contains("ended"));
        assert!(!b.tool(&["stop", &id]).output().unwrap().status.success());
    }
}

#[test]
fn what_is_to_be_kept_is_kept_with_what_it_starts() {
    let b = Bench::new();
    // wt-guard may be saving the agent's last work.
    let program = b.path("bin-wt-guard/wt-guard");
    fs::create_dir(b.path("bin-wt-guard")).unwrap();
    let copied = Command::new("cp").arg(leaker()).arg(&program).status();
    assert!(copied.unwrap().success());
    let actions = "detach-sleep @s detach @a detach-program @bin-wt-guard/wt-guard @w \
                   wait-for @s wait-for @a wait-for @w";
    let mut cmd = b.run(&["--keep", "sleep"], actions);
    assert!(cmd.status().unwrap().success());
    let ended = b.ended();
    assert!(!alive(b.pid("a")), "{ended:#}");
    assert!(alive(b.pid("s")) && alive(b.pid("w")), "{ended:#}");
    assert_eq!(ended["stopped"].as_array().unwrap().len(), 1, "{ended:#}");
    let id = b.ledger()["session_id"].as_str().unwrap().to_string();
    assert_eq!(b.ok(&["show", &id]).matches("(kept)").count(), 2);

    // The system cuts names at 31 characters. The child has a name that is not on the list.
    let b = Bench::new();
    let long = "a-program-with-quite-a-long-name-indeed";
    let copied = Command::new("cp").arg(leaker()).arg(b.path(long)).status();
    assert!(copied.unwrap().success());
    let actions = format!("detach-parent @{long} @l @c wait-for @c detach @a wait-for @a");
    let mut cmd = b.run(&["--keep", long], &actions);
    assert!(cmd.status().unwrap().success());
    b.ended();
    assert!(alive(b.pid("l")) && alive(b.pid("c")) && !alive(b.pid("a")));
}

#[test]
fn the_agent_runs_even_when_it_cannot_be_watched() {
    let b = Bench::new();
    fs::write(b.path("state"), "a file where a directory should be").unwrap();
    let out = b.run(&[], "describe exit 3").output().unwrap();
    assert_eq!(out.status.code(), Some(3));
    let said = err(&out);
    assert!(said.contains("nothing will be cleaned up"), "{said}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("children=none"));
}

#[test]
fn an_agent_that_cannot_be_started_gives_the_codes_of_a_shell() {
    let b = Bench::new();
    let out = b.tool(&["run", "--", "no-such-agent"]).output().unwrap();
    assert_eq!(out.status.code(), Some(127), "{}", err(&out));
    b.ended();
    let b = Bench::new();
    let out = b.tool(&["run", "--", "/"]).output().unwrap();
    assert_eq!(out.status.code(), Some(126), "{}", err(&out));
    for bad in [&["run", "claude"][..], &["run", "--"], &["frob"], &[]] {
        assert_eq!(b.tool(bad).output().unwrap().status.code(), Some(2));
    }
}

#[test]
fn the_ledger_is_private_and_holds_no_arguments() {
    let b = Bench::new();
    let mut child = b
        .run(&[], "ignore token=hunter2 pid @agent linger")
        .spawn()
        .unwrap();
    b.pid("agent");
    until(
        || !b.ledger()["processes"].as_array().unwrap().is_empty(),
        "the ledger",
    );
    let file = b.ledger_file();
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&file), mode(file.parent().unwrap())), (0o600, 0o700));
    let text = fs::read_to_string(&file).unwrap();
    assert!(!text.contains("hunter2"), "{text}");
    let json: Value = serde_json::from_str(&b.ok(&["ps", "--json"])).unwrap();
    assert_eq!(json[0]["state"], "running");
    assert!(json[0]["memory_bytes"].as_u64().unwrap() > 0);
    child.kill().unwrap();
    child.wait().unwrap();
    b.ended();
}

/// A session within a session: ending the outer one ends the inner one.
#[test]
fn sessions_can_be_nested() {
    let b = Bench::new();
    let mut cmd = b.tool(&["run", "--grace", "0s", "--", "/bin/sh", "-c"]);
    let inner = format!(
        "'{}' run --grace 0s -- '{}' detach '{}' pid '{}' linger & sleep 50",
        env!("CARGO_BIN_EXE_agentscope"),
        leaker(),
        b.path("a"),
        b.path("inner"),
    );
    let mut outer = cmd.arg(inner).spawn().unwrap();
    let (a, inner) = (b.pid("a"), b.pid("inner"));
    outer.kill().unwrap();
    outer.wait().unwrap();
    until(|| !alive(a) && !alive(inner), "both sessions to end");
    until(|| b.ok(&["ps"]).starts_with("no sessions"), "both ledgers");
}
