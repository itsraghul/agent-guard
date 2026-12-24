//! The vault: gitignored files are saved with a snapshot, outside git, and come back on
//! restore.

mod common;

use common::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A repository whose ignored files are of every kind the vault has to tell apart.
fn repo_with_ignored_files(sb: &Sandbox) -> PathBuf {
    let r = sb.repo("r");
    write(r.join("app.rs"), "fn main() {}\n");
    write(
        r.join(".gitignore"),
        ".env\n.env.*\n*.local\nresults/\nnode_modules/\ncurrent\n",
    );
    sb.commit_all(&r, "base");

    write(r.join(".env"), "API_KEY=very-secret-value\n");
    chmod(r.join(".env"), 0o600);
    write(r.join(".env.production"), "MODE=prod\n");
    write(r.join("settings.local"), "theme=dark\n");
    write(r.join("results/run-12.csv"), "a,b\n1,2\n");
    write(r.join("results/deep/notes.txt"), "what the agent found\n");
    write(r.join("results/run.sh"), "#!/bin/sh\n");
    chmod(r.join("results/run.sh"), 0o755);
    write(r.join("node_modules/pkg/index.js"), "module.exports = 1\n");
    symlink("results/run-12.csv", r.join("current")).unwrap();
    write(r.join("app.rs"), "fn main() { run() }\n");
    r
}

fn id_of(commit: &str) -> String {
    format!("s_{}", &commit[..7])
}

fn vault_dir(sb: &Sandbox) -> PathBuf {
    let repos = sb.root.join("state/wt-guard/repos");
    let repo = fs::read_dir(&repos)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    repo.join("vault")
}

fn mode(path: impl AsRef<Path>) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

/// The tree of a worktree without the directory the vault never saves.
fn tree_without_heavy(dir: &Path) -> std::collections::BTreeMap<String, String> {
    let mut files = tree(dir);
    files.retain(|path, _| !path.starts_with("node_modules/"));
    files
}

#[test]
fn ignored_files_come_back_after_the_worktree_is_deleted() {
    let sb = Sandbox::new();
    let main = sb.repo("main");
    write(main.join("app.rs"), "fn main() {}\n");
    write(
        main.join(".gitignore"),
        ".env\nresults/\nnode_modules/\ncurrent\n",
    );
    sb.commit_all(&main, "base");
    let wt = sb.root.join("wt1");
    sb.git(
        &main,
        &["worktree", "add", "-q", "-b", "feat", wt.to_str().unwrap()],
    );
    write(wt.join(".env"), "API_KEY=very-secret-value\n");
    chmod(wt.join(".env"), 0o600);
    write(wt.join("results/run-12.csv"), "a,b\n1,2\n");
    write(wt.join("results/run.sh"), "#!/bin/sh\n");
    chmod(wt.join("results/run.sh"), 0o755);
    write(wt.join("node_modules/pkg/index.js"), "module.exports = 1\n");
    symlink("results/run-12.csv", wt.join("current")).unwrap();
    write(wt.join("app.rs"), "fn main() { run() }\n");
    let files = tree_without_heavy(&wt);

    let (out, s) = sb.snap_output(&wt, &[]);
    assert!(out.contains("ignored files: 4 saved, 1 left out"), "{out}");

    sb.git(
        &main,
        &["worktree", "remove", "--force", wt.to_str().unwrap()],
    );
    sb.git(&main, &["branch", "-q", "-D", "feat"]);
    sb.git(&main, &["gc", "-q", "--prune=now"]);

    let back = sb.root.join("back");
    let out = sb.wtg_ok(
        &main,
        &["restore", &id_of(&s), "--to", back.to_str().unwrap()],
    );

    assert!(
        out.contains("restored 4 ignored file(s) from the vault"),
        "{out}"
    );
    assert!(
        out.contains("note: 1 ignored path(s) were not saved"),
        "{out}"
    );
    assert_eq!(tree(&back), files, "everything but node_modules is back");
    assert_eq!(
        mode(back.join(".env")),
        0o600,
        "a private file stays private"
    );
    assert_eq!(mode(back.join("results/run.sh")), 0o755);
    assert_eq!(
        fs::read_link(back.join("current")).unwrap(),
        Path::new("results/run-12.csv")
    );
    // The restored files are still ignored, not shown as new work.
    assert_eq!(sb.status(&back), " M app.rs");
}

