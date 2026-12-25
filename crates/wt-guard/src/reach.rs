//! What a destructive command could reach: the paths it was given, and from where.
//!
//! [`crate::danger`] decides that a command is destructive. This module reads the command again,
//! more like a shell does, to find what it is aimed at. Only the arguments of the destructive
//! command itself count. A word elsewhere in the line is not a target: `cd .. && rm -rf x` is
//! about `x`, and taking the `..` for one meant a snapshot of every repository in that
//! directory.
//!
//! It follows `cd`, subshells, scripts in quotes, `$(…)`, variables set in the same command,
//! `for` loops, braces and wildcards. When the target cannot be read, it falls back to where
//! the names most likely come from (what is piped in, the paths given to `find`) and to the
//! directory the command runs in. It does not guess further: the hook always snapshots the
//! worktree the session is in, and the snapshot after each turn covers the rest.

use crate::danger::{self, Rule};
use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Something a destructive command was pointed at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// Absolute, without `.` or `..`. It can hold wildcards, see [`on_disk`].
    pub path: PathBuf,
    /// Whether everything below the path goes too, and with it any worktree there.
    pub sweeps: bool,
}

#[derive(Debug, Default)]
pub struct Reach {
    pub targets: Vec<Target>,
    /// What `git worktree remove` was given: git also takes the end of a worktree's path.
    pub names: Vec<String>,
}

/// The parts of the outside world the reading depends on.
pub struct World<'a> {
    pub home: Option<PathBuf>,
    pub is_dir: &'a dyn Fn(&Path) -> bool,
}

/// More than this from one command is not worth a look each.
const MAX_TARGETS: usize = 256;
/// Values one word can stand for, and directories a command can be in.
const MAX_VALUES: usize = 64;
/// Scripts within scripts.
const MAX_DEPTH: usize = 6;
/// Entries looked at for one wildcard.
const MAX_ENTRIES: usize = 1_000;

pub fn reach(command: &str, cwd: &Path, world: &World) -> Reach {
    let mut out = Reach::default();
    let mut shell = Shell {
        dirs: vec![cwd.to_path_buf()],
        seen: vec![cwd.to_path_buf()],
        vars: HashMap::new(),
    };
    read(command, &mut shell, world, &mut out, 0);
    out.targets.truncate(MAX_TARGETS);
    out
}

