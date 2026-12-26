//! Snapshot behaviour. Most tests are ports of the M0 experiments (`experiments/m0`); the
//! experiment each one comes from is named in its comment.

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A repository with one of everything a snapshot has to capture or leave alone.
fn dirty_repo(sb: &Sandbox) -> PathBuf {
    let r = sb.repo("r");
    write(r.join("a.txt"), "a1\n");
    write(r.join("b.txt"), "b1\n");
    write(r.join("c.txt"), "c1\n");
    write(r.join(".gitignore"), ".env\nnode_modules/\n");
    write(r.join("run.sh"), "#!/bin/sh\necho hi\n");
    chmod(r.join("run.sh"), 0o755);
    sb.commit_all(&r, "init");

    write(r.join("a.txt"), "a2\n"); // unstaged edit
    write(r.join("b.txt"), "b2\n"); // staged as b2 ...
    sb.git(&r, &["add", "b.txt"]);
    write(r.join("b.txt"), "b3\n"); // ... then edited again
    fs::remove_file(r.join("c.txt")).unwrap(); // unstaged delete
    write(r.join("u.txt"), "u\n"); // untracked
    write(r.join("sub/new.txt"), "deep\n");
    write(r.join(".env"), "SECRET=1\n"); // ignored
    symlink("a.txt", r.join("link")).unwrap();
    r
}

fn simple_repo(sb: &Sandbox) -> PathBuf {
    let r = sb.repo("r");
    write(r.join("f.txt"), "line\n");
    sb.commit_all(&r, "base");
    r
}

// E1
#[test]
fn snapshot_leaves_the_index_and_working_tree_alone() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let index = r.join(".git/index");
    let bytes = fs::read(&index).unwrap();
    let mtime = fs::metadata(&index).unwrap().modified().unwrap();
    let status = sb.status(&r);
    let git_dir = names(&r.join(".git"));
    let files = tree(&r);

    sb.snap(&r);

    assert_eq!(fs::read(&index).unwrap(), bytes, "index bytes changed");
    assert_eq!(
        fs::metadata(&index).unwrap().modified().unwrap(),
        mtime,
        "index mtime changed"
    );
    assert_eq!(sb.status(&r), status);
    assert_eq!(
        names(&r.join(".git")),
        git_dir,
        "something new at the top of .git"
    );
    assert_eq!(tree(&r), files);
    assert_eq!(sb.git(&r, &["stash", "list"]), "");
}

// E1
#[test]
fn snapshot_captures_tracked_changes_staged_state_and_untracked_files() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let head = sb.git(&r, &["rev-parse", "HEAD"]);
    let s = sb.snap(&r);
    let index = sb.git(&r, &["rev-parse", &format!("{s}^2")]);

    assert_eq!(sb.blob(&r, &s, "u.txt"), "u");
    assert_eq!(sb.blob(&r, &s, "sub/new.txt"), "deep");
    assert_eq!(sb.blob(&r, &s, "a.txt"), "a2");
    assert_eq!(
        sb.blob(&r, &s, "b.txt"),
        "b3",
        "the working tree version belongs in the snapshot"
    );
    assert_eq!(
        sb.blob(&r, &index, "b.txt"),
        "b2",
        "the staged version belongs in the index commit"
    );
    assert!(!sb.has(&r, &s, "c.txt"), "a deleted file must be absent");
    assert!(
        !sb.has(&r, &s, ".env"),
        "ignored files do not go into git objects"
    );
    assert!(sb.git(&r, &["ls-tree", &s, "link"]).starts_with("120000"));
    assert!(sb.git(&r, &["ls-tree", &s, "run.sh"]).starts_with("100755"));
    // Same parent layout as a stash commit, which is what lets plain git restore it.
    assert_eq!(
        sb.git(&r, &["rev-list", "--parents", "-n1", &s]),
        format!("{s} {head} {index}")
    );

    let message = sb.message(&r, &s);
    for expected in [
        format!("Worktree: {}", r.display()),
        "Branch: main".to_string(),
        format!("Head: {head}"),
        "Index-State: clean".to_string(),
        "Trigger: manual".to_string(),
        "Changed: 6".to_string(),
    ] {
        assert!(
            message.contains(&expected),
            "missing '{expected}' in:\n{message}"
        );
    }
    assert!(!message.contains("\nSession: "), "{message}");

    // Taken inside a sweepup session, it says which one.
    let mut cmd = sb.wtg_cmd(&r);
    let out = run(cmd.args(["snap", "--force"]).env("SWEEPUP_SESSION", "su_1"));
    assert!(out.ok, "{}", out.stderr);
    let all = ["for-each-ref", "--format=%(contents)", "refs/agent-backup"];
    assert!(sb.git(&r, &all).contains("\nSession: su_1\n"));
}

