//! Cleanup: old snapshots go, the ones that matter stay, and no snapshot that stays loses the
//! ignored files it needs.

mod common;

use common::*;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const DAY: u64 = 86_400;

fn repo(sb: &Sandbox) -> PathBuf {
    let r = sb.repo("r");
    write(r.join("a.txt"), "one\n");
    write(r.join(".gitignore"), ".env\n");
    sb.commit_all(&r, "base");
    r
}

/// Takes a snapshot and makes it look as if it had been taken `age` seconds ago: the same tree,
/// parents and message, committed at an earlier time, under a ref named for that time.
fn old_snap(sb: &Sandbox, dir: &Path, age: u64) -> String {
    let commit = sb.snap_with(dir, &["--force"]);
    backdate(sb, dir, &commit, age)
}

fn backdate(sb: &Sandbox, dir: &Path, commit: &str, age: u64) -> String {
    let refname = sb.git(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--points-at",
            commit,
            "refs/agent-backup",
        ],
    );
    let message = sb.root.join(format!("message-{commit}"));
    fs::write(&message, sb.message(dir, commit) + "\n").unwrap();
    let when = now_secs() - age;
    let mut args: Vec<String> = vec!["commit-tree".into(), format!("{commit}^{{tree}}")];
    for parent in sb
        .git(dir, &["show", "-s", "--format=%P", commit])
        .split_whitespace()
    {
        args.extend(["-p".into(), parent.into()]);
    }
    args.extend(["-F".into(), message.to_str().unwrap().into()]);
    let out = sb
        .git_cmd(dir)
        .args(&args)
        .env("GIT_COMMITTER_DATE", format!("@{when} +0000"))
        .env("GIT_AUTHOR_DATE", format!("@{when} +0000"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let new = String::from_utf8(out.stdout).unwrap().trim().to_string();
    let stamp = sb.git(
        dir,
        &[
            "show",
            "-s",
            "--date=format-local:%Y%m%dT%H%M%S",
            "--format=%cd",
            &new,
        ],
    );
    let slug_dir = refname.rsplit_once('/').unwrap().0;
    let new_ref = format!("{slug_dir}/{stamp}.000000Z-{}", &new[..7]);
    sb.git(dir, &["update-ref", &new_ref, &new]);
    sb.git(dir, &["update-ref", "-d", &refname]);
    new
}

/// Twenty snapshots from just now, so that "the last twenty" protects nothing older. One is
/// real; the others are more refs to it, which is all that cleanup looks at.
fn twenty_recent(sb: &Sandbox, dir: &Path) {
    write(dir.join("a.txt"), "recent\n");
    let commit = sb.snap_with(dir, &["--force"]);
    let refname = sb.git(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--points-at",
            &commit,
            "refs/agent-backup",
        ],
    );
    for i in 1..20 {
        sb.git(dir, &["update-ref", &format!("{refname}{i:02}"), &commit]);
    }
}

fn exists(sb: &Sandbox, dir: &Path, commit: &str) -> bool {
    let refs = sb.git(
        dir,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/agent-backup",
        ],
    );
    refs.lines().any(|line| line == commit)
}

fn state(sb: &Sandbox) -> PathBuf {
    let repos = sb.root.join("state/wt-guard/repos");
    repos.join(&names(&repos)[0])
}

/// The contents of everything stored in the vault.
fn stored(sb: &Sandbox) -> Vec<String> {
    let objects = state(sb).join("vault/objects");
    let mut all: Vec<String> = files_under(&objects)
        .iter()
        .map(|f| read(objects.join(f)))
        .collect();
    all.sort();
    all
}

fn manifests(sb: &Sandbox) -> Vec<String> {
    names(&state(sb).join("vault/manifests"))
}

/// Everything in the state directory, with contents, for "nothing was changed".
fn everything(sb: &Sandbox, dir: &Path) -> (String, std::collections::BTreeMap<String, String>) {
    (sb.git(dir, &["for-each-ref"]), tree(&state(sb)))
}

