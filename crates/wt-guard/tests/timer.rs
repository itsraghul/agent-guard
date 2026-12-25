//! The timer: every known worktree gets its snapshot, whatever state the others are in, and
//! turning it on and off changes nothing else. The system's scheduler is replaced by a
//! stand-in; everything the stand-in would start is the real program.

mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

fn repo(sb: &Sandbox, name: &str) -> PathBuf {
    let r = sb.repo(name);
    write(r.join("a.txt"), "one\n");
    write(r.join(".gitignore"), ".env\n");
    sb.commit_all(&r, "base");
    r
}

fn worktree(sb: &Sandbox, repo: &Path, name: &str) -> PathBuf {
    let dir = sb.root.join(name);
    let branch = name.replace('/', "-");
    sb.git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            dir.to_str().unwrap(),
        ],
    );
    dir
}

/// Runs what the scheduler runs. It must succeed and be silent, whatever happens.
fn tick_with(sb: &Sandbox, env: &[(&str, &str)]) -> String {
    let r = run(sb
        .wtg_cmd(&sb.root)
        .args(["timer", "run"])
        .envs(env.iter().copied()));
    assert!(r.ok);
    assert_eq!((r.stdout.as_str(), r.stderr.as_str()), ("", ""));
    let log = read(sb.root.join("state/wt-guard/timer.log"));
    log.lines().last().unwrap().to_string()
}

fn tick(sb: &Sandbox) -> String {
    tick_with(sb, &[])
}

fn message(sb: &Sandbox, repo: &Path, worktree: &str) -> String {
    let refs = sb.git(
        repo,
        &["for-each-ref", "--sort=-refname", "--format=%(refname)"],
    );
    let newest = refs
        .lines()
        .find(|r| r.starts_with(&format!("refs/agent-backup/{worktree}-")))
        .unwrap_or_else(|| panic!("no snapshot of {worktree}: {refs}"));
    sb.message(repo, newest)
}

#[test]
fn every_worktree_of_every_repository_in_use_is_snapshotted() {
    let sb = Sandbox::new();
    let (one, two, unused) = (repo(&sb, "one"), repo(&sb, "two"), repo(&sb, "unused"));
    write(unused.join("new.txt"), "x\n");
    // One snapshot anywhere in a repository is what makes it known.
    sb.snap(&one);
    sb.snap(&two);
    let fox = worktree(&sb, &one, "fox");
    write(fox.join("new.txt"), "unsaved\n");
    write(fox.join(".env"), "KEY=1\n");

    let line = tick(&sb);

    assert!(
        line.contains("3 worktree(s) in 2 repositories: 1 new snapshot(s), 2 unchanged"),
        "{line}"
    );
    assert!(line.contains(&format!("of {}", fox.display())), "{line}");
    let saved = message(&sb, &one, "fox");
    assert!(saved.contains("\nTrigger: timer\n"), "{saved}");
    assert!(saved.contains("\nVault-Files: 1\n"), "{saved}");
    assert_eq!(sb.snapshot_count(&unused), 0);

    // Nothing changed, so nothing is added.
    assert!(tick(&sb).contains("0 new snapshot(s), 3 unchanged"));
    assert_eq!(sb.snapshot_count(&one), 2);

    // The point of it all: something no hook saw removes the worktree.
    fs::remove_dir_all(&fox).unwrap();
    assert!(tick(&sb).contains("2 worktree(s) in 2 repositories: 0 new"));
    let id = sb.wtg_ok(&one, &["ls"]);
    let id = id.lines().find(|l| l.contains("MISSING")).unwrap();
    let back = sb.root.join("back");
    let id = id.split_whitespace().next().unwrap();
    sb.wtg_ok(&one, &["restore", id, "--to", back.to_str().unwrap()]);
    assert_eq!(read(back.join("new.txt")), "unsaved\n");
    assert_eq!(read(back.join(".env")), "KEY=1\n");
}

