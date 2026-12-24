//! Restore, listing and the deleter matrix: for every way a worktree can lose its content,
//! a snapshot taken beforehand brings it back.

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

struct Fixture {
    main: PathBuf,
    wt: PathBuf,
    /// Tip of the worktree's branch: a commit that exists nowhere else.
    tip: String,
}

/// A main checkout plus a linked worktree with an unpushed commit and uncommitted work.
fn fixture(sb: &Sandbox) -> Fixture {
    let main = sb.repo("main");
    write(main.join("f.txt"), "base\n");
    write(main.join("k.txt"), "keep\n");
    write(main.join("run.sh"), "#!/bin/sh\n");
    chmod(main.join("run.sh"), 0o755);
    sb.commit_all(&main, "base");
    let wt = sb.root.join("wt1");
    sb.git(
        &main,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );

    write(wt.join("feat.txt"), "committed on feat\n");
    let tip = sb.commit_all(&wt, "unpushed commit");
    write(wt.join("f.txt"), "edited\n"); // unstaged
    write(wt.join("s.txt"), "staged\n");
    sb.git(&wt, &["add", "s.txt"]);
    write(wt.join("s.txt"), "staged then edited\n");
    fs::remove_file(wt.join("k.txt")).unwrap(); // unstaged delete
    write(wt.join("notes/n.md"), "scratch\n"); // untracked
    symlink("f.txt", wt.join("link")).unwrap();
    Fixture { main, wt, tip }
}

/// The id people type: `s_` plus seven digits of the snapshot commit.
fn id_of(commit: &str) -> String {
    format!("s_{}", &commit[..7])
}

fn gc_everything(sb: &Sandbox, repo: &std::path::Path) {
    sb.git(repo, &["reflog", "expire", "--expire=now", "--all"]);
    sb.git(repo, &["gc", "-q", "--prune=now"]);
}

// E2a
#[test]
fn restore_after_worktree_remove_branch_delete_and_gc() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let status = sb.status(&fx.wt);
    let files = tree(&fx.wt);
    let s = sb.snap(&fx.wt);

    sb.git(
        &fx.main,
        &["worktree", "remove", "--force", fx.wt.to_str().unwrap()],
    );
    sb.git(&fx.main, &["branch", "-q", "-D", "feat"]);
    gc_everything(&sb, &fx.main);
    assert!(!fx.wt.exists());
    assert!(
        sb.git_ok(
            &fx.main,
            &["cat-file", "-e", &format!("{}^{{commit}}", fx.tip)]
        ),
        "unpushed commit lost"
    );

    let back = sb.root.join("back");
    let out = sb.wtg_ok(
        &fx.main,
        &["restore", &id_of(&s), "--to", back.to_str().unwrap()],
    );

    assert!(out.contains("(branch wt-restored/wt1)"), "{out}");
    assert_eq!(
        sb.status(&back),
        status,
        "staged and unstaged state must come back as it was"
    );
    assert_eq!(tree(&back), files);
    assert_eq!(sb.git(&back, &["rev-parse", "HEAD"]), fx.tip);
    assert_eq!(
        sb.git(&back, &["symbolic-ref", "--short", "HEAD"]),
        "wt-restored/wt1"
    );
}

// E2b
#[test]
fn restore_after_rm_rf_and_prune() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let files = tree(&fx.wt);
    let s = sb.snap(&fx.wt);

    fs::remove_dir_all(&fx.wt).unwrap();
    sb.git(&fx.main, &["worktree", "prune"]);
    sb.git(&fx.main, &["branch", "-q", "-D", "feat"]);
    gc_everything(&sb, &fx.main);

    let back = sb.root.join("back");
    sb.wtg_ok(
        &fx.main,
        &["restore", &id_of(&s), "--to", back.to_str().unwrap()],
    );
    assert_eq!(tree(&back), files);
}