// E9a: the bug in the spec's `cp index`.
#[test]
fn same_size_edit_in_the_same_second_as_staging_is_captured() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("b.txt"), "b1\n");
    sb.commit_all(&r, "base");
    loop {
        let second = now_secs();
        write(r.join("b.txt"), "b2\n");
        sb.git(&r, &["add", "b.txt"]);
        write(r.join("b.txt"), "b3\n");
        if now_secs() == second {
            break;
        }
    }
    // The snapshot happens in a later second, as it would in real use.
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(sb.status(&r), "MM b.txt");
    let s = sb.snap(&r);
    assert_eq!(sb.blob(&r, &s, "b.txt"), "b3");
}

#[test]
fn rapid_same_size_edits_are_captured_with_a_kept_shadow_index() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("x.txt"), "v0\n");
    sb.commit_all(&r, "base");
    sb.snap(&r);
    assert!(
        files_under(&sb.root.join("state"))
            .iter()
            .any(|f| f.ends_with(".index")),
        "the shadow index should persist between snapshots"
    );
    for i in 1..=6 {
        write(r.join("x.txt"), &format!("v{i}\n"));
        let s = sb.snap(&r);
        assert_eq!(sb.blob(&r, &s, "x.txt"), format!("v{i}"));
    }
}

// E9b
#[test]
fn local_edits_to_flagged_files_are_captured() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("config.yml"), "default\n");
    write(r.join("other.yml"), "default\n");
    sb.commit_all(&r, "base");
    sb.git(&r, &["update-index", "--skip-worktree", "config.yml"]);
    write(r.join("config.yml"), "my local settings\n");
    sb.git(&r, &["update-index", "--assume-unchanged", "other.yml"]);
    write(r.join("other.yml"), "my other settings\n");
    assert_eq!(sb.status(&r), "", "git itself reports a clean tree");
    let flags = sb.git(&r, &["ls-files", "-v"]);

    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "config.yml"), "my local settings");
    assert_eq!(sb.blob(&r, &s, "other.yml"), "my other settings");
    assert_eq!(
        sb.git(&r, &["ls-files", "-v"]),
        flags,
        "flags in the real index must stay"
    );
}

// E3b, E3c: a nested repository must not stop the snapshot.
#[test]
fn nested_repositories_are_skipped_and_reported() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join("top.txt"), "top\n");
    // No commits: `git add -A` would fail for the whole worktree.
    sb.git(&r, &["init", "-q", "scratch"]);
    write(r.join("scratch/f.txt"), "x\n");
    // With commits: `git add -A` would record a commit id and none of the files.
    sb.git(&r, &["init", "-q", "-b", "main", "vendor/inner"]);
    write(r.join("vendor/inner/d.txt"), "d\n");
    sb.commit_all(&r.join("vendor/inner"), "inner");

    let (out, s) = sb.snap_output(&r, &[]);
    assert!(out.contains("not captured: nested repo: scratch/"), "{out}");
    assert!(
        out.contains("not captured: nested repo: vendor/inner/"),
        "{out}"
    );
    assert_eq!(sb.blob(&r, &s, "top.txt"), "top");
    assert_eq!(sb.git(&r, &["ls-tree", &s, "scratch", "vendor/inner"]), "");
    let message = sb.message(&r, &s);
    assert!(message.contains("Skipped: 2"), "{message}");
    assert!(message.contains("  nested repo: scratch/"), "{message}");
}