#[test]
fn the_same_by_hand_says_what_it_did() {
    let sb = Sandbox::new();
    let one = repo(&sb, "one");
    sb.snap(&one);
    write(one.join("a.txt"), "two\n");
    // From outside every repository.
    let out = sb.wtg_ok(&sb.root, &["snap", "--all"]);
    assert!(out.starts_with("snapshot s_"), "{out}");
    assert!(
        out.contains("1 worktree(s) in 1 repositories: 1 new"),
        "{out}"
    );
    assert!(message(&sb, &one, "one").contains("\nTrigger: manual\n"));
    assert!(!sb.wtg(&sb.root, &["snap", "--all", "one"]).ok);
}

#[test]
fn what_is_gone_is_passed_over() {
    let sb = Sandbox::new();
    let (one, two) = (repo(&sb, "one"), repo(&sb, "two"));
    sb.snap(&one);
    sb.snap(&two);
    let gone = worktree(&sb, &one, "gone");
    fs::remove_dir_all(gone).unwrap();
    // A directory that was a worktree and is another repository now.
    let taken = worktree(&sb, &one, "taken");
    fs::remove_dir_all(&taken).unwrap();
    repo(&sb, "taken");
    fs::remove_dir_all(&two).unwrap();

    let line = tick(&sb);

    assert!(
        line.ends_with("1 worktree(s) in 1 repositories: 0 new snapshot(s), 1 unchanged"),
        "{line}"
    );
    assert_eq!(sb.snapshot_count(&taken), 0);
    let status = status(&sb);
    assert!(status.contains("two  (not there now)"), "{status}");
}

#[test]
fn a_damaged_record_is_ignored_and_written_again() {
    let sb = Sandbox::new();
    let (one, two) = (repo(&sb, "one"), repo(&sb, "two"));
    sb.snap(&one);
    let repos = sb.root.join("state/wt-guard/repos");
    let record = repos.join(&names(&repos)[0]).join("repository");
    let good = fs::read(&record).unwrap();
    let elsewhere = format!("{}/.git\0{0}\0", two.display());
    let relative = format!("{}/.git\0two\0", one.display());
    for bad in [
        &good[..good.len() - 3],
        b"",
        b"x\0y\0",
        elsewhere.as_bytes(),
        relative.as_bytes(),
    ] {
        fs::write(&record, bad).unwrap();
        assert!(tick(&sb).contains("0 worktree(s) in 0 repositories"));
        assert_eq!(sb.snapshot_count(&two), 0);
        sb.wtg_ok(&one, &["snap"]);
        assert_eq!(fs::read(&record).unwrap(), good);
    }
    // Nothing is left over from writing it.
    let state = record.parent().unwrap();
    let strays = names(state);
    let strays = strays.iter().filter(|n| n.starts_with("repository"));
    assert_eq!(strays.count(), 1);
}

#[test]
fn unusual_repositories_are_found() {
    let sb = Sandbox::new();
    let source = repo(&sb, "source");

    // A bare repository that has nothing but worktrees.
    let bare = sb.root.join("bare.git");
    let from = source.to_str().unwrap();
    sb.git(
        &sb.root,
        &["clone", "-q", "--bare", from, bare.to_str().unwrap()],
    );
    let (a, b) = (
        worktree(&sb, &bare, "bare-a"),
        worktree(&sb, &bare, "bare-b"),
    );
    sb.snap(&a);
    write(b.join("new.txt"), "b\n");

    // A submodule: git lists its git dir where the checkout should be.
    let outer = repo(&sb, "outer");
    let add = [
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "add",
        "-q",
        from,
        "inner",
    ];
    sb.git(&outer, &add);
    let inner = outer.join("inner");
    sb.snap(&inner);
    write(inner.join("new.txt"), "inner\n");

    let line = tick(&sb);

    assert!(
        line.contains("3 worktree(s) in 2 repositories: 2 new snapshot(s), 1 unchanged"),
        "{line}"
    );
    assert_eq!(sb.snapshot_count(&inner), 2);
    assert_eq!(sb.snapshot_count(&bare), 2);
    // A repository was not used itself just because a submodule in it was.
    assert_eq!(sb.snapshot_count(&outer), 0);
}