#[test]
fn secrets_stay_out_of_git_and_the_vault_is_private() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let s = sb.snap(&r);

    // Nothing git stores mentions the secret: not the snapshot, not any loose object.
    assert!(!sb.has(&r, &s, ".env"));
    let listed = sb.git(&r, &["ls-tree", "-r", "--name-only", &s]);
    assert!(
        !listed.contains(".env") && !listed.contains("results/"),
        "{listed}"
    );
    let objects = sb.git(
        &r,
        &[
            "cat-file",
            "--batch-all-objects",
            "--batch-check=%(objectname) %(objecttype)",
        ],
    );
    for line in objects.lines().filter(|l| l.ends_with(" blob")) {
        let id = line.split(' ').next().unwrap();
        assert!(
            !sb.git(&r, &["cat-file", "blob", id])
                .contains("very-secret-value"),
            "the secret is in git object {id}"
        );
    }
    assert!(sb.message(&r, &s).contains("Vault-Files: 7"));

    let vault = vault_dir(&sb);
    assert_eq!(mode(&vault), 0o700);
    let stored = files_under(&vault.join("objects"));
    assert_eq!(stored.len(), 6, "six files; the symlink needs no content");
    for file in &stored {
        assert_eq!(mode(vault.join("objects").join(file)), 0o600, "{file}");
    }
    assert!(files_under(&vault.join("tmp")).is_empty());
}

#[test]
fn show_lists_what_was_saved_and_what_was_left_out() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let s = sb.snap(&r);

    let shown = sb.wtg_ok(&r, &["show", &id_of(&s)]);
    for expected in [
        "ignored files saved (7):",
        "  .env  (26 bytes, mode 600)",
        "  current -> results/run-12.csv",
        "  results/deep/notes.txt",
        "ignored, not saved:",
        "  heavy directory: node_modules/",
    ] {
        assert!(
            shown.contains(expected),
            "missing '{expected}' in:\n{shown}"
        );
    }
    assert!(!shown.contains("very-secret-value"));
    assert!(
        !shown.contains("index.js"),
        "node_modules is never walked:\n{shown}"
    );

    let listing = sb.wtg_ok(&r, &["ls"]);
    let row: Vec<&str> = listing.lines().nth(1).unwrap().split_whitespace().collect();
    assert!(
        listing.lines().next().unwrap().contains("IGNORED"),
        "{listing}"
    );
    assert!(row.contains(&"7"), "{listing}");
    let json = sb.wtg_ok(&r, &["ls", "--json"]);
    assert!(
        json.contains("\"ignored_saved\":7,\"ignored_left_out\":1"),
        "{json}"
    );
}

#[test]
fn a_change_to_an_ignored_file_alone_makes_a_new_snapshot() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let first = sb.snap(&r);
    assert!(sb.wtg_ok(&r, &["snap"]).starts_with("unchanged since s_"));

    write(r.join(".env"), "API_KEY=rotated-secret-val\n");
    let second = sb.snap(&r);
    // What git holds is identical. Only the vault differs.
    assert_eq!(
        sb.git(&r, &["rev-parse", &format!("{first}^{{tree}}")]),
        sb.git(&r, &["rev-parse", &format!("{second}^{{tree}}")])
    );
    assert!(sb.wtg_ok(&r, &["snap"]).starts_with("unchanged since s_"));

    // A mode change counts too.
    chmod(r.join(".env"), 0o640);
    sb.snap(&r);
    assert_eq!(sb.snapshot_count(&r), 3);

    // Each snapshot restores its own version.
    for (snapshot, name, content) in [
        (&first, "one", "API_KEY=very-secret-value\n"),
        (&second, "two", "API_KEY=rotated-secret-val\n"),
    ] {
        let back = sb.root.join(name);
        sb.wtg_ok(
            &r,
            &["restore", &id_of(snapshot), "--to", back.to_str().unwrap()],
        );
        assert_eq!(read(back.join(".env")), content);
    }
}

// The same kind of edit that the index copy missed (experiment E9a): same size, at once.
#[test]
fn same_size_edits_made_in_quick_succession_are_all_saved() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    for i in 0..5 {
        write(r.join(".env"), &format!("API_KEY={i}{i}{i}{i}\n"));
        let s = sb.snap(&r);
        let back = sb.root.join(format!("back{i}"));
        sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);
        assert_eq!(read(back.join(".env")), format!("API_KEY={i}{i}{i}{i}\n"));
    }
}