#[test]
fn restore_after_in_place_deleters() {
    for deleter in [
        vec!["clean", "-fdx"],
        vec!["reset", "--hard"],
        vec!["checkout", "--", "."],
    ] {
        let sb = Sandbox::new();
        let fx = fixture(&sb);
        let status = sb.status(&fx.wt);
        let files = tree(&fx.wt);
        let s = sb.snap(&fx.wt);

        sb.git(&fx.wt, &deleter);
        assert_ne!(
            tree(&fx.wt),
            files,
            "{deleter:?} should have destroyed something"
        );

        let back = sb.root.join("back");
        // Restore can run from any worktree of the repository, including the damaged one.
        sb.wtg_ok(
            &fx.wt,
            &["restore", &id_of(&s), "--to", back.to_str().unwrap()],
        );
        assert_eq!(tree(&back), files, "after git {deleter:?}");
        assert_eq!(sb.status(&back), status, "after git {deleter:?}");
    }
}

#[test]
fn restore_refuses_a_directory_that_has_content() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let s = sb.snap(&fx.wt);
    let id = id_of(&s);

    let busy = sb.root.join("busy");
    write(busy.join("mine.txt"), "newer work\n");
    let run = sb.wtg(&fx.main, &["restore", &id, "--to", busy.to_str().unwrap()]);
    assert!(!run.ok);
    assert!(run.stderr.contains("is not empty"), "{}", run.stderr);
    assert_eq!(names(&busy), vec!["mine.txt"]);

    // An empty directory is fine.
    let empty = sb.root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    sb.wtg_ok(&fx.main, &["restore", &id, "--to", empty.to_str().unwrap()]);
    assert_eq!(read(empty.join("notes/n.md")), "scratch\n");
}

#[test]
fn dry_run_changes_nothing() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let s = sb.snap(&fx.wt);
    let back = sb.root.join("back");
    let worktrees = sb.git(&fx.main, &["worktree", "list"]);
    let branches = sb.git(&fx.main, &["branch", "--list"]);

    let out = sb.wtg_ok(
        &fx.main,
        &[
            "restore",
            &id_of(&s),
            "--to",
            back.to_str().unwrap(),
            "--dry-run",
        ],
    );

    assert!(
        out.lines()
            .all(|l| l.starts_with("would: ") || l.starts_with("note: ")),
        "{out}"
    );
    assert!(out.contains("create branch wt-restored/wt1"), "{out}");
    assert!(!back.exists());
    assert_eq!(sb.git(&fx.main, &["worktree", "list"]), worktrees);
    assert_eq!(sb.git(&fx.main, &["branch", "--list"]), branches);
}

#[test]
fn restore_branch_names() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let s = sb.snap(&fx.wt);
    let id = id_of(&s);
    let to = |name: &str| sb.root.join(name).to_str().unwrap().to_string();

    sb.wtg_ok(&fx.main, &["restore", &id, "--to", &to("one")]);
    // The default name is taken now, so the next restore picks another.
    let out = sb.wtg_ok(&fx.main, &["restore", &id, "--to", &to("two")]);
    assert!(out.contains("(branch wt-restored/wt1-2)"), "{out}");
    let out = sb.wtg_ok(
        &fx.main,
        &["restore", &id, "--to", &to("three"), "--branch", "rescue"],
    );
    assert!(out.contains("(branch rescue)"), "{out}");

    let run = sb.wtg(
        &fx.main,
        &["restore", &id, "--to", &to("four"), "--branch", "feat"],
    );
    assert!(
        !run.ok && run.stderr.contains("already exists"),
        "{}",
        run.stderr
    );
    assert!(!sb.root.join("four").exists());
    // The original branch was never moved.
    assert_eq!(sb.git(&fx.main, &["rev-parse", "feat"]), fx.tip);
}

// E3f: the promise that recovery does not depend on wt-guard.
#[test]
fn plain_git_can_restore_a_snapshot() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    let files = tree(&fx.wt);
    let s = sb.snap(&fx.wt);

    let direct = sb.root.join("direct");
    sb.git(
        &fx.main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            direct.to_str().unwrap(),
            &s,
        ],
    );
    assert_eq!(tree(&direct), files);

    let clean = sb.root.join("clean");
    sb.git(
        &fx.main,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            clean.to_str().unwrap(),
            &fx.tip,
        ],
    );
    sb.git(&clean, &["stash", "apply", &s]);
    assert_eq!(tree(&clean), files);
}

