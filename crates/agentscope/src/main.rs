//! Command line for agentscope.

use agentscope::brand;
use std::ffi::OsString;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    match args.first().and_then(|a| a.to_str()) {
        Some("--help" | "-h" | "help") => println!("{}", brand::USAGE),
        Some("--version" | "-V") => println!("{}", brand::VERSION),
        _ => return on_this_system(&args),
    }
    ExitCode::SUCCESS
}

#[cfg(not(target_os = "macos"))]
fn on_this_system(_: &[OsString]) -> ExitCode {
    eprintln!("{}: works on macOS only so far", brand::NAME);
    ExitCode::from(1)
}

#[cfg(target_os = "macos")]
fn on_this_system(args: &[OsString]) -> ExitCode {
    match macos::command(args) {
        Ok(code) => ExitCode::from(code),
        Err(macos::Failure::Usage(e)) => {
            eprintln!("{}: {e}\n\n{}", brand::NAME, brand::USAGE);
            ExitCode::from(2)
        }
        Err(macos::Failure::Other(e)) => {
            eprintln!("{}: {e}", brand::NAME);
            ExitCode::from(1)
        }
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use agentscope::ledger::{self, Ledger};
    use agentscope::monitor::{self, Order};
    use agentscope::platform;
    use agentscope::{brand, launch, sweep};
    use serde_json::{Value, json};
    use std::ffi::OsString;
    use std::time::Duration;

    #[derive(Debug)]
    pub enum Failure {
        Usage(String),
        Other(String),
    }

    impl From<String> for Failure {
        fn from(e: String) -> Failure {
            Failure::Other(e)
        }
    }

    fn usage<T>(message: impl Into<String>) -> Result<T, Failure> {
        Err(Failure::Usage(message.into()))
    }

    pub fn command(args: &[OsString]) -> Result<u8, Failure> {
        let Some((command, rest)) = args.split_first() else {
            return usage("no command given");
        };
        match command.to_str() {
            Some("run") => {
                let run = parse_run(rest)?;
                Ok(launch::run(run.agent, run.keep, run.grace))
            }
            Some("ps") => {
                let (flags, _) = options(rest, &["--all", "--json"], 0)?;
                ps(flags[0], flags[1])
            }
            Some("show") => {
                let (_, words) = options(rest, &[], 1)?;
                show(&find(&words[0])?);
                Ok(0)
            }
            Some("stop") => {
                let (_, words) = options(rest, &[], 1)?;
                let ledger = sweep::stop(find(&words[0])?)?;
                show(&ledger);
                Ok(0)
            }
            Some("sweep") => {
                let (flags, _) = options(rest, &["--dry-run"], 0)?;
                let done = sweep::sweep(flags[0])?;
                if done.is_empty() {
                    println!("nothing to clean up");
                }
                for ledger in &done {
                    show(ledger);
                }
                if flags[0] && !done.is_empty() {
                    println!("nothing was changed; `{} sweep` does it", brand::NAME);
                }
                Ok(0)
            }
            // Started by `run`, see `launch`.
            Some("__detach") => match Order::from_args(rest) {
                Some(order) => Ok(monitor::detach(&order).map(|()| 0)?),
                None => usage("not meant to be run by hand"),
            },
            Some("__watch") => {
                let between = rest.first().and_then(|a| a.to_str()?.parse().ok());
                match (between, rest.get(1..).and_then(Order::from_args)) {
                    (Some(between), Some(order)) => monitor::watch(between, order),
                    _ => return usage("not meant to be run by hand"),
                }
                Ok(0)
            }
            _ => usage(format!("unknown command '{}'", command.to_string_lossy())),
        }
    }

    #[derive(Debug)]
    struct Run<'a> {
        agent: &'a [OsString],
        keep: Vec<String>,
        grace: Duration,
    }

    /// Everything after `--` belongs to the agent, whatever it looks like.
    fn parse_run(args: &[OsString]) -> Result<Run<'_>, Failure> {
        let mut keep = Vec::new();
        let mut grace = Duration::from_secs(2);
        let mut at = 0;
        while let Some(arg) = args.get(at) {
            let value = || args.get(at + 1).and_then(|v| v.to_str());
            match arg.to_str() {
                Some("--") => {
                    let agent = &args[at + 1..];
                    if agent.is_empty() {
                        return usage("no agent given after --");
                    }
                    return Ok(Run { agent, keep, grace });
                }
                Some("--keep") => match value() {
                    Some(path) if path.contains('/') => {
                        return usage("--keep needs a program's name, not a path");
                    }
                    Some(name) if !name.is_empty() && name != "--" => keep.push(name.to_string()),
                    _ => return usage("--keep needs the name of a program"),
                },
                Some("--grace") => match value().and_then(duration) {
                    Some(time) => grace = time,
                    None => return usage("--grace needs a time such as 2s or 500ms"),
                },
                _ => return usage(format!("put -- before '{}'", arg.to_string_lossy())),
            }
            at += 2;
        }
        usage("run needs -- and the agent's command")
    }

    fn duration(text: &str) -> Option<Duration> {
        let (number, unit) = match text.strip_suffix("ms") {
            Some(number) => (number, 1),
            None => (text.strip_suffix('s')?, 1000),
        };
        let number: u64 = number.parse().ok()?;
        number.checked_mul(unit).map(Duration::from_millis)
    }

    /// Which of `flags` were given, and exactly `words` other arguments.
    fn options(
        args: &[OsString],
        flags: &[&str],
        words: usize,
    ) -> Result<(Vec<bool>, Vec<String>), Failure> {
        let mut given = vec![false; flags.len()];
        let mut rest = Vec::new();
        for arg in args {
            let arg = arg.to_string_lossy().into_owned();
            match flags.iter().position(|f| *f == arg) {
                Some(i) => given[i] = true,
                None if arg.starts_with('-') || rest.len() == words => {
                    return usage(format!("unexpected argument '{arg}'"));
                }
                None => rest.push(arg),
            }
        }
        if rest.len() < words {
            return usage("a session id is missing");
        }
        Ok((given, rest))
    }

    fn find(id: &str) -> Result<Ledger, Failure> {
        let wanted = id.to_ascii_uppercase();
        let mut hits: Vec<Ledger> = ledger::all()?
            .into_iter()
            .filter(|l| l.session.to_ascii_uppercase().ends_with(&wanted))
            .collect();
        match hits.len() {
            1 => Ok(hits.remove(0)),
            0 => Err(Failure::Other(format!(
                "no session {id}; see `{} ps --all`",
                brand::NAME
            ))),
            n => Err(Failure::Other(format!(
                "{id} matches {n} sessions; give more characters"
            ))),
        }
    }

    /// The last characters are random. The first ones are the time, and much the same in all
    /// sessions of a day.
    fn short(ledger: &Ledger) -> &str {
        &ledger.session[ledger.session.len().saturating_sub(8)..]
    }

    fn state(ledger: &Ledger) -> &'static str {
        match (
            ledger.ended.is_some(),
            ledger.agent_alive(),
            ledger.monitor_alive(),
        ) {
            (true, _, _) => "ended",
            (_, true, true) => "running",
            (_, false, true) => "stopping",
            (_, true, false) => "NOT WATCHED",
            (_, false, false) => "AGENT GONE, to be swept",
        }
    }

    /// What is still running of the recorded processes, with their memory.
    fn alive(ledger: &Ledger) -> Vec<(&ledger::Recorded, u64)> {
        if !ledger.is_this_boot() {
            return Vec::new();
        }
        ledger
            .processes
            .iter()
            .filter(|p| p.now().is_some())
            .map(|p| (p, platform::memory(p.identity.pid).unwrap_or(0)))
            .collect()
    }

    fn ps(all: bool, as_json: bool) -> Result<u8, Failure> {
        let ledgers: Vec<Ledger> = ledger::all()?
            .into_iter()
            .filter(|l| all || l.ended.is_none())
            .collect();
        if as_json {
            let list: Vec<Value> = ledgers
                .iter()
                .map(|l| {
                    let mut v = l.to_json();
                    let alive = alive(l);
                    v["state"] = json!(state(l));
                    v["memory_bytes"] = json!(alive.iter().map(|(_, m)| m).sum::<u64>());
                    v["running_processes"] = json!(alive.len());
                    v
                })
                .collect();
            println!("{:#}", Value::from(list));
            return Ok(0);
        }
        if ledgers.is_empty() {
            println!("no sessions; start one with `{} run -- AGENT`", brand::NAME);
            return Ok(0);
        }
        let mut rows = vec![
            [
                "ID",
                "AGENT",
                "STARTED",
                "PROCESSES",
                "MEMORY",
                "STATE",
                "DIRECTORY",
            ]
            .map(String::from),
        ];
        for l in &ledgers {
            let alive = alive(l);
            rows.push([
                short(l).to_string(),
                l.agent_name.clone(),
                format!("{} ago", age(ledger::now().saturating_sub(l.started))),
                alive.len().to_string(),
                size(alive.iter().map(|(_, m)| m).sum()),
                state(l).to_string(),
                l.cwd.clone(),
            ]);
        }
        print_table(&rows);
        Ok(0)
    }

    fn print_table<const N: usize>(rows: &[[String; N]]) {
        let mut widths = [0; N];
        for row in rows {
            for (w, cell) in widths.iter_mut().zip(row) {
                *w = (*w).max(cell.chars().count());
            }
        }
        for row in rows {
            let cells: Vec<String> = row
                .iter()
                .zip(widths)
                .map(|(cell, w)| format!("{cell:<w$}"))
                .collect();
            println!("{}", cells.join("  ").trim_end());
        }
    }

    fn show(ledger: &Ledger) {
        println!(
            "{}  {} in {}: {}",
            ledger.session,
            ledger.agent_name,
            ledger.cwd,
            state(ledger)
        );
        if let Some(ended) = &ledger.ended {
            println!(
                "  ended {}: {}",
                ended["at"].as_str().unwrap_or("-"),
                ended["reason"].as_str().unwrap_or("-")
            );
            let stopped = ended["stopped"].as_array().map_or(&[][..], Vec::as_slice);
            if stopped.is_empty() {
                println!("  nothing had to be stopped");
            }
            for s in stopped {
                println!(
                    "  stopped {} ({}) with SIG{}",
                    s["name"].as_str().unwrap_or("-"),
                    s["pid"],
                    s["signal"].as_str().unwrap_or("-")
                );
            }
            for problem in ended["problems"].as_array().into_iter().flatten() {
                println!("  problem: {}", problem.as_str().unwrap_or("-"));
            }
        }
        for (p, memory) in alive(ledger) {
            println!(
                "  {:>7}  {:>8}  {}{}",
                p.identity.pid,
                size(memory),
                p.name,
                if p.kept { "  (kept)" } else { "" }
            );
        }
    }

    fn age(seconds: u64) -> String {
        match seconds {
            0..60 => format!("{seconds} s"),
            60..3_600 => format!("{} min", seconds / 60),
            3_600..172_800 => format!("{} h", seconds / 3_600),
            _ => format!("{} d", seconds / 86_400),
        }
    }

    fn size(bytes: u64) -> String {
        match bytes {
            0..1_048_576 => format!("{} KB", bytes / 1024),
            1_048_576..1_073_741_824 => format!("{} MB", bytes / 1_048_576),
            _ => format!("{:.1} GB", bytes as f64 / 1_073_741_824.0),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn args(text: &str) -> Vec<OsString> {
            text.split(' ').map(Into::into).collect()
        }

        #[test]
        fn everything_after_the_dashes_is_the_agents() {
            let given = args("--keep a --grace 500ms --keep b -- claude --keep c -- -x");
            let run = parse_run(&given).unwrap();
            assert_eq!(run.agent, args("claude --keep c -- -x"));
            assert_eq!(run.keep, ["a", "b"]);
            assert_eq!(run.grace, Duration::from_millis(500));
        }

        #[test]
        fn a_command_line_that_is_not_clear_runs_nothing() {
            for bad in [
                "claude",
                "--",
                "--keep -- claude",
                "--keep",
                "--keep /usr/bin/x -- claude",
                "--grace 5 -- claude",
                "--grace -1s -- claude",
                "--grace 99999999999999999s -- claude",
                "--unknown -- claude",
            ] {
                let bad_args = args(bad);
                assert!(
                    matches!(parse_run(&bad_args), Err(Failure::Usage(_))),
                    "{bad}"
                );
            }
        }

        #[test]
        fn sizes_and_ages_read_naturally() {
            assert_eq!(size(1_932_735_283), "1.8 GB");
            assert_eq!(size(5_242_880), "5 MB");
            assert_eq!((age(59), age(7_300)), ("59 s".into(), "2 h".into()));
        }
    }
}