// E3a
#[test]
fn snapshot_in_the_middle_of_a_conflicted_merge() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    sb.git(&r, &["checkout", "-q", "-b", "other"]);
    write(r.join("f.txt"), "other\n");
    sb.commit_all(&r, "other");
    sb.git(&r, &["checkout", "-q", "main"]);
    write(r.join("f.txt"), "main\n");
    sb.commit_all(&r, "main");
    assert!(
        !sb.git_ok(&r, &["merge", "other"]),
        "the merge should conflict"
    );
    let index = fs::read(r.join(".git/index")).unwrap();
    let merge_head = sb.git(&r, &["rev-parse", "MERGE_HEAD"]);

    let s = sb.snap(&r);

    assert!(
        sb.blob(&r, &s, "f.txt").contains("<<<<<<<"),
        "conflict markers are the content to keep"
    );
    assert_eq!(
        fs::read(r.join(".git/index")).unwrap(),
        index,
        "conflict entries must stay in the real index"
    );
    let message = sb.message(&r, &s);
    assert!(message.contains("Index-State: unmerged"), "{message}");
    assert!(message.contains("In-Progress: merge"), "{message}");
    // The other side of the merge stays reachable even if its branch is deleted ...
    assert!(sb.git_ok(&r, &["merge-base", "--is-ancestor", &merge_head, &s]));
    // ... but through the index commit: a third parent would read as untracked files to `git stash`.
    assert_eq!(
        sb.git(&r, &["rev-list", "--parents", "-n1", &s])
            .split(' ')
            .count(),
        3
    );
    let index_commit = sb.git(&r, &["rev-parse", &format!("{s}^2")]);
    assert!(sb.message(&r, &index_commit).contains("Unmerged entries"));
}

// E3h
#[test]
fn snapshot_before_the_first_commit() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("first.txt"), "first\n");
    let s = sb.snap(&r);
    assert_eq!(sb.blob(&r, &s, "first.txt"), "first");
    assert!(sb.message(&r, &s).contains("Head: none"));
}

// E3e, and the reason for forcing core.splitIndex=false.
#[test]
fn split_index_repositories_get_no_new_shared_index_files() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    for i in 0..30 {
        write(r.join(format!("s{i}.txt")), &format!("{i}\n"));
    }
    sb.commit_all(&r, "base");
    sb.git(&r, &["config", "core.splitIndex", "true"]);
    sb.git(&r, &["update-index", "--split-index"]);
    write(r.join("s1.txt"), "changed\n");
    sb.git(&r, &["add", "s1.txt"]);
    // Enough new files that git would rewrite the shared index if it were allowed to.
    for i in 0..40 {
        write(r.join(format!("new{i}.txt")), &format!("n{i}\n"));
    }
    let shared = |r: &Path| -> Vec<String> {
        names(&r.join(".git"))
            .into_iter()
            .filter(|n| n.starts_with("sharedindex"))
            .collect()
    };
    let before = shared(&r);
    assert!(!before.is_empty(), "the fixture should have a shared index");
    let index = fs::read(r.join(".git/index")).unwrap();

    let s = sb.snap(&r);
    write(r.join("s2.txt"), "changed too\n");
    sb.snap(&r);

    assert_eq!(shared(&r), before);
    assert_eq!(fs::read(r.join(".git/index")).unwrap(), index);
    assert_eq!(sb.blob(&r, &s, "new7.txt"), "n7");
    assert!(
        sb.git_ok(&r, &["status"]),
        "the repository must still be readable"
    );
}