/// What is known about the shell at some point in the command.
#[derive(Clone)]
struct Shell {
    /// Where it can be. More than one when a `cd` may or may not have worked.
    dirs: Vec<PathBuf>,
    /// Everywhere it has been, for `cd -` and `popd`.
    seen: Vec<PathBuf>,
    /// Variables set in the command. `None` for a value that cannot be known.
    vars: HashMap<String, Option<Vec<String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Word {
    text: String,
    quoted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Token {
    Word(Word),
    Pipe,
    /// `;`, `&`, `&&`, `||`, a line end.
    End,
    Open,
    Close,
}

fn read(text: &str, shell: &mut Shell, world: &World, out: &mut Reach, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    let mut outer: Vec<Shell> = Vec::new();
    let mut words: Vec<Word> = Vec::new();
    // Words of the commands whose output is piped into this one. Inside a loop they stay, for
    // `ls | while read d; do rm -r "$d"; done`.
    let mut piped: Vec<String> = Vec::new();
    let mut loops = 0usize;
    for token in lex(text).into_iter().chain([Token::End]) {
        let token = match token {
            Token::Word(word) => {
                words.push(word);
                continue;
            }
            other => other,
        };
        let simple = std::mem::take(&mut words);
        run(&simple, &piped, &mut loops, shell, world, out, depth);
        match token {
            Token::Pipe => piped.extend(simple.into_iter().flat_map(|w| plain_words(&w.text))),
            Token::Open => outer.push(shell.clone()),
            Token::Close => {
                // What a subshell changed ends with it.
                if let Some(before) = outer.pop() {
                    *shell = before;
                }
            }
            _ if loops == 0 => piped.clear(),
            _ => {}
        }
    }
}

/// One simple command: updates the shell, and records targets if it is destructive.
fn run(
    words: &[Word],
    piped: &[String],
    loops: &mut usize,
    shell: &mut Shell,
    world: &World,
    out: &mut Reach,
    depth: usize,
) {
    for word in words {
        for script in scripts_in(word) {
            read(&script, &mut shell.clone(), world, out, depth + 1);
        }
    }
    let texts: Vec<String> = words.iter().map(|w| w.text.clone()).collect();

    // What can stand before the program: keywords and assignments.
    let mut at = 0;
    while let Some(text) = texts.get(at) {
        match text.as_str() {
            "while" | "until" => *loops += 1,
            "done" => *loops = loops.saturating_sub(1),
            "do" | "then" | "else" | "elif" | "if" | "!" | "{" | "}" | "time" | "command"
            | "builtin" | "export" | "local" | "declare" | "readonly" => {}
            other => match assignment(other) {
                Some((name, value)) => {
                    let value = expand(value, shell, world);
                    shell.vars.insert(name.to_string(), value);
                }
                None => break,
            },
        }
        at += 1;
    }
    let rest = &texts[at.min(texts.len())..];
    match rest.first().map(String::as_str) {
        Some("for") => {
            *loops += 1;
            if let [_, name, word_in, list @ ..] = rest
                && word_in == "in"
            {
                let values: Option<Vec<Vec<String>>> =
                    list.iter().map(|w| expand(w, shell, world)).collect();
                let values = values.map(|v| v.into_iter().flatten().take(MAX_VALUES).collect());
                shell.vars.insert(name.clone(), values);
            }
        }
        Some("cd" | "pushd") => change_dir(&rest[1..], shell, world),
        Some("popd") => shell.dirs = shell.seen.clone(),
        _ => {}
    }
    if let Some((at, rule)) = danger::rule_at(&texts) {
        aim(&texts, at, rule, piped, shell, world, out);
    }
}

fn change_dir(args: &[String], shell: &mut Shell, world: &World) {
    let to = match args.iter().find(|a| *a == "-" || !a.starts_with('-')) {
        Some(arg) if arg == "-" => {
            shell.dirs = shell.seen.clone();
            return;
        }
        Some(arg) => expand(arg, shell, world),
        None => expand("~", shell, world),
    };
    // Somewhere unknown: what is known about before is still the best guess.
    let Some(to) = to else { return };
    let mut next: Vec<PathBuf> = Vec::new();
    for dir in &shell.dirs {
        for to in &to {
            add(&mut next, normalize(&dir.join(to)));
        }
    }
    let there: Vec<PathBuf> = next.iter().filter(|d| (world.is_dir)(d)).cloned().collect();
    shell.dirs = if there.is_empty() {
        // Either the command creates it first, or the `cd` fails and the shell stays.
        let mut both = next;
        for dir in &shell.dirs {
            add(&mut both, dir.clone());
        }
        both
    } else {
        there
    };
    shell.dirs.truncate(MAX_VALUES);
    for dir in &shell.dirs {
        add(&mut shell.seen, dir.clone());
    }
}

fn add(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.contains(&path) {
        list.push(path);
    }
}

/// Records what the destructive program at `texts[at]` is aimed at.
fn aim(
    texts: &[String],
    at: usize,
    rule: Rule,
    piped: &[String],
    shell: &Shell,
    world: &World,
    out: &mut Reach,
) {
    let (before, args) = (&texts[..at], &texts[at + 1..]);
    let mut dirs = shell.dirs.clone();
    let mut push = |dirs: &[PathBuf], word: &str, sweeps: bool| {
        for dir in dirs {
            let target = Target {
                path: normalize(&dir.join(word)),
                sweeps,
            };
            if out.targets.len() < MAX_TARGETS && !out.targets.contains(&target) {
                out.targets.push(target);
            }
        }
    };

    let mut operands: Vec<&String> = Vec::new();
    match rule.label {
        "rm -r" => {
            let mut options = true;
            for arg in args {
                if options && arg == "--" {
                    options = false;
                } else if !(options && arg.starts_with('-')) {
                    operands.push(arg);
                }
            }
        }
        "find -delete" => {
            operands.extend(
                args.iter()
                    .skip_while(|a| matches!(a.as_str(), "-H" | "-L" | "-P"))
                    .take_while(|a| !a.starts_with('-') && *a != "!"),
            );
            if operands.is_empty() {
                push(&dirs, ".", true);
                return;
            }
        }
        _ => {
            // git: the directory it works in, which `-C` and the like can change.
            let mut at = 0;
            while let Some(arg) = args.get(at).filter(|a| a.starts_with('-')) {
                let (name, value) = match arg.split_once('=') {
                    Some((name, value)) => (name, Some(value)),
                    None => (arg.as_str(), args.get(at + 1).map(String::as_str)),
                };
                let values = value.and_then(|v| expand(v, shell, world));
                match (name, values) {
                    ("-C", Some(values)) => {
                        dirs = dirs
                            .iter()
                            .flat_map(|d| values.iter().map(|v| normalize(&d.join(v))))
                            .take(MAX_VALUES)
                            .collect();
                    }
                    ("--git-dir" | "--work-tree", Some(values)) => {
                        for value in values {
                            push(&dirs, without_git_dir(&value), rule.sweeps_cwd());
                        }
                    }
                    _ => {}
                }
                let separate = matches!(
                    arg.as_str(),
                    "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
                );
                at += if separate { 2 } else { 1 };
            }
            for name in ["GIT_WORK_TREE", "GIT_DIR"] {
                if let Some(Some(values)) = shell.vars.get(name) {
                    for value in values {
                        push(&dirs, without_git_dir(value), rule.sweeps_cwd());
                    }
                }
            }
            push(&dirs, ".", rule.sweeps_cwd());
            if rule.label != "git worktree remove" {
                return;
            }
            operands.extend(
                args.iter()
                    .skip_while(|a| *a != "remove")
                    .skip(1)
                    .filter(|a| !a.starts_with('-')),
            );
            if args.iter().any(|a| a == "prune") {
                return; // forgets worktrees that are gone already
            }
        }
    }

    let mut take = |word: &str| {
        push(&dirs, word, rule.sweeps());
        if rule.label == "git worktree remove" {
            let name = word.trim_end_matches('/');
            // Every path ends with nothing.
            if !name.is_empty() {
                out.names.push(name.to_string());
            }
        }
    };
    // The arguments themselves, as far as they can be read.
    let mut from: Vec<String> = Vec::new();
    let mut unclear = operands.is_empty();
    for operand in operands {
        match expand(operand, shell, world).filter(|_| !operand.contains("{}")) {
            Some(values) => values.iter().for_each(|v| take(v)),
            None => {
                unclear = true;
                from.extend(plain_words(operand));
            }
        }
    }
    if !unclear {
        return;
    }
    // Then where the rest probably comes from: a substitution, a pipe, or the `find` or
    // `xargs` in front.
    from.extend(piped.iter().chain(before).cloned());
    for word in from.iter().filter(|w| !w.starts_with('-')) {
        for value in expand(word, shell, world).unwrap_or_default() {
            take(&value);
        }
    }
    push(&dirs, ".", false);
}

fn without_git_dir(path: &str) -> &str {
    match path.trim_end_matches('/').strip_suffix(".git") {
        Some("") => ".",
        Some(parent) if parent.ends_with('/') => parent,
        _ => path,
    }
}

/// `NAME=value`.
fn assignment(word: &str) -> Option<(&str, &str)> {
    let (name, value) = word.split_once('=')?;
    let first = name.chars().next()?;
    let valid = (first.is_ascii_alphabetic() || first == '_') && name.chars().all(is_name);
    valid.then_some((name, value))
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// What a word stands for once braces, variables and `~` are filled in; wildcards stay. `None`
/// when part of it cannot be known.
fn expand(word: &str, shell: &Shell, world: &World) -> Option<Vec<String>> {
    let mut done = Vec::new();
    for word in braces(word) {
        let mut values = vec![String::new()];
        let mut rest = word.as_str();
        while let Some(dollar) = rest.find('$') {
            let (text, tail) = rest.split_at(dollar);
            let tail = &tail[1..];
            let (name, after) = match tail.strip_prefix('{') {
                Some(inner) => inner.split_once('}')?,
                None => tail.split_at(tail.find(|c| !is_name(c)).unwrap_or(tail.len())),
            };
            let known = match (shell.vars.get(name), name) {
                (Some(known), _) => known.clone()?,
                (None, "HOME") => vec![world.home.as_ref()?.to_str()?.to_string()],
                (None, "PWD") => vec![".".to_string()],
                _ => return None,
            };
            values = values
                .iter()
                .flat_map(|v| known.iter().map(move |k| format!("{v}{text}{k}")))
                .take(MAX_VALUES)
                .collect();
            rest = after;
        }
        if rest.contains('`') {
            return None;
        }
        done.extend(values.into_iter().map(|v| v + rest));
    }
    for value in &mut done {
        if value == "~" || value.starts_with("~/") {
            *value = format!("{}{}", world.home.as_ref()?.to_str()?, &value[1..]);
        }
    }
    done.retain(|v| !v.is_empty());
    done.truncate(MAX_VALUES);
    Some(done)
}

/// `a{b,c}d` is `abd acd`. `{}` and `${x}` are not lists.
fn braces(word: &str) -> Vec<String> {
    let mut done = Vec::new();
    let mut open = vec![word.to_string()];
    while let Some(word) = open.pop() {
        let list = word.match_indices('{').find_map(|(at, _)| {
            let end = at + word[at..].find('}')?;
            let inner = &word[at + 1..end];
            (inner.contains(',') && !inner.contains('{') && !word[..at].ends_with('$'))
                .then_some((at, end))
        });
        match list {
            Some((at, end)) if open.len() + done.len() < MAX_VALUES => {
                for part in word[at + 1..end].rsplit(',') {
                    open.push(format!("{}{part}{}", &word[..at], &word[end + 1..]));
                }
            }
            _ => done.push(word),
        }
    }
    done
}

/// Text inside a word that a shell would run, or that might be given to one: `$(…)`, backticks,
/// and anything in quotes that has more than one word.
fn scripts_in(word: &Word) -> Vec<String> {
    let text = &word.text;
    let several = text.contains(|c: char| c.is_whitespace() || ";&|".contains(c));
    if word.quoted && several {
        return vec![text.clone()];
    }
    let mut found = Vec::new();
    let mut rest = text.as_str();
    while let Some(at) = rest.find("$(") {
        let inner = &rest[at + 2..];
        let end = closing(inner);
        found.push(inner[..end].to_string());
        rest = inner.get(end + 1..).unwrap_or_default();
    }
    found.extend(text.split('`').skip(1).step_by(2).map(str::to_string));
    found
}

/// Where the parenthesis that was opened before `text` closes.
fn closing(text: &str) -> usize {
    let mut depth = 1;
    let mut quote = None;
    for (at, c) in text.char_indices() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), _) => {}
            (None, '"' | '\'') => quote = Some(c),
            (None, '(') => depth += 1,
            (None, ')') => {
                depth -= 1;
                if depth == 0 {
                    return at;
                }
            }
            _ => {}
        }
    }
    text.len()
}