#[test]
fn old_snapshots_go_with_the_ignored_files_only_they_had() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=old\n");
    let old = old_snap(&sb, &r, 40 * DAY);
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);
    assert_eq!(stored(&sb), ["KEY=current\n", "KEY=old\n"]);
    let index = fs::read(r.join(".git/index")).unwrap();
    let status = sb.status(&r);
    let branches = sb.git(&r, &["for-each-ref", "refs/heads"]);

    let before = everything(&sb, &r);
    let preview = sb.wtg_ok(&r, &["gc", "--dry-run"]);
    assert!(
        preview.contains("would remove 1 snapshot(s), would keep 20"),
        "{preview}"
    );
    assert!(preview.contains(&format!("s_{}  40 d ago", &old[..7])));
    assert!(preview.contains("would remove 1 saved ignored file(s)"));
    assert!(preview.contains("nothing was changed"));
    assert_eq!(everything(&sb, &r), before, "a dry run changes nothing");

    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(out.contains("removed 1 snapshot(s), kept 20"), "{out}");
    assert!(
        out.contains("removed 1 saved ignored file(s) that no snapshot needs (8 bytes)"),
        "{out}"
    );
    assert!(!exists(&sb, &r, &old));
    assert_eq!(sb.snapshot_count(&r), 20);
    assert_eq!(stored(&sb), ["KEY=current\n"]);
    assert_eq!(manifests(&sb).len(), 1);
    // Nothing of the user's was touched.
    assert_eq!(fs::read(r.join(".git/index")).unwrap(), index);
    assert_eq!(sb.status(&r), status);
    assert_eq!(sb.git(&r, &["for-each-ref", "refs/heads"]), branches);

    let again = sb.wtg_ok(&r, &["gc"]);
    assert!(again.contains("removed 0 snapshot(s), kept 20"), "{again}");
}

#[test]
fn the_last_snapshots_of_a_deleted_worktree_stay_and_still_restore() {
    let sb = Sandbox::new();
    let main = repo(&sb);
    let wt = sb.root.join("fox");
    sb.git(
        &main,
        &["worktree", "add", "-q", "-b", "fox", wt.to_str().unwrap()],
    );
    write(wt.join(".env"), "KEY=fox\n");
    write(wt.join("found.txt"), "work\n");
    let files = tree(&wt);
    let s = old_snap(&sb, &wt, 300 * DAY);
    sb.git(
        &main,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    write(main.join(".env"), "KEY=main\n");
    let gone = old_snap(&sb, &main, 299 * DAY);
    write(main.join(".env"), "KEY=main now\n");
    twenty_recent(&sb, &main);

    sb.wtg_ok(&main, &["gc"]);
    assert!(!exists(&sb, &main, &gone));
    assert!(exists(&sb, &main, &s));
    assert_eq!(stored(&sb), ["KEY=fox\n", "KEY=main now\n"]);

    sb.git(&main, &["gc", "-q", "--prune=now"]);
    let back = sb.root.join("back");
    let id = format!("s_{}", &s[..7]);
    let out = sb.wtg_ok(&main, &["restore", &id, "--to", back.to_str().unwrap()]);
    assert!(out.contains("restored 1 ignored file(s)"), "{out}");
    assert_eq!(tree(&back), files);
}

#[test]
fn a_file_shared_with_a_snapshot_that_stays_is_kept() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".gitignore"), ".env\n.env.*\n");
    write(r.join(".env"), "KEY=same\n");
    // One old snapshot with the very same set of files, and one with an extra file.
    let same = old_snap(&sb, &r, 40 * DAY);
    write(r.join(".env.test"), "KEY=extra\n");
    let extra = old_snap(&sb, &r, 41 * DAY);
    fs::remove_file(r.join(".env.test")).unwrap();
    twenty_recent(&sb, &r);
    assert_eq!(manifests(&sb).len(), 2);

    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(out.contains("removed 2 snapshot(s)"), "{out}");
    assert!(!exists(&sb, &r, &same) && !exists(&sb, &r, &extra));
    assert_eq!(stored(&sb), ["KEY=same\n"]);
    // The next snapshot uses the stored file again without copying it, and finds it there.
    write(r.join("a.txt"), "later\n");
    sb.snap(&r);
    assert_eq!(stored(&sb), ["KEY=same\n"]);
}