/// A `PATH` on which `git` first runs `script`, with the working directory in `$PWD`.
fn git_that(sb: &Sandbox, script: &str) -> String {
    let real = run(Command::new("sh").args(["-c", "command -v git"])).stdout;
    let bin = sb.root.join("bin");
    let real = real.trim();
    write(
        bin.join("git"),
        &format!("#!/bin/sh\n{script}\nexec '{real}' \"$@\"\n"),
    );
    chmod(bin.join("git"), 0o755);
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

#[test]
fn a_stuck_or_broken_repository_does_not_stop_the_others() {
    let sb = Sandbox::new();
    let all = ["a-stuck", "b-broken", "c-fine"].map(|name| {
        let r = repo(&sb, name);
        sb.snap(&r);
        write(r.join("a.txt"), "two\n");
        r
    });
    let path = git_that(
        &sb,
        "case \"$PWD\" in */a-stuck*) exec sleep 20;; */b-broken*) echo 'fatal: broken' >&2; exit 128;; esac",
    );
    let started = Instant::now();
    let line = tick_with(&sb, &[("PATH", &path), ("WT_GUARD_TIMER_STEP_MS", "4000")]);

    assert!(started.elapsed() < Duration::from_secs(18), "{line}");
    assert_eq!(sb.snapshot_count(&all[2]), 2, "{line}");
    assert!(
        line.contains("a-stuck") && line.contains("gave up after 4 s"),
        "{line}"
    );
    assert!(
        line.contains("b-broken") && line.contains("fatal: broken"),
        "{line}"
    );
}

#[test]
fn old_snapshots_are_removed_once_a_day() {
    let sb = Sandbox::new();
    let one = repo(&sb, "one");
    sb.snap(&one);
    let slug = sb.git(&one, &["for-each-ref", "--format=%(refname)"]);
    let slug = slug.lines().find(|r| r.contains("agent-backup")).unwrap();
    let slug = slug.rsplit_once('/').unwrap().0.to_string();
    // Snapshots from one hour long ago, each a commit of its own.
    let message = sb.root.join("message");
    fs::write(&message, sb.message(&one, &slug_newest(&sb, &one)) + "\n").unwrap();
    let fill = |from: u32| {
        for i in from..from + 30 {
            let when = format!("@{} +0000", 1_700_000_000 + i);
            let out = sb
                .git_cmd(&one)
                .args(["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-F"])
                .arg(&message)
                .env("GIT_COMMITTER_DATE", &when)
                .env("GIT_AUTHOR_DATE", &when)
                .output()
                .unwrap();
            let commit = String::from_utf8(out.stdout).unwrap().trim().to_string();
            let name = format!("{slug}/20231114T2213{i:02}.000000Z-{}", &commit[..7]);
            sb.git(&one, &["update-ref", &name, &commit]);
        }
    };
    fill(20);
    assert_eq!(sb.snapshot_count(&one), 31);

    let line = tick(&sb);
    assert!(line.contains("one: removed 11 old snapshot(s)"), "{line}");
    assert_eq!(sb.snapshot_count(&one), 20);

    // Not again on the same day.
    fill(20);
    assert!(!tick(&sb).contains("removed"));
    assert_eq!(sb.snapshot_count(&one), 31);

    // A day later, and also when the clock was wrong.
    let repos = sb.root.join("state/wt-guard/repos");
    let stamp = repos.join(&names(&repos)[0]).join("last-cleanup");
    let now = now_secs();
    fs::write(&stamp, format!("{}\n", now - 86_000)).unwrap();
    assert!(!tick(&sb).contains("removed"));
    for at in [now - 86_401, now + 999_999] {
        fill(20);
        fs::write(&stamp, format!("{at}\n")).unwrap();
        // By hand it never cleans up, even when a cleanup is due.
        sb.wtg_ok(&sb.root, &["snap", "--all"]);
        assert_eq!(sb.snapshot_count(&one), 31);
        let line = tick(&sb);
        assert!(line.contains("removed 11 old snapshot(s)"), "{line}");
    }
}

fn slug_newest(sb: &Sandbox, repo: &Path) -> String {
    let refs = ["for-each-ref", "--format=%(refname)", "refs/agent-backup"];
    sb.git(repo, &refs).lines().last().unwrap().to_string()
}

#[cfg(target_os = "macos")]
#[test]
fn folders_macos_protects_are_left_to_the_hooks() {
    let sb = Sandbox::new();
    fs::create_dir_all(sb.root.join("home/Documents")).unwrap();
    let inside = repo(&sb, "home/Documents/app");
    sb.snap(&inside);
    write(inside.join("a.txt"), "two\n");

    let line = tick(&sb);
    assert!(
        line.contains("0 worktree(s)") && line.contains("1 repositories left out"),
        "{line}"
    );
    assert_eq!(sb.snapshot_count(&inside), 1);
    assert!(status(&sb).contains("app  (left out: macOS would ask for permission)"));

    // In a terminal the person is there to answer, and has usually done so already.
    sb.wtg_ok(&sb.root, &["snap", "--all"]);
    assert_eq!(sb.snapshot_count(&inside), 2);
}

/// Stand-ins for `launchctl` and `systemctl`: they note what they are asked, and whether the
/// timer is loaded is a file. With a file called `refuse` they do not start anything.
fn scheduler(sb: &Sandbox) -> String {
    let bin = sb.root.join("bin");
    let script = format!(
        r#"#!/bin/sh
cd '{}' || exit 9
echo "$(basename "$0") $*" >> asked
case " $* " in
  *" bootstrap "*|*" restart "*)
    [ -e refuse ] && {{ echo "Bootstrap failed: no session" >&2; exit 5; }}
    [ -e loaded ] && [ "$1" = bootstrap ] && exit 37
    : > loaded;;
  *" bootout "*|*" disable "*) [ -e loaded ] || exit 3; mv loaded was-loaded;;
  *" print "*|*" is-active "*) [ -e loaded ] || exit 3;;
