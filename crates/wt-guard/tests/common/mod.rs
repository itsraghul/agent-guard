//! Test harness: throwaway repositories driven by the real `git` and the real `wt-guard` binary.
//!
//! Every command runs with a cleared environment, a fake home, an empty global git config and
//! a private state directory, so tests neither read nor write anything of the developer's.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static NEXT: AtomicU32 = AtomicU32::new(0);

pub struct Sandbox {
    pub root: PathBuf,
}

pub struct Run {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
        let name = format!(
            "wtg-test-{}-{}-{nanos}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        );
        let root = std::env::temp_dir().join(name);
        fs::create_dir_all(&root).unwrap();
        // Git reports real paths; on macOS the temp directory is behind a symlink.
        let root = root.canonicalize().unwrap();
        fs::create_dir_all(root.join("home")).unwrap();
        fs::create_dir_all(root.join("state")).unwrap();
        fs::write(root.join("gitconfig"), "").unwrap();
        Sandbox { root }
    }

    fn isolate(&self, cmd: &mut Command, dir: &Path) {
        cmd.current_dir(dir)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.root.join("home"))
            .env("XDG_STATE_HOME", self.root.join("state"))
            .env("GIT_CONFIG_GLOBAL", self.root.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("TZ", "UTC");
    }

    /// git as the person using the repository: their own identity, and read-only commands
    /// that do not rewrite the index (so "the index is unchanged" assertions mean something).
    pub fn git_cmd(&self, dir: &Path) -> Command {
        let mut cmd = Command::new("git");
        self.isolate(&mut cmd, dir);
        cmd.env("GIT_AUTHOR_NAME", "Test User")
            .env("GIT_AUTHOR_EMAIL", "user@example.invalid")
            .env("GIT_COMMITTER_NAME", "Test User")
            .env("GIT_COMMITTER_EMAIL", "user@example.invalid")
            .env("GIT_OPTIONAL_LOCKS", "0");
        cmd
    }

    /// Runs git, requires success, returns trimmed standard output.
    pub fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = self.git_cmd(dir).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "git {args:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim_end().to_string()
    }

    pub fn git_ok(&self, dir: &Path, args: &[&str]) -> bool {
        self.git_cmd(dir)
            .args(args)
            .output()
            .unwrap()
            .status
            .success()
    }

    /// The wt-guard binary under test. It gets no git identity: it must bring its own.
    pub fn wtg_cmd(&self, dir: &Path) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_wt-guard"));
        self.isolate(&mut cmd, dir);
        cmd
    }

    pub fn wtg(&self, dir: &Path, args: &[&str]) -> Run {
        run(self.wtg_cmd(dir).args(args))
    }

    /// Runs wt-guard, requires success, returns standard output.
    pub fn wtg_ok(&self, dir: &Path, args: &[&str]) -> String {
        let r = self.wtg(dir, args);
        assert!(r.ok, "wt-guard {args:?} failed: {}{}", r.stdout, r.stderr);
        r.stdout
    }

    /// A new empty repository on branch `main`.
    pub fn repo(&self, name: &str) -> PathBuf {
        let dir = self.root.join(name);
        fs::create_dir_all(&dir).unwrap();
        self.git(&dir, &["init", "-q", "-b", "main"]);
        dir
    }

    pub fn commit_all(&self, dir: &Path, message: &str) -> String {
        self.git(dir, &["add", "-A"]);
        self.git(dir, &["commit", "-q", "-m", message]);
        self.git(dir, &["rev-parse", "HEAD"])
    }

    pub fn status(&self, dir: &Path) -> String {
        self.git(dir, &["status", "--porcelain", "-uall"])
    }

    /// Sets a value in the sandbox's global git config.
    pub fn global_config(&self, key: &str, value: &str) {
        let file = self.root.join("gitconfig");
        self.git(
            &self.root,
            &["config", "--file", file.to_str().unwrap(), key, value],
        );
    }

    /// Takes a snapshot and returns its commit id. Fails the test if none was created.
    pub fn snap(&self, dir: &Path) -> String {
        self.snap_with(dir, &[])
    }

    pub fn snap_with(&self, dir: &Path, extra: &[&str]) -> String {
        self.snap_output(dir, extra).1
    }

    /// Takes a snapshot and returns what wt-guard printed along with the commit id.
    pub fn snap_output(&self, dir: &Path, extra: &[&str]) -> (String, String) {
        let mut args = vec!["snap"];
        args.extend_from_slice(extra);
        let out = self.wtg_ok(dir, &args);
        let short = out
            .strip_prefix("snapshot s_")
            .and_then(|rest| rest.get(..7))
            .unwrap_or_else(|| panic!("no snapshot was created: {out}"));
        let commit = self.git(
            dir,
            &["rev-parse", "--verify", &format!("{short}^{{commit}}")],
        );
        (out, commit)
    }

    /// Content of `<rev>:<path>`, trimmed.
    pub fn blob(&self, dir: &Path, rev: &str, path: &str) -> String {
        self.git(dir, &["show", &format!("{rev}:{path}")])
    }

    pub fn has(&self, dir: &Path, rev: &str, path: &str) -> bool {
        self.git_ok(dir, &["cat-file", "-e", &format!("{rev}:{path}")])
    }

    /// The full commit message of a snapshot, trailers included.
    pub fn message(&self, dir: &Path, rev: &str) -> String {
        self.git(dir, &["show", "-s", "--format=%B", rev])
    }

    pub fn snapshot_count(&self, dir: &Path) -> usize {
        self.git(
            dir,
            &[
                "for-each-ref",
                "--format=%(objectname)",
                "refs/agent-backup",
            ],
        )
        .lines()
        .count()
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

pub fn run(cmd: &mut Command) -> Run {
    let out = cmd.output().unwrap();
    Run {
        ok: out.status.success(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

pub fn write(path: impl AsRef<Path>, content: &str) {
    let path = path.as_ref();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

/// Writes something a test is going to run. Another process does the writing: tests run side by
/// side, and a program that another test is starting right now holds a copy of every file this
/// process has open. Linux refuses to run a file that is still open for writing.
pub fn write_program(path: impl AsRef<Path>, content: &[u8]) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut child = Command::new("sh")
        .args(["-c", "cat >\"$0\" && chmod 755 \"$0\""])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(content).unwrap();
    assert!(child.wait().unwrap().success());
}

pub fn read(path: impl AsRef<Path>) -> String {
    fs::read_to_string(path).unwrap()
}

pub fn chmod(path: impl AsRef<Path>, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

/// Every file under `dir` except the top-level `.git`: relative path to a description of
/// its kind, executable bit and content. Two equal maps mean two equal working trees.
pub fn tree(dir: &Path) -> BTreeMap<String, String> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path
                .strip_prefix(base)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if rel == ".git" {
                continue;
            }
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.file_type().is_symlink() {
                out.insert(
                    rel,
                    format!("link -> {}", fs::read_link(&path).unwrap().display()),
                );
            } else if meta.is_dir() {
                walk(base, &path, out);
            } else {
                let exec = meta.permissions().mode() & 0o111 != 0;
                let bytes = fs::read(&path).unwrap();
                out.insert(
                    rel,
                    format!("file exec={exec} {:?}", String::from_utf8_lossy(&bytes)),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Names of the entries directly inside a directory, sorted.
pub fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|entries| {
            entries
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// Every file below `dir`, as paths relative to it, sorted.
pub fn files_under(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                walk(base, &path, out);
            } else {
                out.push(
                    path.strip_prefix(base)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                );
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}