// E3i
#[test]
fn sparse_checkout_does_not_record_excluded_files_as_deleted() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("in/a.txt"), "a\n");
    write(r.join("out/b.txt"), "b\n");
    sb.commit_all(&r, "base");
    sb.git(&r, &["sparse-checkout", "set", "--cone", "in"]);
    assert!(!r.join("out/b.txt").exists());
    write(r.join("in/a.txt"), "a2\n");

    let s = sb.snap(&r);

    assert!(sb.has(&r, &s, "out/b.txt"));
    assert_eq!(sb.blob(&r, &s, "in/a.txt"), "a2");
    let kept: Vec<String> = files_under(&sb.root.join("state"))
        .into_iter()
        .filter(|f| f.ends_with(".index"))
        .collect();
    assert!(
        kept.is_empty(),
        "no shadow index is kept for a sparse checkout: {kept:?}"
    );
}

// E11
#[test]
fn large_untracked_files_are_skipped_until_they_are_staged() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    fs::write(r.join("big.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
    write(r.join("small.txt"), "small\n");

    let (out, s) = sb.snap_output(&r, &["--max-file-mb", "1"]);
    assert!(
        out.contains("not captured: large file: big.bin (2097152 bytes)"),
        "{out}"
    );
    assert!(!sb.has(&r, &s, "big.bin"));
    assert_eq!(sb.blob(&r, &s, "small.txt"), "small");

    // Once the user stages it, it is their decision to track it, and it is captured.
    sb.git(&r, &["add", "big.bin"]);
    let s = sb.snap_with(&r, &["--max-file-mb", "1"]);
    assert!(sb.has(&r, &s, "big.bin"));
    assert!(sb.message(&r, &s).contains("Skipped: 0"));
}

#[test]
fn edits_to_a_force_added_ignored_file_are_captured() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join(".gitignore"), "secret.cfg\n");
    sb.commit_all(&r, "ignore");
    sb.snap(&r); // the shadow index exists before the file is staged
    write(r.join("secret.cfg"), "v1\n");
    sb.git(&r, &["add", "-f", "secret.cfg"]);
    write(r.join("secret.cfg"), "v2 edited after staging\n");

    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "secret.cfg"), "v2 edited after staging");
    assert_eq!(sb.blob(&r, &format!("{s}^2"), "secret.cfg"), "v1");
}

#[test]
fn unreadable_files_are_reported_and_do_not_stop_the_snapshot() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join("tracked.txt"), "t1\n");
    sb.commit_all(&r, "more");
    write(r.join("f.txt"), "edited\n");
    write(r.join("tracked.txt"), "t2\n");
    write(r.join("locked.txt"), "no access\n");
    write(r.join("open.txt"), "open\n");
    chmod(r.join("tracked.txt"), 0o000);
    chmod(r.join("locked.txt"), 0o000);
    if fs::read(r.join("locked.txt")).is_ok() {
        return; // running as root: nothing is unreadable
    }

    let run = sb.wtg(&r, &["snap"]);
    chmod(r.join("tracked.txt"), 0o644);
    chmod(r.join("locked.txt"), 0o644);

    assert!(run.ok, "{}", run.stderr);
    assert!(
        run.stdout.contains("not captured: unreadable: locked.txt"),
        "{}",
        run.stdout
    );
    assert!(
        run.stdout.contains("some tracked files could not be read"),
        "{}",
        run.stdout
    );
    let s = sb.git(
        &r,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/agent-backup",
        ],
    );
    assert_eq!(sb.blob(&r, &s, "f.txt"), "edited");
    assert_eq!(sb.blob(&r, &s, "open.txt"), "open");
}