#[test]
fn a_file_that_was_removed_is_saved_again_when_it_comes_back() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    // At rest, so its hash is remembered along with what it looked like.
    std::thread::sleep(Duration::from_millis(3100));
    old_snap(&sb, &r, 40 * DAY);
    let aside = sb.root.join("aside");
    fs::rename(r.join(".env"), &aside).unwrap();
    twenty_recent(&sb, &r);
    sb.wtg_ok(&r, &["gc"]);
    assert!(stored(&sb).is_empty());

    fs::rename(&aside, r.join(".env")).unwrap();
    sb.snap(&r);
    assert_eq!(stored(&sb), ["KEY=a\n"]);
}

/// Deleting the refs by hand, or replacing the repository with a fresh clone at the same path,
/// leaves files that no snapshot names. They may be the last copies.
#[test]
fn files_whose_snapshots_vanished_some_other_way_stay_for_thirty_days() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=last copy\n");
    sb.snap(&r);
    fs::remove_dir_all(r.join(".git")).unwrap();
    fs::remove_file(r.join(".env")).unwrap();
    sb.git(&r, &["init", "-q", "-b", "main"]);
    sb.commit_all(&r, "a new repository in the same place");

    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(
        out.contains("1 set(s) of saved ignored files belong to no snapshot"),
        "{out}"
    );
    assert_eq!(stored(&sb), ["KEY=last copy\n"]);

    let manifest = state(&sb).join("vault/manifests").join(&manifests(&sb)[0]);
    let set_age = |days: u64| {
        File::options()
            .append(true)
            .open(&manifest)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(days * DAY))
            .unwrap()
    };
    set_age(29);
    sb.wtg_ok(&r, &["gc"]);
    assert_eq!(stored(&sb), ["KEY=last copy\n"]);
    set_age(31);
    sb.wtg_ok(&r, &["gc"]);
    assert!(stored(&sb).is_empty() && manifests(&sb).is_empty());
}

#[test]
fn using_a_saved_set_again_restarts_its_thirty_days() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    sb.snap(&r);
    let manifest = state(&sb).join("vault/manifests").join(&manifests(&sb)[0]);
    let long_ago = SystemTime::now() - Duration::from_secs(90 * DAY);
    File::options()
        .append(true)
        .open(&manifest)
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    write(r.join("a.txt"), "two\n");
    sb.snap(&r);
    for name in sb
        .git(
            &r,
            &["for-each-ref", "--format=%(refname)", "refs/agent-backup"],
        )
        .lines()
    {
        sb.git(&r, &["update-ref", "-d", name]);
    }
    sb.wtg_ok(&r, &["gc"]);
    assert_eq!(stored(&sb), ["KEY=a\n"]);
}

#[test]
fn a_list_that_cannot_be_read_stops_the_removal_of_files() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=old\n");
    let old = old_snap(&sb, &r, 40 * DAY);
    let first = manifests(&sb)[0].clone();
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);
    let current = manifests(&sb).into_iter().find(|m| *m != first).unwrap();
    write(
        state(&sb).join("vault/manifests").join(current),
        "wt-guard vault 9\nwritten by a later version\n",
    );

    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(out.contains("cannot be read"), "{out}");
    assert!(!exists(&sb, &r, &old));
    assert_eq!(stored(&sb), ["KEY=current\n", "KEY=old\n"]);
}

