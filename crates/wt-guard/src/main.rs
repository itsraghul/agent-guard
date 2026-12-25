//! Command line for wt-guard. Exit codes: 0 done, 1 failed, 2 wrong usage.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use wt_guard::error::{Error, Result};
use wt_guard::repo::Worktree;
use wt_guard::snapshot::{self, Outcome};
use wt_guard::store::{self, Record};
use wt_guard::timer::{self, Timer};
use wt_guard::vault::{self, Vault};
use wt_guard::{gc, hook, init, log, registry, restore, util};

const USAGE: &str = "\
wt-guard: worktree insurance

usage:
  wt-guard snap [PATH] [--trigger NAME] [--max-file-mb N] [--no-vault] [--force] [--quiet]
      Snapshot the worktree containing PATH (default: the current directory).
      Gitignored files such as .env are copied to a private vault outside git.
      With --all instead of PATH: every worktree of every repository wt-guard was used in.
  wt-guard ls [--json]
      List snapshots in this repository, deleted worktrees first.
  wt-guard show ID
      Show what a snapshot holds and what it left out.
  wt-guard restore ID --to DIR [--branch NAME] [--dry-run]
      Recreate the worktree in DIR, which must be new or empty.
  wt-guard gc [--dry-run]
      Remove old snapshots of this repository, and saved ignored files that no snapshot
      needs any more. Kept: everything for a day, then the last of each hour for a week and
      of each day for 30 days, and always the last 20 of every worktree.
  wt-guard init [--dry-run] [--yes]
      Add wt-guard to Claude Code's hooks, so that snapshots are taken automatically.
      Shows the change and asks first; --yes does not ask, --dry-run only shows it.
  wt-guard timer on [--dry-run] [--yes] | off | status
      Run a snapshot of all worktrees every 10 minutes and a cleanup once a day.
      `on` says what it sets up and asks first; `status` shows the last run.
  wt-guard hook claude
      For Claude Code's hook settings. Reads the hook input on standard input and
      snapshots when the event calls for it. Always exits 0 and prints nothing.
  wt-guard --version | --help

A snapshot is an ordinary commit. Without wt-guard, `git worktree add DIR COMMIT` or
`git stash apply COMMIT` brings it back.";

enum Failure {
    Usage(String),
    Other(Error),
}

impl From<Error> for Failure {
    fn from(e: Error) -> Failure {
        Failure::Other(e)
    }
}

fn usage<T>(msg: impl Into<String>) -> std::result::Result<T, Failure> {
    Err(Failure::Usage(msg.into()))
}

fn main() -> ExitCode {
    match run(std::env::args_os().skip(1).collect()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(msg)) => {
            eprintln!("wt-guard: {msg}\n\n{USAGE}");
            ExitCode::from(2)
        }
        Err(Failure::Other(e)) => {
            eprintln!("wt-guard: {e}");
            ExitCode::from(1)
        }
    }
}

