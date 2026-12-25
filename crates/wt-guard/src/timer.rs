//! The timer: every ten minutes a snapshot of each known worktree, and once a day a cleanup.
//!
//! It is the cover for everything no hook sees: a deletion from another program, a script, or
//! an agent's own cleanup. The operating system does the scheduling, launchd on macOS and
//! systemd on Linux, so there is no process of ours in between.
//!
//! Nobody watches it run, so:
//! - one repository that is stuck or broken does not keep the others from their snapshots;
//! - what it did, and every problem, is one line in `timer.log`;
//! - on macOS it stays out of the folders that need the person's permission. A question about
//!   "wt-guard" that comes up by itself would be alarming, and git would wait for the answer.

use crate::error::{Context, Error, Result, bail};
use crate::gc;
use crate::log;
use crate::registry::{self, Known};
use crate::snapshot::{self, Options, Outcome};
use crate::util;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

pub const EVERY_MINUTES: u64 = 10;
pub const LOG: &str = "timer.log";
const LABEL: &str = "io.github.itsraghul.wt-guard.timer";

/// How long one snapshot, or one look at a repository, may take.
const STEP: Duration = Duration::from_secs(60);
/// How long all of them may take. Less than the time to the next run.
const WHOLE: Duration = Duration::from_secs(8 * 60);
const CLEANUP_EVERY: u64 = 24 * 3_600;
/// In a repository's state directory: when the timer last cleaned it up.
const LAST_CLEANUP: &str = "last-cleanup";

/// What a run over every known repository did.
#[derive(Debug, Default)]
pub struct Pass {
    pub repositories: usize,
    pub worktrees: usize,
    pub unchanged: usize,
    /// `s_1234567 of /path`.
    pub created: Vec<String>,
    /// `/path: removed 12 old snapshot(s)`.
    pub cleaned: Vec<String>,
    /// Repositories left out because macOS would ask for permission.
    pub protected: usize,
    pub problems: Vec<String>,
}

impl Pass {
    pub fn summary(&self) -> String {
        let mut text = format!(
            "{} worktree(s) in {} repositories: {} new snapshot(s), {} unchanged",
            self.worktrees,
            self.repositories,
            self.created.len(),
            self.unchanged
        );
        if self.protected > 0 {
            text.push_str(&format!(
                "; {} repositories left out, in folders macOS protects",
                self.protected
            ));
        }
        text
    }
}

/// Snapshots every worktree of every known repository. With `unattended` it also cleans up
/// and keeps out of protected folders.
pub fn pass(opts: &Options, unattended: bool) -> Pass {
    let started = Instant::now();
    let step = std::env::var("WT_GUARD_TIMER_STEP_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .map_or(STEP, Duration::from_millis);
    let mut pass = Pass::default();
    let all: Vec<Known> = registry::known()
        .into_iter()
        .filter(|known| {
            let protected = unattended && is_protected(known);
            pass.protected += usize::from(protected);
            !protected && known.exists()
        })
        .collect();
    let total = all.len();
    for known in all {
        if started.elapsed() > WHOLE {
            pass.problems.push(format!(
                "stopped after {} minutes; {} repositories were not reached",
                WHOLE.as_secs() / 60,
                total - pass.repositories
            ));
            break;
        }
        pass.repositories += 1;
        if let Err(e) = visit(&known, opts, unattended, step, &mut pass) {
            pass.problems
                .push(format!("error in {}: {e}", known.name().display()));
        }
    }
    pass
}

fn visit(
    known: &Known,
    opts: &Options,
    cleanup: bool,
    step: Duration,
    pass: &mut Pass,
) -> Result<()> {
    let k = known.clone();
    let (worktrees, problems) = within(step, move || k.worktrees())?;
    pass.problems.extend(problems);
    for wt in &worktrees {
        pass.worktrees += 1;
        let at = wt.top.display();
        let (w, o) = (wt.clone(), opts.clone());
        // One at a time: nobody is waiting, and other work on the machine comes first.
        match within(step, move || snapshot::snapshot(&w, &o)) {
            Ok(Outcome::Created(c)) => pass.created.push(format!("{} of {at}", c.id)),
            // Busy: whoever is taking one now has the same files in front of them.
            Ok(Outcome::Unchanged { .. } | Outcome::Busy) => pass.unchanged += 1,
            Err(e) => pass.problems.push(format!("error for {at}: {e}")),
        }
    }
    let now = util::now_secs();
    if let Some(wt) = worktrees.first()
        && cleanup
        && cleanup_due(&known.state, now)
    {
        let wt = wt.clone();
        let report = within(step, move || gc::gc(&wt, now, false))?;
        fs::write(known.state.join(LAST_CLEANUP), format!("{now}\n"))?;
        let name = known.name().display();
        if !report.removed.is_empty() {
            pass.cleaned.push(format!(
                "{name}: removed {} old snapshot(s)",
                report.removed.len()
            ));
        }
        for problem in report.problems {
            pass.problems.push(format!("{name}: {problem}"));
        }
    }
    Ok(())
}

fn cleanup_due(state: &Path, now: u64) -> bool {
    let last = fs::read_to_string(state.join(LAST_CLEANUP))
        .ok()
        .and_then(|text| text.trim().parse::<u64>().ok());
    // A time in the future is from a clock that was wrong.
    last.is_none_or(|last| last > now || now - last >= CLEANUP_EVERY)
}

/// Runs `work`, but does not wait for it longer than `limit`. What is still running then ends
/// with the process.
fn within<T: Send + 'static>(
    limit: Duration,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let (done, wait) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    match wait.recv_timeout(limit) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => bail(format!(
            "gave up after {} s",
            limit.as_millis().div_ceil(1000)
        )),
        Err(mpsc::RecvTimeoutError::Disconnected) => bail("wt-guard failed internally"),
    }
}