#[test]
fn special_files_do_not_break_the_snapshot() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    let made = std::process::Command::new("mkfifo")
        .arg(r.join("pipe"))
        .status();
    if !made.is_ok_and(|s| s.success()) {
        return;
    }
    write(r.join("u.txt"), "u\n");
    let s = sb.snap(&r);
    assert_eq!(sb.blob(&r, &s, "u.txt"), "u");
    assert!(!sb.has(&r, &s, "pipe"));
}

// E2c: the bug in the spec's dedupe rule.
#[test]
fn unchanged_worktree_is_not_snapshotted_twice_but_a_new_commit_is() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join("w.txt"), "work\n");
    sb.git(&r, &["add", "-A"]);
    sb.snap(&r);
    assert!(sb.wtg_ok(&r, &["snap"]).starts_with("unchanged since s_"));
    assert_eq!(sb.snapshot_count(&r), 1);

    // Committing what is already staged changes neither the working tree nor the index
    // tree. Only HEAD moves, and the new commit still needs an anchor.
    let commit = sb.commit_all(&r, "agent commits its work");
    let s = sb.snap(&r);
    assert_eq!(sb.snapshot_count(&r), 2);
    assert!(sb.git_ok(&r, &["merge-base", "--is-ancestor", &commit, &s]));

    // `--force` takes one anyway.
    std::thread::sleep(Duration::from_millis(1100));
    sb.snap_with(&r, &["--force"]);
    assert_eq!(sb.snapshot_count(&r), 3);
    // Forcing again at once gives the very same commit when it lands in the same second.
    // That is reported as unchanged, never as an error.
    let out = sb.wtg_ok(&r, &["snap", "--force"]);
    assert!(
        out.starts_with("unchanged since s_") || out.starts_with("snapshot s_"),
        "{out}"
    );
}

#[test]
fn later_snapshots_follow_deletions_and_reverts() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join("temp.txt"), "temp\n");
    write(r.join("f.txt"), "edited\n");
    let first = sb.snap(&r);
    assert!(sb.has(&r, &first, "temp.txt"));

    fs::remove_file(r.join("temp.txt")).unwrap();
    write(r.join("f.txt"), "line\n");
    let second = sb.snap(&r);
    assert!(!sb.has(&r, &second, "temp.txt"));
    assert_eq!(sb.blob(&r, &second, "f.txt"), "line");
    assert!(sb.message(&r, &second).contains("Changed: 0"));
}

#[test]
fn the_users_hooks_do_not_run() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let log = sb.root.join("hooks.log");
    for hook in [
        "post-index-change",
        "reference-transaction",
        "post-checkout",
    ] {
        let path = r.join(".git/hooks").join(hook);
        write_program(
            &path,
            format!("#!/bin/sh\necho {hook} >>'{}'\n", log.display()).as_bytes(),
        );
    }
    sb.snap(&r);
    assert!(!log.exists(), "hooks ran: {}", read(&log));
}

#[test]
fn signing_and_identity_settings_do_not_break_the_snapshot() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    // Any attempt to sign fails, and git may not guess an identity.
    sb.global_config("commit.gpgSign", "true");
    sb.global_config("gpg.program", "false");
    sb.global_config("user.useConfigOnly", "true");
    let s = sb.snap(&r);
    assert_eq!(
        sb.git(&r, &["show", "-s", "--format=%an <%ae>", &s]),
        "wt-guard <wt-guard@localhost>"
    );
}

#[test]
fn inherited_git_variables_cannot_redirect_the_snapshot() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    let other = sb.repo("other");
    write(other.join("o.txt"), "o\n");
    sb.commit_all(&other, "other");
    let other_index = fs::read(other.join(".git/index")).unwrap();

    // What a hook started from inside another repository's git command would inherit.
    let out = run(sb
        .wtg_cmd(&r)
        .arg("snap")
        .env("GIT_DIR", other.join(".git"))
        .env("GIT_WORK_TREE", &other)
        .env("GIT_INDEX_FILE", other.join(".git/index")));

    assert!(out.ok, "{}", out.stderr);
    assert_eq!(sb.snapshot_count(&r), 1);
    assert_eq!(sb.snapshot_count(&other), 0);
    assert_eq!(fs::read(other.join(".git/index")).unwrap(), other_index);
}