/// The words of a piece of shell text, whatever command they belong to.
fn plain_words(text: &str) -> Vec<String> {
    // `$NAME` stays whole, for the caller to fill in or leave out.
    let loose = text.replace("$(", " ").replace(['(', ')', '`'], " ");
    let known = |w: &str| !w.contains('$') && !w.contains('`');
    let mut words: Vec<String> = Vec::new();
    if known(text) && !text.trim().is_empty() {
        words.push(text.to_string());
    }
    for token in lex(&loose) {
        if let Token::Word(word) = token
            && !words.contains(&word.text)
        {
            words.push(word.text);
        }
    }
    words
}

/// Splits shell text into words and what separates commands.
fn lex(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut word = String::new();
    let (mut started, mut quoted) = (false, false);
    let mut rest = text;
    macro_rules! end_word {
        () => {
            if started {
                tokens.push(Token::Word(Word {
                    text: std::mem::take(&mut word),
                    quoted,
                }));
                (started, quoted) = (false, false);
            }
        };
    }
    while let Some(c) = rest.chars().next() {
        rest = &rest[c.len_utf8()..];
        match c {
            '\\' => {
                if let Some(next) = rest.chars().next() {
                    rest = &rest[next.len_utf8()..];
                    if next != '\n' {
                        word.push(next);
                        started = true;
                    }
                }
            }
            '\'' => {
                let end = rest.find('\'').unwrap_or(rest.len());
                word.push_str(&rest[..end]);
                rest = rest.get(end + 1..).unwrap_or_default();
                (started, quoted) = (true, true);
            }
            '"' => {
                (started, quoted) = (true, true);
                while let Some(c) = rest.chars().next() {
                    rest = &rest[c.len_utf8()..];
                    match c {
                        '"' => break,
                        '\\' if rest.starts_with(['"', '\\', '$', '`']) => {
                            word.push_str(&rest[..1]);
                            rest = &rest[1..];
                        }
                        // Quotes inside `$(…)` are its own and do not end this one.
                        '$' if rest.starts_with('(') => {
                            let end = (1 + closing(&rest[1..]) + 1).min(rest.len());
                            word.push('$');
                            word.push_str(&rest[..end]);
                            rest = &rest[end..];
                        }
                        c => word.push(c),
                    }
                }
            }
            // `$(…)` and `<(…)` are part of the word they are in.
            '$' | '<' if rest.starts_with('(') => {
                let end = (1 + closing(&rest[1..]) + 1).min(rest.len());
                word.push('$');
                word.push_str(&rest[..end]);
                rest = &rest[end..];
                started = true;
            }
            '`' => {
                let end = rest.find('`').map_or(rest.len(), |at| at + 1);
                word.push('`');
                word.push_str(&rest[..end]);
                rest = &rest[end..];
                started = true;
            }
            '#' if !started => {
                rest = &rest[rest.find('\n').unwrap_or(rest.len())..];
            }
            // `2>&1` and `&>file` do not end a command.
            '&' if word.ends_with('>') || rest.starts_with('>') => {
                word.push('&');
                started = true;
            }
            '\n' | ';' | '&' => {
                end_word!();
                rest = rest.trim_start_matches(['&', ';']);
                tokens.push(Token::End);
            }
            '|' => {
                end_word!();
                tokens.push(match rest.strip_prefix('|') {
                    Some(after) => {
                        rest = after;
                        Token::End
                    }
                    None => {
                        rest = rest.strip_prefix('&').unwrap_or(rest);
                        Token::Pipe
                    }
                });
            }
            '(' | ')' => {
                end_word!();
                tokens.push(if c == '(' { Token::Open } else { Token::Close });
            }
            c if c.is_whitespace() => end_word!(),
            c => {
                word.push(c);
                started = true;
            }
        }
    }
    if started {
        tokens.push(Token::Word(Word { text: word, quoted }));
    }
    tokens
}