/// Whether macOS guards the repository, or a worktree it was used in, with a permission.
pub fn is_protected(known: &Known) -> bool {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    cfg!(target_os = "macos")
        && home.is_some_and(|home| {
            let home = home.canonicalize().unwrap_or(home);
            asks_permission(&known.common_dir, &home) || asks_permission(&known.seen, &home)
        })
}

fn asks_permission(path: &Path, home: &Path) -> bool {
    path.starts_with("/Volumes")
        || [
            "Desktop",
            "Documents",
            "Downloads",
            "Library/Mobile Documents",
            "Library/CloudStorage",
        ]
        .iter()
        .any(|dir| path.starts_with(home.join(dir)))
}

/// What the scheduler starts. Always succeeds: the log has the details, and a scheduler can do
/// nothing about a repository that is broken.
pub fn run() {
    let started = Instant::now();
    let opts = Options {
        trigger: "timer".to_string(),
        ..Options::default()
    };
    let pass = pass(&opts, true);
    let mut line = format!("{} ms: {}", started.elapsed().as_millis(), pass.summary());
    for part in pass
        .created
        .iter()
        .chain(&pass.cleaned)
        .chain(&pass.problems)
    {
        line.push_str("; ");
        line.push_str(part);
    }
    log::append(LOG, &line);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scheduler {
    Launchd,
    Systemd,
}

/// The files that make the operating system run the timer.
#[derive(Debug)]
pub struct Timer {
    scheduler: Scheduler,
    /// The first one is the timer itself.
    pub files: Vec<(PathBuf, String)>,
}

impl Timer {
    /// The timer for this system, set to run `program`.
    pub fn new(program: &str) -> Result<Timer> {
        let scheduler = if cfg!(target_os = "macos") {
            Scheduler::Launchd
        } else {
            Scheduler::Systemd
        };
        let dir = |name: &str| {
            std::env::var_os(name)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        let home = dir("HOME").ok_or_else(|| Error::new("HOME is not set"))?;
        let place = match scheduler {
            Scheduler::Launchd => home.join("Library/LaunchAgents"),
            Scheduler::Systemd => dir("XDG_CONFIG_HOME")
                .unwrap_or_else(|| home.join(".config"))
                .join("systemd/user"),
        };
        // A scheduler starts programs with a bare environment. git needs the usual `PATH` to
        // find itself and filters such as git-lfs, and the snapshots have to go where the
        // hooks put theirs.
        let mut env = Vec::new();
        for name in ["HOME", "PATH", "XDG_STATE_HOME", "XDG_CONFIG_HOME"] {
            if let Some(value) = std::env::var_os(name) {
                let value = value
                    .into_string()
                    .map_err(|_| Error::new(format!("{name} is not valid UTF-8")))?;
                env.push((name, if name == "PATH" { tidy(&value) } else { value }));
            }
        }
        let odd = |text: &str| text.chars().any(char::is_control);
        if odd(program) || env.iter().any(|(_, value)| odd(value)) {
            return bail("a path wt-guard needs has a control character in it");
        }
        Ok(Timer {
            scheduler,
            files: files(scheduler, &place, program, &env),
        })
    }

    pub fn file(&self) -> &Path {
        &self.files[0].0
    }

    /// Whether every file is there with exactly this content.
    pub fn is_written(&self) -> bool {
        self.files
            .iter()
            .all(|(file, text)| fs::read(file).is_ok_and(|bytes| bytes == text.as_bytes()))
    }

    pub fn is_installed(&self) -> bool {
        self.file().symlink_metadata().is_ok()
    }

    /// Whether the scheduler knows the timer and will run it.
    pub fn is_running(&self) -> bool {
        match self.scheduler {
            Scheduler::Launchd => self
                .domain()
                .is_ok_and(|d| tool("launchctl", &["print", &format!("{d}/{LABEL}")]).is_ok()),
            Scheduler::Systemd => {
                tool("systemctl", &["--user", "is-active", "wt-guard.timer"]).is_ok()
            }
        }
    }

    /// launchd's name for this person's login session. The number is the owner of the file.
    fn domain(&self) -> Result<String> {
        Ok(format!("gui/{}", fs::metadata(self.file())?.uid()))
    }

    /// Writes the files and starts the timer. If it does not start, they are removed again.
    pub fn turn_on(&self) -> Result<()> {
        for (file, text) in &self.files {
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir).context(format!("cannot create {}", dir.display()))?;
            }
            fs::write(file, text).context(format!("cannot write {}", file.display()))?;
        }
        let started = match self.scheduler {
            Scheduler::Launchd => self.load(),
            Scheduler::Systemd => tool("systemctl", &["--user", "daemon-reload"]).and_then(|()| {
                tool("systemctl", &["--user", "enable", "wt-guard.timer"])?;
                // Also when it is running already, with the files as they were before.
                tool("systemctl", &["--user", "restart", "wt-guard.timer"])
            }),
        };
        if let Err(e) = started {
            let _ = self.turn_off();
            return bail(format!("the timer could not be started, so it is off: {e}"));
        }
        Ok(())
    }

    fn load(&self) -> Result<()> {
        let domain = self.domain()?;
        let file = self.file().to_string_lossy().into_owned();
        let _ = tool("launchctl", &["bootout", &format!("{domain}/{LABEL}")]);
        // launchd takes a moment to forget a job, and refuses the new one until it has.
        let mut tries = 0;
        loop {
            match tool("launchctl", &["bootstrap", &domain, &file]) {
                Err(_) if tries < 10 => tries += 1,
                done => return done,
            }
            thread::sleep(Duration::from_millis(200));
        }
    }

    /// Stops the timer and removes its files. Snapshots stay.
    pub fn turn_off(&self) -> Result<()> {
        let stopped = match self.scheduler {
            Scheduler::Launchd => self
                .domain()
                .and_then(|d| tool("launchctl", &["bootout", &format!("{d}/{LABEL}")])),
            Scheduler::Systemd => tool(
                "systemctl",
                &["--user", "disable", "--now", "wt-guard.timer"],
            ),
        };
        if let Err(e) = stopped
            && self.is_running()
        {
            return Err(e);
        }
        for (file, _) in &self.files {
            match fs::remove_file(file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    return Err(e).context(format!("cannot remove {}", file.display()));
                }
                _ => {}
            }
        }
        if self.scheduler == Scheduler::Systemd {
            let _ = tool("systemctl", &["--user", "daemon-reload"]);
        }
        Ok(())
    }
}