#[test]
fn restore_a_snapshot_taken_during_a_conflict() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("f.txt"), "line\n");
    sb.commit_all(&r, "base");
    sb.git(&r, &["checkout", "-q", "-b", "other"]);
    write(r.join("f.txt"), "other\n");
    sb.commit_all(&r, "other");
    sb.git(&r, &["checkout", "-q", "main"]);
    write(r.join("f.txt"), "main\n");
    sb.commit_all(&r, "main");
    assert!(!sb.git_ok(&r, &["merge", "other"]));
    let conflicted = read(r.join("f.txt"));
    let s = sb.snap(&r);

    let back = sb.root.join("back");
    let out = sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);

    assert_eq!(read(back.join("f.txt")), conflicted);
    assert!(
        out.contains("note: a merge had stopped on conflicts"),
        "{out}"
    );
    assert_eq!(sb.status(&back), " M f.txt");
}

#[test]
fn restore_a_snapshot_taken_before_the_first_commit() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("first.txt"), "first\n");
    write(r.join("dir/second.txt"), "second\n");
    let files = tree(&r);
    let s = sb.snap(&r);

    let back = sb.root.join("back");
    let out = sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);
    assert_eq!(tree(&back), files);
    assert!(
        out.contains("note: the snapshot was taken before the first commit"),
        "{out}"
    );
}

#[test]
fn ls_puts_deleted_worktrees_first_and_show_lists_the_files() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    write(fx.main.join("m.txt"), "main work\n");
    let kept = sb.snap(&fx.main);
    let lost = sb.snap(&fx.wt);
    sb.git(
        &fx.main,
        &["worktree", "remove", "--force", fx.wt.to_str().unwrap()],
    );

    let out = sb.wtg_ok(&fx.main, &["ls"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 3, "{out}");
    assert!(lines[0].starts_with("ID"), "{out}");
    assert!(
        lines[1].starts_with(&id_of(&lost)) && lines[1].ends_with("worktree MISSING"),
        "{out}"
    );
    assert!(
        lines[2].starts_with(&id_of(&kept)) && lines[2].ends_with("present"),
        "{out}"
    );

    let shown = sb.wtg_ok(&fx.main, &["show", &id_of(&lost)]);
    for expected in [
        "(MISSING)",
        "branch    feat at",
        "M\tf.txt",
        "D\tk.txt",
        "A\tnotes/n.md",
        "A\ts.txt",
        "git worktree add DIR",
    ] {
        assert!(
            shown.contains(expected),
            "missing '{expected}' in:\n{shown}"
        );
    }

    let json = sb.wtg_ok(&fx.main, &["ls", "--json"]);
    assert!(
        json.contains("\"worktree_present\":false") && json.contains("\"worktree_present\":true"),
        "{json}"
    );
    // A real parser has the last word, when one is installed.
    let check =
        "import json, sys; d = json.load(sys.stdin); assert len(d) == 2 and d[0]['changed'] >= 1";
    let mut py = std::process::Command::new("python3");
    py.args(["-c", check]).stdin(std::process::Stdio::piped());
    if let Ok(mut child) = py.spawn() {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(json.as_bytes())
            .unwrap();
        assert!(
            child.wait().unwrap().success(),
            "python rejected the JSON:\n{json}"
        );
    }
}

#[test]
fn unknown_and_malformed_ids_are_clear_errors() {
    let sb = Sandbox::new();
    let fx = fixture(&sb);
    sb.snap(&fx.wt);
    let run = sb.wtg(&fx.main, &["show", "s_0000000"]);
    assert!(
        !run.ok && run.stderr.contains("no snapshot s_0000000"),
        "{}",
        run.stderr
    );
    let run = sb.wtg(&fx.main, &["restore", "nonsense", "--to", "x"]);
    assert!(
        !run.ok && run.stderr.contains("is not a snapshot id"),
        "{}",
        run.stderr
    );
    let run = sb.wtg(&fx.main, &["restore", "s_0000000"]);
    assert!(
        !run.ok && run.stderr.contains("restore needs --to DIR"),
        "{}",
        run.stderr
    );
}