esac
"#,
        sb.root.display()
    );
    for name in ["launchctl", "systemctl"] {
        write(bin.join(name), &script);
        chmod(bin.join(name), 0o755);
    }
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

fn timer(sb: &Sandbox, args: &[&str]) -> Run {
    let path = scheduler(sb);
    run(sb
        .wtg_cmd(&sb.root)
        .arg("timer")
        .args(args)
        .env("PATH", path))
}

fn status(sb: &Sandbox) -> String {
    let r = timer(sb, &["status"]);
    assert!(r.ok, "{}", r.stderr);
    r.stdout
}

fn installed(sb: &Sandbox) -> Vec<String> {
    let home = sb.root.join("home");
    files_under(&home)
}

#[test]
fn it_is_turned_on_and_off() {
    let sb = Sandbox::new();
    assert!(status(&sb).contains("timer     off"));

    // Looking at it, or having nobody to ask, changes nothing.
    let shown = timer(&sb, &["on", "--dry-run"]);
    assert!(
        shown.stdout.contains("nothing was changed"),
        "{}",
        shown.stdout
    );
    let refused = timer(&sb, &["on"]);
    assert!(!refused.ok && refused.stderr.contains("there is nobody to ask"));
    assert_eq!(installed(&sb), Vec::<String>::new());
    assert!(!sb.root.join("loaded").exists());

    let on = timer(&sb, &["on", "--yes"]);
    assert!(on.ok, "{}{}", on.stdout, on.stderr);
    let files = installed(&sb);
    assert_eq!(files.len(), if cfg!(target_os = "macos") { 1 } else { 2 });
    for file in &files {
        // Exactly what was shown before.
        assert!(
            shown
                .stdout
                .contains(&read(sb.root.join("home").join(file))),
            "{file}"
        );
    }
    let now = status(&sb);
    assert!(now.contains("timer     on, every 10 minutes"), "{now}");

    // Again: nothing to do, and the scheduler is not bothered.
    let asked = || read(sb.root.join("asked"));
    let starts = |text: &str| text.matches("bootstrap").count() + text.matches("restart").count();
    let before = starts(&asked());
    assert!(
        timer(&sb, &["on", "--yes"])
            .stdout
            .starts_with("already on")
    );
    assert_eq!(starts(&asked()), before);

    // Something else stopped it, or it has other settings: it is started afresh.
    fs::remove_file(sb.root.join("loaded")).unwrap();
    assert!(status(&sb).contains("NOT RUNNING"));
    assert!(timer(&sb, &["on", "--yes"]).ok);
    let first = sb.root.join("home").join(&files[0]);
    write(&first, "old settings\n");
    let again = timer(&sb, &["on", "--yes"]);
    assert!(
        again.ok && again.stdout.contains("this replaces them"),
        "{}",
        again.stderr
    );
    assert!(shown.stdout.contains(&read(&first)));
    assert!(sb.root.join("loaded").exists());

    let off = timer(&sb, &["off"]);
    assert!(off.ok, "{}", off.stderr);
    assert_eq!(installed(&sb), Vec::<String>::new());
    assert!(!sb.root.join("loaded").exists());
    assert!(timer(&sb, &["off"]).stdout.contains("already off"));
}