/// A `PATH` with each absolute directory once.
fn tidy(path: &str) -> String {
    let mut dirs: Vec<&str> = Vec::new();
    for dir in path.split(':') {
        if dir.starts_with('/') && !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs.join(":")
}

/// Runs one of the scheduler's own commands. Its first line of complaint is the error.
fn tool(program: &str, args: &[&str]) -> Result<()> {
    let out = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context(format!("cannot start {program}"))?;
    if out.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    let why = said.lines().find(|l| !l.trim().is_empty());
    bail(format!(
        "{program} {}: {}",
        args.join(" "),
        why.unwrap_or("failed without a reason").trim()
    ))
}

fn files(
    scheduler: Scheduler,
    place: &Path,
    program: &str,
    env: &[(&str, String)],
) -> Vec<(PathBuf, String)> {
    match scheduler {
        Scheduler::Launchd => {
            let string = |text: &str| {
                let text = text.replace('&', "&amp;").replace('<', "&lt;");
                format!("<string>{}</string>", text.replace('>', "&gt;"))
            };
            let vars: String = env
                .iter()
                .map(|(name, value)| format!("    <key>{name}</key>{}\n", string(value)))
                .collect();
            let text = format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>{}<string>timer</string><string>run</string></array>
  <key>EnvironmentVariables</key>
  <dict>
{vars}  </dict>
  <key>RunAtLoad</key><true/>
  <key>StartInterval</key><integer>{}</integer>
</dict>
</plist>
"#,
                string(program),
                EVERY_MINUTES * 60
            );
            vec![(place.join(format!("{LABEL}.plist")), text)]
        }
        Scheduler::Systemd => {
            let quoted = |text: &str| {
                let text = text.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{}\"", text.replace('%', "%%"))
            };
            let vars: String = env
                .iter()
                .map(|(name, value)| {
                    format!("Environment={}\n", quoted(&format!("{name}={value}")))
                })
                .collect();
            let service = format!(
                "[Unit]\nDescription=wt-guard: snapshot the known git worktrees\n\n\
                 [Service]\nType=oneshot\nExecStart={} timer run\n{vars}Nice=10\n",
                quoted(program).replace('$', "$$")
            );
            let timer = format!(
                "[Unit]\nDescription=wt-guard: every {EVERY_MINUTES} minutes\n\n\
                 [Timer]\nOnActiveSec=1s\nOnUnitActiveSec={EVERY_MINUTES}min\n\n\
                 [Install]\nWantedBy=timers.target\n"
            );
            vec![
                (place.join("wt-guard.timer"), timer),
                (place.join("wt-guard.service"), service),
            ]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env() -> Vec<(&'static str, String)> {
        vec![("PATH", "/a & b:/c<d>".to_string())]
    }

    #[test]
    fn launchd_gets_a_valid_file_whatever_the_paths_are() {
        let all = files(Scheduler::Launchd, Path::new("/L"), "/x/<wt> & co", &env());
        let [(file, text)] = all.as_slice() else {
            panic!("{all:?}")
        };
        assert_eq!(file, &PathBuf::from(format!("/L/{LABEL}.plist")));
        assert!(text.contains(
            "<array><string>/x/&lt;wt&gt; &amp; co</string><string>timer</string><string>run</string></array>"
        ));
        assert!(text.contains("<key>PATH</key><string>/a &amp; b:/c&lt;d&gt;</string>"));
        assert!(text.contains("<key>StartInterval</key><integer>600</integer>"));
    }

    #[test]
    fn systemd_gets_quoted_paths() {
        let vars = [("PATH", "/a b:/100%\"\\".to_string())];
        let all = files(Scheduler::Systemd, Path::new("/S"), "/x y/$wt%", &vars);
        assert_eq!(all[0].0, Path::new("/S/wt-guard.timer"));
        assert!(all[0].1.contains("\nOnUnitActiveSec=10min\n"));
        assert!(all[1].1.contains("\nExecStart=\"/x y/$$wt%%\" timer run\n"));
        assert!(
            all[1]
                .1
                .contains("\nEnvironment=\"PATH=/a b:/100%%\\\"\\\\\"\n"),
            "{}",
            all[1].1
        );
    }

    #[test]
    fn a_path_variable_is_tidied() {
        assert_eq!(tidy("/a:.:/b::/a:bin:/c"), "/a:/b:/c");
    }

    #[test]
    fn folders_that_need_permission_are_known() {
        let home = Path::new("/Users/u");
        for (path, expected) in [
            ("/Users/u/Documents/app/.git", true),
            ("/Users/u/Desktop/app/.git", true),
            ("/Users/u/Library/Mobile Documents/x", true),
            ("/Volumes/disk/app", true),
            ("/Users/u/Developer/app/.git", false),
            ("/Users/u/DocumentsOld/app", false),
            ("/Users/v/Documents/app", false),
        ] {
            assert_eq!(asks_permission(Path::new(path), home), expected, "{path}");
        }
    }

    #[test]
    fn a_step_that_hangs_is_left_behind() {
        let slow = || {
            thread::sleep(Duration::from_secs(30));
            Ok(())
        };
        let e = within(Duration::from_millis(20), slow).unwrap_err();
        assert_eq!(e.to_string(), "gave up after 1 s");
        assert_eq!(within(STEP, || Ok(7)).unwrap(), 7);
    }
}