/// The path without `.` and `..`, worked out from the text alone.
pub fn normalize(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                clean.pop();
            }
            Component::CurDir => {}
            other => clean.push(other.as_os_str()),
        }
    }
    clean
}

/// What a path with wildcards matches now, or the path itself if it exists. Names that start
/// with a dot match too: some shells are set up that way, and one worktree too many is better
/// than one too few.
pub fn on_disk(pattern: &Path) -> Vec<PathBuf> {
    let exists = |p: &Path| p.symlink_metadata().is_ok();
    if exists(pattern) {
        return vec![pattern.to_path_buf()];
    }
    let mut found = vec![PathBuf::new()];
    for part in pattern.components() {
        let name = part.as_os_str().to_string_lossy().into_owned();
        if name == "**" {
            break; // any depth: everything below what matched so far
        }
        if !name.contains(['*', '?', '[']) {
            found.iter_mut().for_each(|p| p.push(part.as_os_str()));
            continue;
        }
        let wanted: Vec<char> = name.chars().collect();
        found = found
            .iter()
            .flat_map(|dir| fs::read_dir(dir).into_iter().flatten().flatten())
            .take(MAX_ENTRIES)
            .filter(|entry| {
                let name: Vec<char> = entry.file_name().to_string_lossy().chars().collect();
                matches(&wanted, &name)
            })
            .map(|entry| entry.path())
            .collect();
    }
    found.retain(|p| exists(p));
    found.truncate(MAX_TARGETS);
    found
}