#[test]
fn refs_of_someone_else_are_left_alone() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=old\n");
    old_snap(&sb, &r, 40 * DAY);
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);
    sb.git(&r, &["update-ref", "refs/agent-backup/mine/keep", "HEAD"]);

    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(out.contains("removed 1 snapshot(s), kept 20"), "{out}");
    assert!(out.contains("1 ref(s) under refs/agent-backup/"), "{out}");
    assert!(sb.git_ok(&r, &["rev-parse", "refs/agent-backup/mine/keep"]));
    assert_eq!(stored(&sb).len(), 2, "what cannot be judged is not removed");
}

/// Between reading the refs and removing them, someone points one of them at something else.
#[test]
fn a_ref_that_changed_meanwhile_stops_the_whole_removal() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=old\n");
    let kept = old_snap(&sb, &r, 41 * DAY);
    old_snap(&sb, &r, 40 * DAY);
    let changed = sb.git(
        &r,
        &["for-each-ref", "--format=%(refname)", "refs/agent-backup"],
    );
    let changed = changed.lines().last().unwrap();
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);

    let path = git_that(
        &sb,
        "update-ref",
        &format!("\"$GIT\" update-ref {changed} HEAD"),
    );
    let out = run(sb.wtg_cmd(&r).arg("gc").env("PATH", path));
    assert!(!out.ok, "{}", out.stdout);
    assert_eq!(sb.snapshot_count(&r), 22);
    assert!(exists(&sb, &r, &kept));
    assert_eq!(stored(&sb), ["KEY=current\n", "KEY=old\n"]);
}

/// `git update-ref -d` follows a symbolic ref and deletes what it points at.
#[test]
fn a_symbolic_ref_does_not_take_its_target_along() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    let old = old_snap(&sb, &r, 40 * DAY);
    let name = sb.git(
        &r,
        &["for-each-ref", "--format=%(refname)", "refs/agent-backup"],
    );
    sb.git(&r, &["branch", "precious", &old]);
    sb.git(&r, &["symbolic-ref", &name, "refs/heads/precious"]);
    twenty_recent(&sb, &r);
    sb.wtg_ok(&r, &["gc"]);
    assert_eq!(sb.snapshot_count(&r), 20);
    assert_eq!(sb.git(&r, &["rev-parse", "precious"]), old);
}

/// The lock file, held the way a running wt-guard holds it.
fn hold(sb: &Sandbox, alone: bool) -> File {
    let file = File::options()
        .create(true)
        .append(true)
        .open(state(sb).join("lock/vault.lock"))
        .unwrap();
    if alone {
        file.lock().unwrap();
    } else {
        file.lock_shared().unwrap();
    }
    file
}

/// A snapshot in progress has stored its files but has no ref yet.
#[test]
fn cleanup_waits_for_a_snapshot_that_is_running() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    old_snap(&sb, &r, 40 * DAY);
    twenty_recent(&sb, &r);
    let running = hold(&sb, false);
    let mut gc = sb.wtg_cmd(&r).arg("gc").spawn().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(gc.try_wait().unwrap().is_none(), "it is waiting");
    assert_eq!(sb.snapshot_count(&r), 21, "and has removed nothing");
    drop(running);
    assert!(gc.wait().unwrap().success());
    assert_eq!(sb.snapshot_count(&r), 20);
}

/// A `PATH` on which git first runs `script` whenever it is called with `subcommand`. `$GIT` is
/// the real one.
fn git_that(sb: &Sandbox, subcommand: &str, script: &str) -> String {
    let real = run(std::process::Command::new("sh").args(["-c", "command -v git"])).stdout;
    let bin = sb.root.join("bin");
    write(
        bin.join("git"),
        &format!(
            "#!/bin/sh\nGIT='{}'\ncase \" $* \" in *\" {subcommand} \"*) {script};; esac\nexec \"$GIT\" \"$@\"\n",
            real.trim()
        ),
    );
    chmod(bin.join("git"), 0o755);
    format!("{}:{}", bin.display(), std::env::var("PATH").unwrap())
}