#[test]
fn files_at_rest_are_not_copied_again() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    // Old enough that a later change within the same clock tick is ruled out.
    std::thread::sleep(Duration::from_millis(2100));
    sb.snap(&r);
    let vault = vault_dir(&sb);
    let cached = read(
        vault
            .join("cache")
            .join(names(&vault.join("cache")).remove(0)),
    );
    assert_eq!(cached.lines().count(), 6, "{cached}");

    // Remove one stored file. A snapshot that trusted the cache blindly would not notice.
    let objects = vault.join("objects");
    let victim = objects.join(files_under(&objects).remove(0));
    fs::remove_file(&victim).unwrap();
    write(r.join("app.rs"), "fn main() { again() }\n");
    sb.snap(&r);
    assert!(victim.is_file(), "the missing content was stored again");
}

#[test]
fn large_ignored_files_are_left_out_and_named() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    fs::write(r.join("results/huge.bin"), vec![1u8; 6 * 1024 * 1024]).unwrap();
    let s = sb.snap(&r);

    let shown = sb.wtg_ok(&r, &["show", &id_of(&s)]);
    assert!(
        shown.contains("larger than 5 MiB: results/huge.bin"),
        "{shown}"
    );
    let message = sb.message(&r, &s);
    assert!(
        message.contains("Vault-Files: 7") && message.contains("Vault-Left: 2"),
        "{message}"
    );

    let back = sb.root.join("back");
    sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);
    assert!(!back.join("results/huge.bin").exists());
    assert!(back.join("results/run-12.csv").is_file());
}

#[test]
fn no_vault_saves_no_ignored_files() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let (out, s) = sb.snap_output(&r, &["--no-vault"]);
    assert!(!out.contains("ignored files"), "{out}");
    assert!(!sb.message(&r, &s).contains("Vault"));
    assert!(
        !sb.root
            .join("state/wt-guard/repos")
            .join(names(&sb.root.join("state/wt-guard/repos")).remove(0))
            .join("vault")
            .exists()
    );
}

#[test]
fn a_worktree_without_ignored_files_has_no_vault() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("f.txt"), "line\n");
    sb.commit_all(&r, "base");
    write(r.join("f.txt"), "edited\n");
    let (out, s) = sb.snap_output(&r, &[]);
    assert!(!out.contains("ignored files"), "{out}");
    assert!(!sb.message(&r, &s).contains("Vault"));
}

#[test]
fn restore_says_so_when_the_vault_is_gone() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let s = sb.snap(&r);
    fs::remove_dir_all(vault_dir(&sb)).unwrap();

    let back = sb.root.join("back");
    let out = sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);

    assert!(
        out.contains(
            "7 ignored file(s) were saved with this snapshot, but its vault is not on this machine"
        ),
        "{out}"
    );
    // What git held is restored all the same.
    assert_eq!(read(back.join("app.rs")), "fn main() { run() }\n");
    assert!(!back.join(".env").exists());
    let shown = sb.wtg_ok(&r, &["show", &id_of(&s)]);
    assert!(
        shown.contains("the vault is not on this machine"),
        "{shown}"
    );
}

#[test]
fn a_damaged_vault_file_is_not_restored() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let s = sb.snap(&r);
    // Change the stored copy of .env, keeping its size.
    let objects = vault_dir(&sb).join("objects");
    let stored = files_under(&objects)
        .into_iter()
        .map(|f| objects.join(f))
        .find(|f| read(f).contains("very-secret-value"))
        .unwrap();
    fs::write(&stored, "API_KEY=XXXX-secret-value\n").unwrap();

    let back = sb.root.join("back");
    let out = sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);

    assert!(
        out.contains("note: damaged in the vault, not restored: .env"),
        "{out}"
    );
    assert!(
        !back.join(".env").exists(),
        "a wrong secret is worse than none"
    );
    assert!(
        out.contains("restored 6 ignored file(s) from the vault"),
        "{out}"
    );
    assert_eq!(
        read(back.join("results/deep/notes.txt")),
        "what the agent found\n"
    );
}