/// Shell wildcards. A set such as `[a-c]` counts as any one character.
fn matches(pattern: &[char], name: &[char]) -> bool {
    match pattern {
        [] => name.is_empty(),
        ['*', rest @ ..] => (0..=name.len()).any(|n| matches(rest, &name[n..])),
        ['[', rest @ ..] if rest.contains(&']') => {
            let end = rest.iter().position(|c| *c == ']').unwrap_or(0);
            !name.is_empty() && matches(&rest[end + 1..], &name[1..])
        }
        [c, rest @ ..] => {
            name.first().is_some_and(|n| *c == '?' || c == n) && matches(rest, &name[1..])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIRS: [&str; 6] = [
        "/work",
        "/work/repo",
        "/work/other",
        "/work/a",
        "/home/u",
        "/home/u/x",
    ];

    fn found(command: &str) -> Reach {
        reach(
            command,
            Path::new("/work/repo"),
            &World {
                home: Some("/home/u".into()),
                is_dir: &|p| DIRS.iter().any(|d| Path::new(d) == p),
            },
        )
    }

    /// Targets as text; one that sweeps ends in `/**`.
    fn aims(command: &str) -> Vec<String> {
        let mut all: Vec<String> = found(command)
            .targets
            .iter()
            .map(|t| format!("{}{}", t.path.display(), if t.sweeps { "/**" } else { "" }))
            .collect();
        all.sort();
        all
    }

    #[track_caller]
    fn is(command: &str, expected: &[&str]) {
        assert_eq!(aims(command), expected, "{command}");
    }

    #[test]
    fn only_the_arguments_of_the_destructive_command_count() {
        // What went wrong: the `..` of the `cd` was taken for a target.
        is(
            "cd ../other && cat x && cd .. && rm -rf 2a04",
            &["/work/2a04/**"],
        );
        is(
            "ls .. ; cp -r ../a ../b ; rm -rf build",
            &["/work/repo/build/**"],
        );
        is("rm -rf build && ls ..", &["/work/repo/build/**"]);
        is(
            "git add .. && rm -rf build # not ..",
            &["/work/repo/build/**"],
        );
        is(
            "echo .. | tee log; rm -rf x 2>&1 | tail ..",
            &["/work/repo/2>&1/**", "/work/repo/x/**"],
        );
    }

    #[test]
    fn arguments_are_read_as_a_shell_reads_them() {
        is("rm -rf ../a /abs/dir/", &["/abs/dir/**", "/work/a/**"]);
        is(
            "rm -rf 'my dir/sub' other\\ dir",
            &["/work/repo/my dir/sub/**", "/work/repo/other dir/**"],
        );
        is(
            "rm -rf ~/x \"$HOME/y\" ${HOME}/z",
            &["/home/u/x/**", "/home/u/y/**", "/home/u/z/**"],
        );
        is(
            "rm -rf ../{fox,owl}/t",
            &["/work/fox/t/**", "/work/owl/t/**"],
        );
        is(
            "rm -rf ../wt-* \"$PWD\"",
            &["/work/repo/**", "/work/wt-*/**"],
        );
        is("rm -r -- -odd", &["/work/repo/-odd/**"]);
        is("sudo rm -rf a", &["/work/repo/a/**"]);
        is("rm \\\n  -rf a", &["/work/repo/a/**"]);
    }

    #[test]
    fn it_follows_the_directory() {
        is("cd ../other && rm -rf .", &["/work/other/**"]);
        is("cd ../other; cd ../a; rm -rf x", &["/work/a/x/**"]);
        is("(cd ../other && ls); rm -rf x", &["/work/repo/x/**"]);
        is("(cd ../other; rm -rf x)", &["/work/other/x/**"]);
        is("cd && rm -rf x", &["/home/u/x/**"]);
        is(
            "if true; then cd ../other; rm -rf x; fi",
            &["/work/other/x/**"],
        );
        // A `cd` that fails leaves the shell where it was, and `rm` runs there.
        is(
            "cd ../gone; rm -rf x",
            &["/work/gone/x/**", "/work/repo/x/**"],
        );
        is(
            "cd ../other && cd - && rm -rf x",
            &["/work/other/x/**", "/work/repo/x/**"],
        );
        is(
            "pushd ../other; popd; rm -rf x",
            &["/work/other/x/**", "/work/repo/x/**"],
        );
        is("cd \"$WHERE\" && rm -rf x", &["/work/repo/x/**"]);
    }

    #[test]
    fn scripts_in_quotes_and_substitutions_are_read() {
        is(
            "bash -c \"cd ../other && rm -rf 'my dir'\"",
            &["/work/other/my dir/**"],
        );
        is("bash -c 'cd ../other'; rm -rf x", &["/work/repo/x/**"]);
        is("echo \"$(cd ../other; rm -rf x)\"", &["/work/other/x/**"]);
        is("echo `rm -rf x`", &["/work/repo/x/**"]);
        is("echo \"it's\"; rm -rf \"a\"", &["/work/repo/a/**"]);
    }

    #[test]
    fn variables_and_loops_are_filled_in() {
        is(
            "D=../a; rm -rf \"$D\" ${D}/b",
            &["/work/a/**", "/work/a/b/**"],
        );
        is("export D=../a && rm -rf $D", &["/work/a/**"]);
        is(
            "for d in ../a ../b/*; do rm -rf \"$d\"; done",
            &["/work/a/**", "/work/b/*/**"],
        );
        is(
            "D=..; for x in a b; do echo; rm -rf \"$D/$x\"; done",
            &["/work/a/**", "/work/b/**"],
        );
    }

    #[test]
    fn an_unreadable_target_means_the_directory_and_the_likely_source() {
        // Nothing to go by: only where it runs, and nothing below it.
        is("rm -rf \"$1\"", &["/work/repo"]);
        is("D=$(mktemp -d); rm -rf \"$D\"", &["/work/repo"]);
        is("cd ../other; rm -rf ${X:-y}", &["/work/other"]);
        // What is piped or substituted in.
        let has = |command: &str, path: &str| {
            assert!(
                aims(command).contains(&path.to_string()),
                "{command}: {:?}",
                aims(command)
            );
        };
        has("ls -d ../a | xargs rm -rf", "/work/a/**");
        has(
            "find ../a -maxdepth 1 | grep x | xargs -n1 rm -rf",
            "/work/a/**",
        );
        has(
            "ls ../a | while read d; do echo; rm -rf \"$d\"; done",
            "/work/a/**",
        );
        has("rm -rf $(ls -d ../a) ../b", "/work/a/**");
        has("rm -rf $(ls -d ../a) ../b", "/work/b/**");
        has("find ../a -name x -exec rm -rf {} +", "/work/a/**");
        // A pipe that has ended is no source.
        assert!(!aims("ls .. | wc -l; rm -rf \"$1\"").contains(&"/work/**".to_string()));
    }

    #[test]
    fn find_deletes_below_its_paths() {
        is(
            "find ../a ../b -name '..' -delete",
            &["/work/a/**", "/work/b/**"],
        );
        is("find -L ../a -delete", &["/work/a/**"]);
        is("cd ../other && find -name x -delete", &["/work/other/**"]);
    }

    #[test]
    fn git_works_where_it_is_told_to() {
        is("git reset --hard", &["/work/repo"]);
        is("cd ../other && git reset --hard HEAD~1", &["/work/other"]);
        is("git -C ../other checkout -- ..", &["/work/other"]);
        is("git clean -ffdx", &["/work/repo/**"]);
        is("git -C ../other clean -fd", &["/work/other/**"]);
        is(
            "git --git-dir=/x/.git --work-tree /x clean -fd",
            &["/work/repo/**", "/x/**"],
        );
        is(
            "GIT_WORK_TREE=../a GIT_DIR=../a/.git git clean -fd",
            &["/work/a/**", "/work/repo/**"],
        );
    }

    #[test]
    fn worktrees_are_removed_by_path_or_by_name() {
        let r = found("git -C ../other worktree remove --force fox/");
        assert_eq!(r.names, ["fox"]);
        is(
            "git -C ../other worktree remove --force fox/",
            &["/work/other", "/work/other/fox"],
        );
        assert!(found("cd fox && git worktree prune").names.is_empty());
        assert!(found("rm -rf fox").names.is_empty());
        assert!(found("ls fox | git worktree prune").names.is_empty());
        // An empty name would match every worktree.
        assert!(found("git worktree remove /").names.is_empty());
        let r = found("git worktree list | grep fox | cut -d' ' -f1 | xargs git worktree remove");
        assert!(r.names.contains(&"fox".to_string()), "{:?}", r.names);
    }

    #[test]
    fn odd_input_ends() {
        for command in [
            "rm -rf '",
            "rm -rf \"$(",
            "rm -rf `",
            "rm -rf ${",
            "rm -rf {a,{b,c}",
            "rm -rf \\",
            ")))) rm -rf x (((",
            "done done; rm -rf $x",
            "rm -rf \u{e9}$\u{e9}",
        ] {
            found(command);
        }
        let deep = "bash -c \"".repeat(40) + "rm -rf x";
        found(&deep);
        assert!(found(&format!("rm -rf {}", "a ".repeat(900))).targets.len() <= MAX_TARGETS);
        found(&format!("{}rm -rf x", "$(".repeat(20_000)));
        let wide = "{a,b}".repeat(30);
        assert!(found(&format!("rm -rf {wide}")).targets.len() <= MAX_TARGETS);
    }

    #[test]
    fn wildcards_match_like_a_shell() {
        let m = |p: &str, n: &str| {
            let (p, n): (Vec<char>, Vec<char>) = (p.chars().collect(), n.chars().collect());
            matches(&p, &n)
        };
        assert!(m("*", "") && m("*", "x") && m("wt-*", "wt-1") && m("*-?", "wt-1"));
        assert!(m("a[1-3]b", "a2b") && m("*.log*", "x.log.1") && m("a[b", "a[b"));
        assert!(!m("wt-*", "other") && !m("?", "") && !m("a[1-3]", "a") && !m("ab", "abc"));
    }

    #[test]
    fn normalize_resolves_dots_without_the_disk() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/../..")), Path::new("/"));
    }
}