/// The moment that matters, made to last: the snapshot has stored its ignored file, or found it
/// already stored, and has no ref yet. The only other snapshot with that file is due to go.
#[test]
fn a_file_in_use_by_an_unfinished_snapshot_is_not_removed() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    old_snap(&sb, &r, 40 * DAY);
    write(r.join(".env"), "KEY=b\n");
    twenty_recent(&sb, &r);
    write(r.join(".env"), "KEY=a\n");

    // A git that stops at `commit-tree` until it is told to go on.
    let (at, go) = (sb.root.join("paused"), sb.root.join("go"));
    let path = git_that(
        &sb,
        "commit-tree",
        &format!(
            ": >'{}'; while [ ! -e '{}' ]; do sleep 0.05; done",
            at.display(),
            go.display()
        ),
    );
    let mut snap = sb
        .wtg_cmd(&r)
        .args(["snap", "--quiet"])
        .env("PATH", path)
        .spawn()
        .unwrap();
    let started = Instant::now();
    while !at.exists() {
        assert!(started.elapsed() < Duration::from_secs(30), "never paused");
        std::thread::sleep(Duration::from_millis(20));
    }

    let mut gc = sb.wtg_cmd(&r).arg("gc").spawn().unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    let waited = gc.try_wait().unwrap().is_none();
    write(&go, "");
    assert!(snap.wait().unwrap().success());
    assert!(gc.wait().unwrap().success());
    assert!(waited, "cleanup went ahead of the snapshot");
    assert_eq!(sb.snapshot_count(&r), 21, "only the old one went");
    assert_eq!(stored(&sb), ["KEY=a\n", "KEY=b\n"]);
}

#[test]
fn restore_waits_for_a_cleanup_before_it_creates_anything() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    let id = format!("s_{}", &sb.snap(&r)[..7]);
    let back = sb.root.join("back");
    let cleanup = hold(&sb, true);
    let mut restore = sb
        .wtg_cmd(&r)
        .args(["restore", &id, "--to", back.to_str().unwrap()])
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(restore.try_wait().unwrap().is_none(), "it is waiting");
    assert!(!back.exists());
    drop(cleanup);
    assert!(restore.wait().unwrap().success());
    assert_eq!(read(back.join(".env")), "KEY=a\n");
}

#[test]
fn a_snapshot_during_a_long_cleanup_saves_the_rest_and_says_so() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    sb.snap(&r);
    write(r.join("a.txt"), "two\n");
    let cleanup = hold(&sb, true);
    let started = Instant::now();
    let (out, s) = sb.snap_output(&r, &[]);
    assert!(started.elapsed() < Duration::from_secs(20));
    assert!(
        out.contains("ignored files were not saved: a cleanup was running"),
        "{out}"
    );
    assert_eq!(sb.blob(&r, &s, "a.txt"), "two");
    drop(cleanup);
    // The next one makes up for it even though nothing else changed.
    let (out, _) = sb.snap_output(&r, &[]);
    assert!(out.contains("ignored files: 1 saved"), "{out}");
}

/// Snapshots, cleanups and changes to the ignored file all at once: afterwards every snapshot
/// that is left must still have its files.
#[test]
fn snapshots_and_cleanups_at_the_same_time_lose_nothing() {
    let sb = Sandbox::new();
    let main = repo(&sb);
    let mut trees = vec![main.clone()];
    for name in ["w1", "w2", "w3"] {
        let wt = sb.root.join(name);
        sb.git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
        trees.push(wt);
    }
    // Something for cleanup to remove while the snapshots run.
    for i in 0..12 {
        write(main.join(".env"), &format!("KEY=v{}\n", i % 4));
        old_snap(&sb, &main, (40 + i) * DAY);
    }
    std::thread::scope(|scope| {
        for wt in &trees {
            let sb = &sb;
            scope.spawn(move || {
                for i in 0..12 {
                    // The same few contents over and over, so files are reused and released.
                    write(wt.join(".env"), &format!("KEY=v{}\n", i % 4));
                    write(wt.join("a.txt"), &format!("{i}\n"));
                    sb.wtg_ok(wt, &["snap", "--force"]);
                }
            });
        }
        let (sb, main) = (&sb, &main);
        scope.spawn(move || {
            for _ in 0..15 {
                sb.wtg_ok(main, &["gc"]);
            }
        });
    });
    sb.wtg_ok(&main, &["gc"]);
    let mut checked = 0;
    for commit in sb
        .git(
            &main,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/agent-backup",
            ],
        )
        .lines()
    {
        let message = sb.message(&main, commit);
        assert!(!message.contains("were not saved"), "{message}");
        let id = message
            .lines()
            .find_map(|l| l.strip_prefix("Vault: "))
            .unwrap_or_else(|| panic!("{message}"));
        let list = read(state(&sb).join("vault/manifests").join(id));
        for line in list.lines().filter(|l| l.starts_with("f\t")) {
            let object = line.split('\t').nth(3).unwrap();
            let file = state(&sb)
                .join("vault/objects")
                .join(&object[..2])
                .join(&object[2..]);
            assert!(file.is_file(), "{commit} lost {line}");
            checked += 1;
        }
    }
    assert!(checked >= 48, "{checked}");
}

