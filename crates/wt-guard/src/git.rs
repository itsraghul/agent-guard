//! The only place that starts `git`.
//!
//! Every invocation gets the same treatment, so the rest of the code cannot forget it:
//! - variables that would point git at another repository, index or config are removed;
//! - the user's hooks do not run for wt-guard's plumbing;
//! - commits carry wt-guard's own identity and are never signed;
//! - read-only commands never rewrite the real index (`GIT_OPTIONAL_LOCKS=0`).

use crate::error::{Context, Error, Result};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

/// Variables that bind a git process to a repository, index or config other than the one it
/// runs in. This is what `git rev-parse --local-env-vars` prints (git 2.50); git clears the
/// same set when it enters another repository. A hook can inherit any of them.
pub const LOCAL_ENV: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// Config forced on every invocation.
const CONFIG: &[&str] = &[
    // wt-guard's plumbing must not run the user's hooks (post-index-change and
    // reference-transaction would otherwise fire on every snapshot).
    "core.hooksPath=/dev/null",
    // Never write a split index: git keeps shared index files in the git dir and expires old
    // ones when it writes a new one, which could remove the file the real index depends on.
    "core.splitIndex=false",
    // A private index must not depend on a file-system monitor's view of the working tree.
    "core.fsmonitor=false",
    // A backup must not fail on line-ending policy.
    "core.safecrlf=false",
    "commit.gpgSign=false",
];

const IDENT_NAME: &str = "wt-guard";
const IDENT_EMAIL: &str = "wt-guard@localhost";

/// The git executable, found once per process.
fn program() -> &'static Path {
    static PROGRAM: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM.get_or_init(|| {
        let Some(found) = find_on_path("git", std::env::var_os("PATH").as_deref()) else {
            // Let the operating system look, and report the failure if there is none.
            return PathBuf::from("git");
        };
        if cfg!(target_os = "macos") && found == Path::new(APPLE_LAUNCHER) {
            let cache = agent_session::state_dir("wt-guard").map(|dir| dir.join("git-program"));
            if let Some(real) = cache.and_then(|cache| behind_apple_launcher(&cache)) {
                return real;
            }
        }
        found
    })
}

fn find_on_path(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

const APPLE_LAUNCHER: &str = "/usr/bin/git";

/// On macOS `/usr/bin/git` is a launcher: it looks up the active developer directory and then
/// starts the git inside it. The lookup costs 15 to 20 ms per call, more than most of the
/// commands a snapshot runs (see `experiments/bench`). This asks the launcher once where the
/// real git is and remembers the answer in `cache` for as long as the developer directory
/// stays the same.
fn behind_apple_launcher(cache: &Path) -> Option<PathBuf> {
    let selected = fs::read_link("/var/db/xcode_select_link").unwrap_or_default();
    let key = format!(
        "{}\n{}",
        selected.display(),
        std::env::var_os("DEVELOPER_DIR")
            .unwrap_or_default()
            .to_string_lossy()
    );
    if let Ok(text) = fs::read_to_string(cache)
        && let Some(remembered) = text.strip_prefix(&format!("{key}\n"))
    {
        let remembered = PathBuf::from(remembered.trim_end_matches('\n'));
        if remembered.is_absolute() && is_executable(&remembered) {
            return Some(remembered);
        }
    }
    let out = Command::new(APPLE_LAUNCHER)
        .arg("--exec-path")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    // `--exec-path` is `<prefix>/libexec/git-core`; the program is `<prefix>/bin/git`.
    let exec_path = PathBuf::from(String::from_utf8(out.stdout).ok()?.trim_end());
    let real = exec_path.parent()?.parent()?.join("bin").join("git");
    if !real.is_absolute() || !is_executable(&real) || real == Path::new(APPLE_LAUNCHER) {
        return None;
    }
    // Best effort: without the note the launcher is simply asked again next time.
    if let Some(dir) = cache.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let tmp = cache.with_extension(format!("new{}", std::process::id()));
    if fs::write(&tmp, format!("{key}\n{}\n", real.display())).is_ok() {
        let _ = fs::rename(&tmp, cache);
    }
    Some(real)
}

/// A place to run git: a directory and, optionally, a private index file.
#[derive(Clone, Debug)]
pub struct Git {
    cwd: PathBuf,
    index: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    /// Standard output as text, without the trailing newline.
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout)
            .trim_end_matches(['\n', '\r'])
            .to_string()
    }

    /// The first non-empty line git printed on standard error.
    pub fn error_line(&self) -> String {
        String::from_utf8_lossy(&self.stderr)
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("no error output")
            .to_string()
    }
}

impl Git {
    pub fn at(cwd: impl Into<PathBuf>) -> Git {
        Git {
            cwd: cwd.into(),
            index: None,
        }
    }

    /// The same directory, with `GIT_INDEX_FILE` pointing at a private index.
    pub fn with_index(&self, index: impl Into<PathBuf>) -> Git {
        Git {
            cwd: self.cwd.clone(),
            index: Some(index.into()),
        }
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    fn command(&self, args: &[OsString]) -> Command {
        let mut cmd = Command::new(program());
        for setting in CONFIG {
            cmd.arg("-c").arg(setting);
        }
        cmd.args(args).current_dir(&self.cwd);
        for var in LOCAL_ENV {
            cmd.env_remove(var);
        }
        cmd.env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", IDENT_NAME)
            .env("GIT_AUTHOR_EMAIL", IDENT_EMAIL)
            .env("GIT_COMMITTER_NAME", IDENT_NAME)
            .env("GIT_COMMITTER_EMAIL", IDENT_EMAIL);
        if let Some(index) = &self.index {
            cmd.env("GIT_INDEX_FILE", index);
        }
        cmd
    }

    /// Runs git and returns whatever happened. Fails only when git cannot be started.
    pub fn exec<I, S>(&self, args: I, stdin: Option<&[u8]>) -> Result<Output>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        self.exec_args(&args, stdin)
    }