#[test]
fn worktrees_with_the_same_name_get_separate_snapshot_lines() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    let one = sb.root.join("x/fox");
    let two = sb.root.join("y/fox");
    sb.git(
        &r,
        &["worktree", "add", "-q", "-b", "one", one.to_str().unwrap()],
    );
    sb.git(
        &r,
        &["worktree", "add", "-q", "-b", "two", two.to_str().unwrap()],
    );
    write(one.join("n.txt"), "one\n");
    write(two.join("n.txt"), "two\n");
    // A path argument works from anywhere, including a subdirectory of the worktree.
    fs::create_dir_all(one.join("deep")).unwrap();
    sb.wtg_ok(&sb.root, &["snap", one.join("deep").to_str().unwrap()]);
    sb.snap(&two);

    let refs = sb.git(
        &r,
        &["for-each-ref", "--format=%(refname)", "refs/agent-backup"],
    );
    let slugs: std::collections::BTreeSet<&str> = refs
        .lines()
        .filter_map(|l| l.strip_prefix("refs/agent-backup/")?.split('/').next())
        .collect();
    assert_eq!(slugs.len(), 2, "{refs}");
    assert!(slugs.iter().all(|s| s.starts_with("fox-")), "{refs}");
}

#[test]
fn a_second_snapshot_of_the_same_worktree_steps_aside() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    sb.snap(&r);
    let state = sb.root.join("state");
    let lock = files_under(&state)
        .into_iter()
        .find(|f| f.ends_with(".lock"))
        .expect("a lock file");
    let held = fs::OpenOptions::new()
        .write(true)
        .open(state.join(lock))
        .unwrap();
    held.lock().unwrap();

    write(r.join("f.txt"), "edited while locked\n");
    let out = sb.wtg_ok(&r, &["snap"]);

    assert!(out.starts_with("skipped: another snapshot"), "{out}");
    assert_eq!(sb.snapshot_count(&r), 1);
    // Closing is not enough: a program another test is starting may hold a copy of the file.
    held.unlock().unwrap();
    sb.snap(&r);
    assert_eq!(sb.snapshot_count(&r), 2);
}

#[test]
fn outside_a_repository_is_an_error_not_a_crash() {
    let sb = Sandbox::new();
    let run = sb.wtg(&sb.root, &["snap"]);
    assert!(!run.ok);
    assert!(
        run.stderr.contains("not inside a git worktree"),
        "{}",
        run.stderr
    );
}

// Found by a probe: `git update-index` leaves such a path out and still exits zero.
#[test]
fn a_path_git_refuses_is_reported_and_the_rest_is_saved() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    symlink("f.txt", r.join(".gitmodules")).unwrap();
    write(r.join("u.txt"), "u\n");
    write(r.join("v.txt"), "v\n");

    let (out, s) = sb.snap_output(&r, &[]);

    assert!(
        out.contains("not captured: refused by git: .gitmodules"),
        "{out}"
    );
    assert_eq!(sb.blob(&r, &s, "u.txt"), "u");
    assert_eq!(sb.blob(&r, &s, "v.txt"), "v");
    assert!(!sb.has(&r, &s, ".gitmodules"));
    assert!(sb.message(&r, &s).contains("Skipped: 1"));
    // Reported the same way every time, so it does not cause a new snapshot each run.
    assert!(sb.wtg_ok(&r, &["snap"]).starts_with("unchanged since s_"));
}