fn run(mut argv: Vec<OsString>) -> std::result::Result<(), Failure> {
    if argv.is_empty() {
        return usage("no command given");
    }
    let command = argv.remove(0);
    let args = Args { rest: argv };
    match command.to_str() {
        Some("snap") => cmd_snap(args),
        Some("ls") => cmd_ls(args),
        Some("show") => cmd_show(args),
        Some("restore") => cmd_restore(args),
        Some("gc") => cmd_gc(args),
        Some("init") => cmd_init(args),
        Some("timer") => cmd_timer(args),
        Some("hook") => {
            cmd_hook(args);
            Ok(())
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some("--version" | "-V") => {
            println!("wt-guard {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        _ => usage(format!("unknown command '{}'", command.to_string_lossy())),
    }
}

/// Arguments left to parse. Each accessor removes what it finds; `finish` rejects the rest.
struct Args {
    rest: Vec<OsString>,
}

impl Args {
    fn flag(&mut self, name: &str) -> bool {
        match self
            .rest
            .iter()
            .position(|a| a.as_os_str() == OsStr::new(name))
        {
            Some(i) => {
                self.rest.remove(i);
                true
            }
            None => false,
        }
    }

    /// `--name VALUE` or `--name=VALUE`.
    fn value(&mut self, name: &str) -> std::result::Result<Option<OsString>, Failure> {
        let prefix = format!("{name}=");
        for i in 0..self.rest.len() {
            let arg = self.rest[i].to_string_lossy().into_owned();
            if arg == name {
                if i + 1 >= self.rest.len() {
                    return usage(format!("{name} needs a value"));
                }
                self.rest.remove(i);
                return Ok(Some(self.rest.remove(i)));
            }
            if let Some(value) = arg.strip_prefix(&prefix) {
                self.rest.remove(i);
                return Ok(Some(OsString::from(value)));
            }
        }
        Ok(None)
    }

    fn positional(&mut self) -> Option<OsString> {
        let i = self
            .rest
            .iter()
            .position(|a| !a.to_string_lossy().starts_with('-'))?;
        Some(self.rest.remove(i))
    }

    fn finish(self) -> std::result::Result<(), Failure> {
        match self.rest.first() {
            Some(extra) => usage(format!("unexpected argument '{}'", extra.to_string_lossy())),
            None => Ok(()),
        }
    }
}

fn here() -> Result<Worktree> {
    Worktree::discover(&std::env::current_dir()?)
}

fn cmd_snap(mut args: Args) -> std::result::Result<(), Failure> {
    let trigger = args
        .value("--trigger")?
        .map(|t| t.to_string_lossy().into_owned());
    let max_file_bytes = match args.value("--max-file-mb")? {
        Some(v) => match v.to_string_lossy().parse::<u64>() {
            Ok(mb) => mb.saturating_mul(1024 * 1024),
            Err(_) => return usage("--max-file-mb needs a whole number"),
        },
        None => snapshot::DEFAULT_MAX_FILE_BYTES,
    };
    let force = args.flag("--force");
    let no_vault = args.flag("--no-vault");
    let quiet = args.flag("--quiet");
    let all = args.flag("--all");
    let path = args.positional().map(PathBuf::from);
    args.finish()?;

    let opts = snapshot::Options {
        trigger: trigger.unwrap_or_else(|| "manual".to_string()),
        max_file_bytes,
        force,
        vault: (!no_vault).then(vault::Limits::default),
        ..snapshot::Options::default()
    };
    if all {
        if path.is_some() {
            return usage("--all and a path do not go together");
        }
        return snap_all(&opts, quiet);
    }
    let wt = match path {
        Some(path) => Worktree::discover(&path)?,
        None => here()?,
    };
    let outcome = snapshot::snapshot(&wt, &opts)?;
    if quiet {
        return Ok(());
    }
    match outcome {
        Outcome::Created(c) => {
            println!(
                "snapshot {}: {} changed file(s) in {}",
                c.id,
                c.changed,
                wt.top.display()
            );
            if c.index_state != snapshot::IndexState::Clean {
                println!("  index: {}", c.index_state.as_str());
            }
            for s in &c.skipped {
                println!("  not captured: {s}");
            }
            match c.vault {
                Some((files, 0)) => println!("  ignored files: {files} saved"),
                Some((files, left)) => println!(
                    "  ignored files: {files} saved, {left} left out (`wt-guard show {}` lists them)",
                    c.id
                ),
                None => {}
            }
            for note in &c.notes {
                println!("  note: {note}");
            }
        }
        Outcome::Unchanged { id } => println!("unchanged since {id}"),
        Outcome::Busy => println!("skipped: another snapshot of this worktree is running"),
    }
    Ok(())
}

fn snap_all(opts: &snapshot::Options, quiet: bool) -> std::result::Result<(), Failure> {
    let pass = timer::pass(opts, false);
    if !quiet {
        for created in &pass.created {
            println!("snapshot {created}");
        }
        println!("{}", pass.summary());
    }
    for problem in &pass.problems {
        eprintln!("wt-guard: {problem}");
    }
    match pass.problems.len() {
        0 => Ok(()),
        n => Err(Error::new(format!("{n} problem(s); everything else was snapshotted")).into()),
    }
}

fn cmd_timer(mut args: Args) -> std::result::Result<(), Failure> {
    let dry_run = args.flag("--dry-run");
    let yes = args.flag("--yes");
    let what = args.positional();
    args.finish()?;
    let what = what.as_deref().and_then(OsStr::to_str);
    if (dry_run || yes) && what != Some("on") {
        return usage("--dry-run and --yes are for `wt-guard timer on`");
    }
    match what {
        Some("on") => timer_on(dry_run, yes),
        Some("off") => {
            let timer = Timer::new(&init::program()?)?;
            if !timer.is_installed() {
                println!("the timer is already off");
                return Ok(());
            }
            timer.turn_off()?;
            println!("the timer is off; the snapshots stay");
            Ok(())
        }
        Some("status") => timer_status(),
        // For the scheduler.
        Some("run") => {
            timer::run();
            Ok(())
        }
        _ => usage("timer needs on, off or status"),
    }
}

fn timer_on(dry_run: bool, yes: bool) -> std::result::Result<(), Failure> {
    let timer = Timer::new(&init::program()?)?;
    if timer.is_written() && timer.is_running() {
        println!("already on: {}", timer.file().display());
        return Ok(());
    }
    println!(
        "Every {} minutes, wt-guard will snapshot each worktree of the repositories it was used in",
        timer::EVERY_MINUTES
    );
    println!(
        "({} so far). An unchanged worktree gets no new snapshot.",
        registry::known().len()
    );
    println!(
        "Once a day it removes old snapshots, as `wt-guard gc` does: everything stays for a day,"
    );
    println!(
        "then the last of each hour for a week and of each day for 30 days, and always the last 20."
    );
    if cfg!(target_os = "macos") {
        println!(
            "Repositories in Desktop, Documents, Downloads, iCloud or on other disks are left out,"
        );
        println!("because macOS would ask you for permission.");
    }
    if timer.is_installed() {
        println!("The timer is set up already, with other settings; this replaces them.");
    }
    println!();
    for (file, text) in &timer.files {
        println!(
            "It writes {}{}",
            file.display(),
            if dry_run { ":" } else { "" }
        );
        if dry_run {
            println!("\n{text}");
        }
    }
    if dry_run {
        println!("nothing was changed; `wt-guard timer on` does it");
        return Ok(());
    }
    if !yes && !agreed("Turn the timer on?")? {
        println!("nothing was changed");
        return Ok(());
    }
    timer.turn_on()?;
    println!("the timer is on; the first run is now, and `wt-guard timer status` shows it");
    Ok(())
}

fn timer_status() -> std::result::Result<(), Failure> {
    let timer = Timer::new(&init::program()?)?;
    let file = timer.file().display();
    match (timer.is_installed(), timer.is_running()) {
        (false, _) => println!("timer     off; `wt-guard timer on` turns it on"),
        (true, true) => println!(
            "timer     on, every {} minutes ({file})",
            timer::EVERY_MINUTES
        ),
        (true, false) => {
            println!(
                "timer     NOT RUNNING, although {file} is there; `wt-guard timer on` starts it"
            );
        }
    }
    println!(
        "last run  {}",
        log::last(timer::LOG).unwrap_or_else(|| "none yet".to_string())
    );
    let known = registry::known();
    if known.is_empty() {
        println!("watched   no repositories yet; the first snapshot in one adds it");
    } else {
        println!("watched   {} repositories", known.len());
    }
    for k in &known {
        let note = if timer::is_protected(k) {
            "  (left out: macOS would ask for permission)"
        } else if !k.exists() {
            "  (not there now)"
        } else {
            ""
        };
        println!("  {}{note}", k.name().display());
    }
    Ok(())
}

/// Asks a yes-or-no question. Without a terminal there is nobody to say yes.
fn agreed(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Err(Error::new(
            "nothing was changed: there is nobody to ask; run it in a terminal, or with --yes",
        ));
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    Ok(init::is_yes(&answer))
}

/// Never fails, whatever it is given: an agent treats exit status 2 from a hook as "block
/// this command" or "do not stop yet", and a typo in a settings file must not do that.
fn cmd_hook(mut args: Args) {
    let agent = args.positional();
    match agent.as_deref().and_then(OsStr::to_str) {
        Some("claude") => {
            let mut input = Vec::new();
            // Hook input is a small JSON object. The limit is against a caller gone wrong.
            let _ = std::io::stdin()
                .take(8 * 1024 * 1024)
                .read_to_end(&mut input);
            hook::claude(&input);
        }
        other => eprintln!(
            "wt-guard: unknown hook '{}'; the only one so far is `wt-guard hook claude`",
            other.unwrap_or("")
        ),
    }
}

fn cmd_ls(mut args: Args) -> std::result::Result<(), Failure> {
    let json = args.flag("--json");
    args.finish()?;
    let wt = here()?;
    let mut records = store::list(&wt.git(), None, None)?;
    // Deleted worktrees first: that is what someone who just lost work is looking for.
    // Then newest first, by the ref name's own timestamp: it is finer than a commit time.
    records.sort_by(|a, b| {
        (a.worktree_present(), std::cmp::Reverse(a.stamp()))
            .cmp(&(b.worktree_present(), std::cmp::Reverse(b.stamp())))
    });

    if json {
        let items: Vec<String> = records.iter().map(json_record).collect();
        println!("[{}]", items.join(",\n "));
        return Ok(());
    }
    if records.is_empty() {
        println!("no snapshots in this repository yet; run `wt-guard snap`");
        return Ok(());
    }
    let now = util::now_secs();
    let root = wt.repo_root();
    let mut rows = vec![
        [
            "ID", "WHEN", "WORKTREE", "TRIGGER", "FILES", "IGNORED", "STATUS",
        ]
        .map(String::from),
    ];
    for r in &records {
        rows.push([
            r.id(),
            util::ago(now, r.time),
            r.worktree()
                .map(|p| util::display_path(&p, root))
                .unwrap_or_else(|| r.slug.clone()),
            r.trailer("Trigger").unwrap_or("-").to_string(),
            r.trailer("Changed").unwrap_or("-").to_string(),
            r.trailer("Vault-Files").unwrap_or("-").to_string(),
            if r.worktree_present() {
                "present"
            } else {
                "worktree MISSING"
            }
            .to_string(),
        ]);
    }
    let mut widths = [0usize; 7];
    for row in &rows {
        for (w, cell) in widths.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(widths)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    Ok(())
}

fn json_record(r: &Record) -> String {
    let text = |key: &str| util::json_string(r.trailer(key).unwrap_or(""));
    let number = |key: &str| {
        r.trailer(key)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    format!(
        "{{\"id\":{},\"commit\":{},\"ref\":{},\"time\":{},\"worktree\":{},\"worktree_present\":{},\"branch\":{},\"head\":{},\"trigger\":{},\"changed\":{},\"skipped\":{},\"ignored_saved\":{},\"ignored_left_out\":{},\"index_state\":{}}}",
        util::json_string(&r.id()),
        util::json_string(&r.commit),
        util::json_string(&r.refname),
        util::json_string(&util::utc_iso(r.time)),
        text("Worktree"),
        r.worktree_present(),
        text("Branch"),
        text("Head"),
        text("Trigger"),
        number("Changed"),
        number("Skipped"),
        number("Vault-Files"),
        number("Vault-Left"),
        text("Index-State"),
    )
}

fn cmd_show(mut args: Args) -> std::result::Result<(), Failure> {
    let Some(id) = args.positional() else {
        return usage("show needs a snapshot id");
    };
    args.finish()?;
    let wt = here()?;
    let git = wt.git();
    let r = store::find(&git, &id.to_string_lossy())?;
    let field = |key: &str| r.trailer(key).unwrap_or("-").to_string();

    println!("snapshot  {}", r.id());
    println!("commit    {}", r.commit);
    println!("ref       {}", r.refname);
    println!(
        "taken     {} ({}), trigger {}",
        util::utc_iso(r.time),
        util::ago(util::now_secs(), r.time),
        field("Trigger")
    );
    println!(
        "worktree  {} ({})",
        field("Worktree"),
        if r.worktree_present() {
            "present"
        } else {
            "MISSING"
        }
    );
    println!("branch    {} at {}", field("Branch"), field("Head"));
    println!("index     {}", field("Index-State"));
    if let Some(what) = r.trailer("In-Progress") {
        println!("ongoing   {what}");
    }

    let head = r.trailer("Head").filter(|h| *h != "none");
    let files = match head {
        Some(head) => git.text(["diff-tree", "-r", "--name-status", head, &r.commit])?,
        None => git.text(["ls-tree", "-r", "--name-only", &r.commit])?,
    };
    println!("\nchanged against HEAD ({}):", field("Changed"));
    for line in files.lines() {
        println!("  {line}");
    }
    let skipped = r.section("Not captured:");
    if !skipped.is_empty() {
        println!("\nnot captured:");
        for line in skipped {
            println!("  {line}");
        }
    }
    if let Some(id) = r.trailer("Vault") {
        show_ignored(&wt, id, &field("Vault-Files"));
    }
    for line in r.section("Notes:") {
        println!("\nnote: {line}");
    }
    println!("\nrestore:  wt-guard restore {} --to DIR", r.id());
    println!("or, with plain git:  git worktree add DIR {}", r.commit);
    Ok(())
}

/// The ignored files a snapshot saved to the vault, and the ones it left out.
fn show_ignored(wt: &Worktree, id: &str, saved: &str) {
    let manifest = wt.state_dir().and_then(|state| Vault::at(&state).load(id));
    match manifest {
        Ok(Some(manifest)) => {
            println!("\nignored files saved ({}):", manifest.items.len());
            for item in &manifest.items {
                let path = String::from_utf8_lossy(item.path());
                match item {
                    vault::Item::File { size, mode, .. } => {
                        println!("  {path}  ({}, mode {mode:o})", vault::human(*size));
                    }
                    vault::Item::Link { target, .. } => {
                        println!("  {path} -> {}", String::from_utf8_lossy(target));
                    }
                }
            }
            if !manifest.left.is_empty() {
                println!("\nignored, not saved:");
                for left in &manifest.left {
                    println!("  {left}");
                }
            }
        }
        Ok(None) => {
            println!("\nignored files: {saved} were saved, but the vault is not on this machine")
        }
        Err(e) => println!("\nignored files: the vault cannot be read ({e})"),
    }
}

fn cmd_restore(mut args: Args) -> std::result::Result<(), Failure> {
    let to = args.value("--to")?;
    let branch = args
        .value("--branch")?
        .map(|b| b.to_string_lossy().into_owned());
    let dry_run = args.flag("--dry-run");
    let Some(id) = args.positional() else {
        return usage("restore needs a snapshot id");
    };
    args.finish()?;
    let Some(to) = to else {
        return usage("restore needs --to DIR");
    };

    let wt = here()?;
    let record = store::find(&wt.git(), &id.to_string_lossy())?;
    let opts = restore::Options {
        to: PathBuf::from(to),
        branch,
        dry_run,
    };
    for line in restore::restore(&wt, &record, &opts)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_gc(mut args: Args) -> std::result::Result<(), Failure> {
    let dry_run = args.flag("--dry-run");
    args.finish()?;
    let wt = here()?;
    let now = util::now_secs();
    let report = gc::gc(&wt, now, dry_run)?;

    let root = wt.repo_root();
    let (remove, keep) = if dry_run {
        ("would remove", "would keep")
    } else {
        ("removed", "kept")
    };
    for r in &report.removed {
        let of = r
            .worktree()
            .map(|p| util::display_path(&p, root))
            .unwrap_or_else(|| r.slug.clone());
        println!("  {}  {}  {of}", r.id(), util::ago(now, r.time));
    }
    println!(
        "{remove} {} snapshot(s), {keep} {}",
        report.removed.len(),
        report.kept
    );
    let vault = &report.vault;
    if vault.files > 0 {
        println!(
            "{remove} {} saved ignored file(s) that no snapshot needs ({})",
            vault.files,
            vault::human(vault.bytes)
        );
    }
    if vault.orphans > 0 {
        println!(
            "note: {} set(s) of saved ignored files belong to no snapshot; each is removed {} days after its last use",
            vault.orphans,
            vault::ORPHAN_DAYS
        );
    }
    for problem in &report.problems {
        println!("note: {problem}");
    }
    if dry_run {
        println!("nothing was changed; `wt-guard gc` does it");
    } else if !report.removed.is_empty() {
        println!("git frees their space the next time it cleans up (`git gc`)");
    }
    Ok(())
}

fn cmd_init(mut args: Args) -> std::result::Result<(), Failure> {
    let dry_run = args.flag("--dry-run");
    let yes = args.flag("--yes");
    args.finish()?;
    let plan = init::plan(&init::claude_settings()?, &init::hook_command()?)?;
    let file = plan.file.display();

    if plan.is_empty() {
        println!("already set up: Claude Code calls wt-guard from {file}");
        note_disabled(&plan);
        return Ok(());
    }
    println!("wt-guard adds this to {file}:\n");
    println!("{}\n", plan.preview());
    if !plan.present.is_empty() {
        println!(
            "already there and left as it is: {}",
            plan.present.join(", ")
        );
    }
    println!("Everything else in the file stays as it is.");
    note_disabled(&plan);
    if dry_run {
        println!("nothing was changed; `wt-guard init` does it");
        return Ok(());
    }
    if !yes && !agreed(&format!("Add {} hook(s)?", plan.count()))? {
        println!("nothing was changed");
        return Ok(());
    }
    let backup = init::apply(&plan)?;
    println!("added {} hook(s) to {file}", plan.count());
    if let Some(backup) = backup {
        println!("the file as it was: {}", backup.display());
    }
    println!(
        "Claude Code normally picks this up by itself; after a session's next turn, `wt-guard ls` shows a snapshot"
    );
    println!(
        "`wt-guard timer on` adds a snapshot every {} minutes",
        timer::EVERY_MINUTES
    );
    Ok(())
}

fn note_disabled(plan: &init::Plan) {
    if plan.disabled {
        println!(
            "note: \"disableAllHooks\" is true in this file, so Claude Code runs no hooks until that is removed"
        );
    }
}