#[test]
fn a_timer_that_does_not_start_leaves_nothing_behind() {
    let sb = Sandbox::new();
    write(sb.root.join("refuse"), "");
    let r = timer(&sb, &["on", "--yes"]);
    assert!(!r.ok);
    assert!(
        r.stderr.contains("so it is off") && r.stderr.contains("no session"),
        "{}",
        r.stderr
    );
    assert_eq!(installed(&sb), Vec::<String>::new());
}

/// Reads the program, its arguments and its variables back out of the installed files, with
/// the system's own reader where there is one, and starts it the way a scheduler does.
#[test]
fn what_it_installs_takes_a_snapshot() {
    let sb = Sandbox::new();
    let one = repo(&sb, "one");
    sb.snap(&one);
    write(one.join("a.txt"), "two\n");
    assert!(timer(&sb, &["on", "--yes"]).ok);
    let home = sb.root.join("home");
    let file = |end: &str| {
        let files = installed(&sb);
        home.join(files.iter().find(|f| f.ends_with(end)).unwrap())
    };

    let mut cmd;
    if cfg!(target_os = "macos") {
        let plist = file(".plist");
        let json = run(Command::new("plutil")
            .args(["-convert", "json", "-o", "-"])
            .arg(&plist));
        assert!(json.ok, "{}{}", json.stdout, json.stderr);
        let job: serde_json::Value = serde_json::from_str(&json.stdout).unwrap();
        assert_eq!(job["StartInterval"], 600);
        assert_eq!(job["RunAtLoad"], true);
        let words: Vec<&str> = job["ProgramArguments"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w.as_str().unwrap())
            .collect();
        cmd = Command::new(words[0]);
        cmd.args(&words[1..]).env_clear();
        for (name, value) in job["EnvironmentVariables"].as_object().unwrap() {
            cmd.env(name, value.as_str().unwrap());
        }
    } else {
        let service = file("wt-guard.service");
        // Checks both files, and that the program exists, where systemd is installed.
        let verify = Command::new("systemd-analyze")
            .args(["verify", "--user", "--man=no"])
            .args([&service, &file("wt-guard.timer")])
            .output();
        if let Ok(out) = verify {
            let said = String::from_utf8_lossy(&out.stderr).into_owned();
            assert!(!said.contains("wt-guard."), "{said}");
        }
        let text = read(&service);
        let value = |line: &str| line.replace("%%", "%").replace('"', "");
        let start = text.lines().find_map(|l| l.strip_prefix("ExecStart="));
        let start = value(start.unwrap());
        let mut words = start.split(' ');
        cmd = Command::new(words.next().unwrap());
        cmd.args(words).env_clear();
        for line in text.lines().filter_map(|l| l.strip_prefix("Environment=")) {
            let line = value(line);
            let (name, value) = line.split_once('=').unwrap();
            cmd.env(name, value);
        }
    }
    let r = run(cmd
        .current_dir("/")
        .env("GIT_CONFIG_GLOBAL", sb.root.join("gitconfig")));
    assert!(r.ok, "{}", r.stderr);
    assert_eq!(sb.snapshot_count(&one), 2);
    assert!(status(&sb).contains("1 worktree(s) in 1 repositories: 1 new snapshot(s)"));
}