    fn exec_args(&self, args: &[OsString], stdin: Option<&[u8]>) -> Result<Output> {
        let mut cmd = self.command(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
        cmd.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = cmd
            .spawn()
            .context(format!("cannot start git in {}", self.cwd.display()))?;
        let pipe = child.stdin.take();
        // Feed stdin from a second thread so a child that fills its output pipe cannot deadlock us.
        let out = std::thread::scope(|scope| {
            if let (Some(data), Some(mut pipe)) = (stdin, pipe) {
                scope.spawn(move || {
                    let _ = pipe.write_all(data);
                });
            }
            child.wait_with_output()
        })
        .context("cannot read git output")?;
        Ok(Output {
            ok: out.status.success(),
            stdout: out.stdout,
            stderr: out.stderr,
        })
    }

    fn checked(&self, args: &[OsString], stdin: Option<&[u8]>) -> Result<Output> {
        let out = self.exec_args(args, stdin)?;
        if out.ok {
            return Ok(out);
        }
        let shown: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        Err(Error::new(format!(
            "git {} failed: {}",
            shown.join(" "),
            out.error_line()
        )))
    }

    /// Runs git and returns standard output. A non-zero exit is an error.
    pub fn run<I, S>(&self, args: I) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        Ok(self.checked(&args, None)?.stdout)
    }

    /// Like [`Git::run`], with data on standard input.
    pub fn run_stdin<I, S>(&self, args: I, stdin: &[u8]) -> Result<Vec<u8>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        Ok(self.checked(&args, Some(stdin))?.stdout)
    }

    /// Standard output as trimmed text. A non-zero exit is an error.
    pub fn text<I, S>(&self, args: I) -> Result<String>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let args: Vec<OsString> = args
            .into_iter()
            .map(|a| a.as_ref().to_os_string())
            .collect();
        Ok(self.checked(&args, None)?.text())
    }

    /// Standard output as trimmed text, or `None` when git exits non-zero. For questions whose
    /// "no" is an exit code, such as "is there a HEAD commit?".
    pub fn try_text<I, S>(&self, args: I) -> Result<Option<String>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let out = self.exec(args, None)?;
        Ok(if out.ok { Some(out.text()) } else { None })
    }

    /// Whether git exits zero.
    pub fn ok<I, S>(&self, args: I) -> Result<bool>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        Ok(self.exec(args, None)?.ok)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// If a newer git adds a repository-binding variable, this fails and the list gets updated.
    #[test]
    fn local_env_list_covers_what_git_reports() {
        let out = Command::new("git")
            .args(["rev-parse", "--local-env-vars"])
            .output()
            .unwrap();
        for var in String::from_utf8_lossy(&out.stdout).lines() {
            assert!(LOCAL_ENV.contains(&var), "{var} is missing from LOCAL_ENV");
        }
    }

    #[test]
    fn path_lookup_takes_the_first_executable_and_skips_relative_entries() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("wtg-path-{}", std::process::id()));
        let (one, two) = (base.join("one"), base.join("two"));
        fs::create_dir_all(&one).unwrap();
        fs::create_dir_all(&two).unwrap();
        // In `one` the name exists but cannot be run; in `two` it can.
        fs::write(one.join("tool"), "").unwrap();
        fs::write(two.join("tool"), "").unwrap();
        fs::set_permissions(two.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::join_paths([Path::new("relative"), &one, &two]).unwrap();

        assert_eq!(find_on_path("tool", Some(&path)), Some(two.join("tool")));
        assert_eq!(find_on_path("absent", Some(&path)), None);
        assert_eq!(find_on_path("tool", None), None);
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn the_git_behind_the_apple_launcher_is_found_and_remembered() {
        if !is_executable(Path::new(APPLE_LAUNCHER)) {
            return;
        }
        let dir = std::env::temp_dir().join(format!("wtg-launcher-{}", std::process::id()));
        let cache = dir.join("state").join("git-program");
        let Some(real) = behind_apple_launcher(&cache) else {
            return; // no developer tools installed: the launcher itself is used
        };
        assert_ne!(real, Path::new(APPLE_LAUNCHER));
        let out = Command::new(&real).arg("--version").output().unwrap();
        assert!(String::from_utf8_lossy(&out.stdout).starts_with("git version"));

        // The second answer comes from the note, and a note that names a missing file is ignored.
        let note = fs::read_to_string(&cache).unwrap();
        assert!(note.ends_with(&format!("{}\n", real.display())), "{note}");
        assert_eq!(behind_apple_launcher(&cache), Some(real.clone()));
        fs::write(
            &cache,
            note.replace(&real.display().to_string(), "/nonexistent/git"),
        )
        .unwrap();
        assert_eq!(behind_apple_launcher(&cache), Some(real));
        fs::remove_dir_all(&dir).unwrap();
    }
}