#[test]
fn a_damaged_shadow_index_is_rebuilt() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    write(r.join("u.txt"), "u1\n");
    sb.snap(&r);
    let state = sb.root.join("state");
    let shadow = files_under(&state)
        .into_iter()
        .find(|f| f.ends_with(".index"))
        .expect("a shadow index");
    // Looks like an index to a quick check, and is not one.
    fs::write(state.join(&shadow), b"DIRC and then nothing git can read").unwrap();

    write(r.join("f.txt"), "edited\n");
    write(r.join("u.txt"), "u2\n");
    write(r.join("new.txt"), "new\n");
    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "f.txt"), "edited");
    assert_eq!(sb.blob(&r, &s, "u.txt"), "u2");
    assert_eq!(sb.blob(&r, &s, "new.txt"), "new");
    // And the rebuilt shadow works for the snapshot after that.
    write(r.join("u.txt"), "u3\n");
    let s = sb.snap(&r);
    assert_eq!(sb.blob(&r, &s, "u.txt"), "u3");
}

#[test]
fn the_branch_is_recorded_whatever_state_head_is_in() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("f.txt"), "line\n");
    // Before the first commit the branch already has its name.
    let s = sb.snap(&r);
    let message = sb.message(&r, &s);
    assert!(
        message.contains("Branch: main\n") && message.contains("Head: none\n"),
        "{message}"
    );

    let head = sb.commit_all(&r, "base");
    sb.git(&r, &["checkout", "-q", "-b", "feature/deep/name"]);
    // A tag and a file with the branch's name must not confuse the lookup.
    sb.git(&r, &["tag", "main"]);
    write(r.join("HEAD"), "a file called HEAD\n");
    let s = sb.snap(&r);
    let message = sb.message(&r, &s);
    assert!(message.contains("Branch: feature/deep/name\n"), "{message}");
    assert!(message.contains(&format!("Head: {head}\n")), "{message}");

    sb.git(&r, &["checkout", "-q", "--detach"]);
    let s = sb.snap(&r);
    let message = sb.message(&r, &s);
    assert!(message.contains("Branch: (detached)\n"), "{message}");
    assert!(message.contains(&format!("Head: {head}\n")), "{message}");
}

#[test]
fn a_disabled_sparse_checkout_keeps_its_shadow_index() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("in/a.txt"), "a\n");
    write(r.join("out/b.txt"), "b\n");
    sb.commit_all(&r, "base");
    sb.git(&r, &["sparse-checkout", "set", "--cone", "in"]);
    sb.git(&r, &["sparse-checkout", "disable"]);
    assert!(r.join("out/b.txt").exists());
    assert!(
        r.join(".git/info/sparse-checkout").exists(),
        "the fixture relies on git leaving the pattern file behind"
    );
    write(r.join("out/b.txt"), "b2\n");

    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "out/b.txt"), "b2");
    assert!(
        files_under(&sb.root.join("state"))
            .iter()
            .any(|f| f.ends_with(".index")),
        "sparse checkout is off, so the shadow index is kept"
    );
}

#[test]
fn files_and_directories_that_trade_places_are_captured() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("was_file"), "file\n");
    write(r.join("was_dir/inner.txt"), "inner\n");
    write(r.join("stays.txt"), "stays\n");
    sb.commit_all(&r, "base");
    sb.snap_with(&r, &["--force"]);

    fs::remove_file(r.join("was_file")).unwrap();
    write(r.join("was_file/now_inside.txt"), "inside\n");
    fs::remove_dir_all(r.join("was_dir")).unwrap();
    write(r.join("was_dir"), "now a file\n");

    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "was_file/now_inside.txt"), "inside");
    assert_eq!(sb.blob(&r, &s, "was_dir"), "now a file");
    assert!(!sb.has(&r, &s, "was_dir/inner.txt"));
    assert_eq!(sb.blob(&r, &s, "stays.txt"), "stays");

    let back = sb.root.join("back");
    sb.wtg_ok(
        &r,
        &[
            "restore",
            &format!("s_{}", &s[..7]),
            "--to",
            back.to_str().unwrap(),
        ],
    );
    assert_eq!(tree(&back), tree(&r));
}