#[test]
fn dry_run_mentions_the_vault_and_copies_nothing() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    let s = sb.snap(&r);
    let back = sb.root.join("back");
    let out = sb.wtg_ok(
        &r,
        &[
            "restore",
            &id_of(&s),
            "--to",
            back.to_str().unwrap(),
            "--dry-run",
        ],
    );
    assert!(
        out.contains("would: copy 7 ignored file(s) from the vault"),
        "{out}"
    );
    assert!(!back.exists());
}

#[test]
fn a_file_staged_despite_being_ignored_goes_through_git_not_the_vault() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    sb.git(&r, &["add", "-f", "settings.local"]);
    let s = sb.snap(&r);

    assert_eq!(sb.blob(&r, &s, "settings.local"), "theme=dark");
    let shown = sb.wtg_ok(&r, &["show", &id_of(&s)]);
    assert!(shown.contains("ignored files saved (6):"), "{shown}");
    assert!(!shown.contains("  settings.local  ("), "{shown}");
}

#[test]
fn two_worktrees_share_one_vault_and_identical_files_are_stored_once() {
    let sb = Sandbox::new();
    let main = sb.repo("main");
    write(main.join("f.txt"), "line\n");
    write(main.join(".gitignore"), ".env\n");
    sb.commit_all(&main, "base");
    let one = sb.root.join("one");
    let two = sb.root.join("two");
    sb.git(
        &main,
        &["worktree", "add", "-q", "-b", "one", one.to_str().unwrap()],
    );
    sb.git(
        &main,
        &["worktree", "add", "-q", "-b", "two", two.to_str().unwrap()],
    );
    for wt in [&main, &one, &two] {
        write(wt.join(".env"), "SHARED=1\n");
    }
    write(two.join(".env"), "SHARED=2\n");
    let s_one = sb.snap(&one);
    let s_two = sb.snap(&two);
    sb.snap(&main);

    assert_eq!(files_under(&vault_dir(&sb).join("objects")).len(), 2);
    // Each worktree still gets its own file back.
    for (snapshot, name, content) in [(&s_one, "b1", "SHARED=1\n"), (&s_two, "b2", "SHARED=2\n")] {
        let back = sb.root.join(name);
        sb.wtg_ok(
            &main,
            &["restore", &id_of(snapshot), "--to", back.to_str().unwrap()],
        );
        assert_eq!(read(back.join(".env")), content);
    }
}

#[test]
fn a_file_that_git_already_restored_is_not_overwritten() {
    let sb = Sandbox::new();
    let r = sb.repo("r");
    write(r.join("f.txt"), "line\n");
    write(r.join("gen.txt"), "committed\n");
    sb.commit_all(&r, "base");
    sb.snap_with(&r, &["--force"]);
    // The file stops being tracked and becomes ignored, but stays on disk. The snapshot
    // still holds it as a working-tree file, and the vault sees it as an ignored one.
    write(r.join(".gitignore"), "gen.txt\n");
    sb.git(&r, &["rm", "-q", "--cached", "gen.txt"]);
    write(r.join("gen.txt"), "edited\n");
    let s = sb.snap(&r);

    let back = sb.root.join("back");
    let out = sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);

    assert_eq!(read(back.join("gen.txt")), "edited\n");
    assert!(
        out.contains("note: 1 ignored path(s) were already in place and were left as they are"),
        "{out}"
    );
}

// The hash cache must not be fooled by an edit that keeps a file's size and puts its
// modification time back, which is what `cp -p` and some editors do.
#[test]
fn an_edit_that_keeps_size_and_modification_time_is_still_saved() {
    let sb = Sandbox::new();
    let r = repo_with_ignored_files(&sb);
    std::thread::sleep(Duration::from_millis(2100));
    sb.snap(&r); // .env is at rest, so its hash is remembered

    let env = r.join(".env");
    let before = fs::metadata(&env).unwrap().modified().unwrap();
    write(&env, "API_KEY=some-secret-value\n");
    let file = fs::File::options().write(true).open(&env).unwrap();
    file.set_modified(before).unwrap();
    drop(file);
    assert_eq!(fs::metadata(&env).unwrap().modified().unwrap(), before);

    let s = sb.snap(&r);
    let back = sb.root.join("back");
    sb.wtg_ok(&r, &["restore", &id_of(&s), "--to", back.to_str().unwrap()]);
    assert_eq!(read(back.join(".env")), "API_KEY=some-secret-value\n");
}