#[test]
fn a_repository_without_snapshots_is_fine() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    for args in [&["gc", "--dry-run"][..], &["gc"]] {
        let out = sb.wtg_ok(&r, args);
        assert!(out.contains("0 snapshot(s)"), "{out}");
    }
    let bad = sb.wtg(&r, &["gc", "--dry-rum"]);
    assert!(!bad.ok, "a mistyped --dry-run must not clean up");
    assert!(bad.stderr.contains("unexpected argument"));
}

/// An age that puts a snapshot `minute` minutes into an hour `days` days ago, so that two of
/// them are in the same hour whenever the test runs.
fn within_the_hour(days: u64, minute: u64) -> u64 {
    let now = now_secs();
    now - ((now - days * DAY) / 3600 * 3600 + minute * 60)
}

/// The case the week of extra time is for. Without it the hour keeps its last snapshot, which
/// is the empty one from after the reset.
#[test]
fn work_thrown_away_by_a_reset_can_still_be_restored_days_later() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join("a.txt"), "hours of work\n");
    write(r.join("new.txt"), "a new file\n");
    let work = old_snap(&sb, &r, within_the_hour(3, 10));
    sb.git(&r, &["reset", "-q", "--hard"]);
    sb.git(&r, &["clean", "-q", "-fd"]);
    let empty = old_snap(&sb, &r, within_the_hour(3, 20));
    // For comparison: in this hour nothing was lost, so only its last snapshot stays.
    write(r.join("a.txt"), "draft\n");
    let draft = old_snap(&sb, &r, within_the_hour(2, 10));
    write(r.join("a.txt"), "better draft\n");
    let better = old_snap(&sb, &r, within_the_hour(2, 20));
    twenty_recent(&sb, &r);

    sb.wtg_ok(&r, &["gc"]);
    let left = [&work, &empty, &draft, &better].map(|s| exists(&sb, &r, s));
    assert_eq!(left, [true, true, false, true]);

    let back = sb.root.join("back");
    let id = format!("s_{}", &work[..7]);
    sb.wtg_ok(&r, &["restore", &id, "--to", back.to_str().unwrap()]);
    assert_eq!(read(back.join("a.txt")), "hours of work\n");
    assert_eq!(read(back.join("new.txt")), "a new file\n");
}

#[test]
fn a_snapshot_the_hook_took_before_a_command_stays_for_a_week() {
    use std::io::Write;
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join("a.txt"), "before the command\n");
    let input = format!(
        r#"{{"hook_event_name":"PreToolUse","session_id":"s","cwd":"{}","tool_name":"Bash","tool_input":{{"command":"git reset --hard"}}}}"#,
        r.display()
    );
    let mut hook = sb
        .wtg_cmd(&r)
        .args(["hook", "claude"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let taken = sb.git(
        &r,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/agent-backup",
        ],
    );
    let taken = backdate(&sb, &r, &taken, within_the_hour(3, 10));
    // As many changed files as before, so only the trigger tells that something was at stake.
    write(r.join("a.txt"), "after it\n");
    old_snap(&sb, &r, within_the_hour(3, 20));
    twenty_recent(&sb, &r);
    sb.wtg_ok(&r, &["gc"]);
    assert!(exists(&sb, &r, &taken));
}