#[test]
fn many_new_files_go_in_together() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    for i in 0..1500 {
        write(
            r.join(format!("gen/d{}/f{i}.txt", i % 7)),
            &format!("{i}\n"),
        );
    }
    let s = sb.snap(&r);
    let listed = sb.git(&r, &["ls-tree", "-r", "--name-only", &s]);
    assert_eq!(
        listed.lines().filter(|l| l.starts_with("gen/")).count(),
        1500
    );
    assert_eq!(sb.blob(&r, &s, "gen/d3/f1494.txt"), "1494");
    assert!(sb.message(&r, &s).contains("Changed: 1500"));
}

#[test]
fn the_state_directory_holds_only_what_is_documented() {
    let sb = Sandbox::new();
    let r = dirty_repo(&sb);
    sb.snap(&r);
    write(r.join("a.txt"), "a3\n");
    sb.snap(&r);

    let state = sb.root.join("state");
    for file in files_under(&state) {
        let in_repo = |dir: &str, end: &str| {
            file.starts_with("wt-guard/repos/") && file.contains(dir) && file.ends_with(end)
        };
        // Copies on their way into the vault live in `vault/tmp/` and must be gone by now.
        let expected = file == "wt-guard/git-program"
            || in_repo("", "/repository")
            || in_repo("/lock/", ".lock")
            || in_repo("/shadow/", ".index")
            || in_repo("/vault/objects/", "")
            || in_repo("/vault/manifests/", "")
            || in_repo("/vault/cache/", "");
        assert!(expected, "unexpected file in the state directory: {file}");
    }
}

#[test]
fn something_newly_left_out_is_worth_a_new_snapshot() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    sb.snap_with(&r, &["--force"]);
    assert!(sb.wtg_ok(&r, &["snap"]).starts_with("unchanged since s_"));

    // The saved files are the same as before. What changed is the list of what is not saved.
    sb.git(&r, &["init", "-q", "scratch"]);
    write(r.join("scratch/notes.txt"), "not in any snapshot\n");
    let (out, s) = sb.snap_output(&r, &[]);

    assert!(out.contains("not captured: nested repo: scratch/"), "{out}");
    assert_eq!(
        sb.git(&r, &["rev-parse", &format!("{s}^{{tree}}")]),
        sb.git(&r, &["rev-parse", "HEAD^{tree}"])
    );
    assert_eq!(sb.snapshot_count(&r), 2);
}

// Found while profiling: commit times are whole seconds, and "the latest snapshot" was
// picked at random among those of one second.
#[test]
fn snapshots_taken_within_one_second_keep_their_order() {
    let sb = Sandbox::new();
    let r = simple_repo(&sb);
    let mut ids = Vec::new();
    for i in 0..8 {
        write(r.join("f.txt"), &format!("version {i}\n"));
        ids.push(format!("s_{}", &sb.snap(&r)[..7]));
    }

    // Nothing changed since the eighth, and it is the eighth that is named.
    let out = sb.wtg_ok(&r, &["snap"]);
    assert_eq!(out.trim(), format!("unchanged since {}", ids[7]));
    assert_eq!(sb.snapshot_count(&r), 8);

    let listed: Vec<String> = sb
        .wtg_ok(&r, &["ls"])
        .lines()
        .skip(1)
        .filter_map(|line| line.split_whitespace().next().map(str::to_string))
        .collect();
    ids.reverse();
    assert_eq!(listed, ids, "newest first");

    // Forcing twice in a row without a change does not leave two names for one snapshot.
    sb.wtg_ok(&r, &["snap", "--force"]);
    sb.wtg_ok(&r, &["snap", "--force"]);
    let commits = sb.git(
        &r,
        &[
            "for-each-ref",
            "--format=%(objectname)",
            "refs/agent-backup",
        ],
    );
    let mut unique: Vec<&str> = commits.lines().collect();
    let total = unique.len();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), total, "two refs point at the same commit");
}