/// Killed after the refs are gone and before the vault is swept.
#[test]
fn a_cleanup_that_is_killed_halfway_harms_nothing() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=old\n");
    let old = old_snap(&sb, &r, 40 * DAY);
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);
    let path = git_that(&sb, "update-ref", "\"$GIT\" \"$@\"; kill -9 $PPID; exit 1");
    let out = run(sb.wtg_cmd(&r).arg("gc").env("PATH", path));
    assert!(!out.ok);
    assert!(!exists(&sb, &r, &old), "it got as far as the refs");
    assert_eq!(stored(&sb), ["KEY=current\n", "KEY=old\n"]);

    // The next one is not held up by it. What was left over goes after its thirty days.
    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(out.contains("belong to no snapshot"), "{out}");
    let dir = state(&sb).join("vault/manifests");
    for name in manifests(&sb) {
        File::options()
            .append(true)
            .open(dir.join(name))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(31 * DAY))
            .unwrap();
    }
    sb.wtg_ok(&r, &["gc"]);
    assert_eq!(
        stored(&sb),
        ["KEY=current\n"],
        "one in use has no age limit"
    );
    assert_eq!(manifests(&sb).len(), 1);
}

/// `git gc` moves refs into one packed file, and people run commands in any worktree.
#[test]
fn it_works_from_a_linked_worktree_and_on_packed_refs() {
    let sb = Sandbox::new();
    let main = repo(&sb);
    let old = old_snap(&sb, &main, 40 * DAY);
    twenty_recent(&sb, &main);
    let wt = sb.root.join("fox");
    sb.git(&main, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    sb.git(&main, &["pack-refs", "--all"]);
    fs::create_dir(wt.join("sub")).unwrap();

    let out = sb.wtg_ok(&wt.join("sub"), &["gc"]);
    assert!(out.contains("removed 1 snapshot(s), kept 20"), "{out}");
    assert!(!exists(&sb, &main, &old));
}

#[test]
fn it_works_in_a_sha256_repository() {
    let sb = Sandbox::new();
    let r = sb.root.join("r");
    fs::create_dir(&r).unwrap();
    sb.git(&r, &["init", "-q", "-b", "main", "--object-format=sha256"]);
    write(r.join(".gitignore"), ".env\n");
    sb.commit_all(&r, "base");
    write(r.join(".env"), "KEY=old\n");
    let old = old_snap(&sb, &r, 40 * DAY);
    assert_eq!(old.len(), 64);
    write(r.join(".env"), "KEY=current\n");
    twenty_recent(&sb, &r);
    sb.wtg_ok(&r, &["gc"]);
    assert!(!exists(&sb, &r, &old));
    assert_eq!(stored(&sb), ["KEY=current\n"]);
}

#[test]
fn files_in_the_vault_that_it_did_not_make_are_left_alone() {
    let sb = Sandbox::new();
    let r = repo(&sb);
    write(r.join(".env"), "KEY=a\n");
    sb.snap(&r);
    let vault = state(&sb).join("vault");
    let strange = [
        "notes.txt",
        "manifests/notes.txt",
        "objects/notes.txt",
        "objects/ab/notes.txt",
        "objects/longer/0123456789abcdef0123456789abcdef01234567",
    ];
    for name in strange {
        write(vault.join(name), "mine\n");
        // Old enough to go, if it were taken for something of wt-guard's.
        File::options()
            .append(true)
            .open(vault.join(name))
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(90 * DAY))
            .unwrap();
    }
    let out = sb.wtg_ok(&r, &["gc"]);
    assert!(!out.contains("cannot be read"), "{out}");
    for name in strange {
        assert_eq!(read(vault.join(name)), "mine\n", "{name}");
    }
}
