//! Telling a shell command that can destroy work in a worktree from one that cannot.
//!
//! A hook sees every command an agent runs, and a snapshot before each would be wasted on
//! `ls` and `cargo test`. This module reads the command text and answers two questions:
//! does it match a rule for commands that delete or overwrite files, and which paths does it
//! name. It runs no program and touches no file, so a harmless command costs microseconds.
//!
//! The reading is deliberately loose. Quotes are dropped before matching, so a command
//! inside `bash -c "…"` or after `sudo`, `xargs` or `env` is still seen. The price is a
//! snapshot for `echo "rm -rf"`, which costs a fraction of a second and loses nothing. The
//! other mistake, missing a real deletion, is the one that matters.
//!
//! What it cannot see: a path held in a variable (`rm -rf "$DIR"`), a script that deletes
//! (`./clean.sh`), and anything a program does on its own. The worktree the command runs
//! in is snapshotted whenever a rule matches, which covers the usual case.

use std::path::{Component, Path, PathBuf};

/// A rule a command matched. The label is recorded in the snapshot, the command is not: a
/// command line can hold a token or a password, and snapshot refs can be pushed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rule {
    pub label: &'static str,
}

impl Rule {
    /// Whether the command deletes whole directories, and with them any worktree inside.
    pub fn sweeps(&self) -> bool {
        matches!(self.label, "rm -r" | "find -delete" | "git clean")
    }

    /// Whether it does so in the directory it runs in without having to name it.
    pub fn sweeps_cwd(&self) -> bool {
        matches!(self.label, "find -delete" | "git clean")
    }
}

/// The first destructive rule `command` matches, if any.
pub fn destructive(command: &str) -> Option<Rule> {
    segments(command).iter().find_map(|words| rule_for(words))
}

/// The command as lists of words, one list per simple command. Quotes are removed and what
/// was inside them is split like the rest; `;`, `&`, `|`, parentheses, backticks and line
/// ends start a new list.
fn segments(command: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    for c in command.chars() {
        match c {
            '"' | '\'' => {}
            ';' | '&' | '|' | '(' | ')' | '`' | '\n' | '{' | '}' => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                if !words.is_empty() {
                    all.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() => {
                if !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
            }
            c => word.push(c),
        }
    }
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        all.push(words);
    }
    all
}

/// The program a word names: `/bin/rm` and `rm` are the same program.
fn program(word: &str) -> &str {
    word.rsplit('/').next().unwrap_or(word)
}

fn has_short_flag(words: &[String], letters: &[char]) -> bool {
    words.iter().any(|w| {
        w.starts_with('-') && !w.starts_with("--") && w.chars().any(|c| letters.contains(&c))
    })
}

fn has_word(words: &[String], wanted: &[&str]) -> bool {
    words.iter().any(|w| wanted.contains(&w.as_str()))
}

fn rule_for(words: &[String]) -> Option<Rule> {
    // The program need not come first: `sudo rm`, `xargs rm`, `env X=1 rm`, `bash -c rm`.
    for (at, word) in words.iter().enumerate() {
        let rest = &words[at + 1..];
        let label = match program(word) {
            "rm" if has_short_flag(rest, &['r', 'R']) || has_word(rest, &["--recursive"]) => {
                Some("rm -r")
            }
            "find" if has_word(rest, &["-delete"]) => Some("find -delete"),
            "git" => git_rule(rest),
            _ => None,
        };
        if let Some(label) = label {
            return Some(Rule { label });
        }
    }
    None
}

/// Rules for git. `args` is what follows the word `git`.
fn git_rule(args: &[String]) -> Option<&'static str> {
    // Skip git's own options to reach the subcommand: `git -C dir -c a=b clean`.
    let mut at = 0;
    while at < args.len() && args[at].starts_with('-') {
        let takes_value = matches!(
            args[at].as_str(),
            "-C" | "-c" | "--git-dir" | "--work-tree" | "--namespace"
        );
        at += if takes_value { 2 } else { 1 };
    }
    let sub = args.get(at)?.as_str();
    let rest = args.get(at + 1..).unwrap_or(&[]);
    let forced = || has_short_flag(rest, &['f']) || has_word(rest, &["--force"]);
    match sub {
        "clean" => Some("git clean"),
        "reset" if has_word(rest, &["--hard", "--merge", "--keep"]) => Some("git reset --hard"),
        "worktree" if has_word(rest, &["remove", "prune"]) => Some("git worktree remove"),
        // `git checkout <branch>` keeps local changes or refuses. These forms overwrite them:
        // a path after `--`, the current directory, or force.
        "checkout" if has_word(rest, &["--", "."]) || forced() => Some("git checkout (discard)"),
        "switch" if forced() || has_word(rest, &["--discard-changes"]) => {
            Some("git switch --discard-changes")
        }
        // `git restore --staged` alone only unstages. Any other form rewrites files.
        "restore"
            if !has_word(rest, &["--staged", "-S"]) || has_word(rest, &["--worktree", "-W"]) =>
        {
            Some("git restore")
        }
        "stash" if has_word(rest, &["-u", "--include-untracked", "-a", "--all"]) => {
            // Moves untracked files out of the worktree into a stash that a later drop loses.
            Some("git stash -u")
        }
        "rm" if has_short_flag(rest, &['r', 'f']) || has_word(rest, &["--force"]) => Some("git rm"),
        _ => None,
    }
}

/// Paths the command may be about, as absolute paths without `.` or `..`. Every word is
/// tried, both as the shell would split it and with quotes dropped, because a path can be
/// an argument, follow `cd`, or sit inside a quoted script. A word with a wildcard gives the
/// directory the wildcard is in. A relative path is tried from `cwd` and from every directory
/// the command changes to. Nothing is checked against the disk here.
pub fn named_paths(command: &str, cwd: &Path) -> Vec<PathBuf> {
    let words = words(command);
    let mut bases = vec![cwd.to_path_buf()];
    for pair in words.windows(2) {
        if matches!(pair[0].as_str(), "cd" | "pushd" | "-C") && bases.len() < 8 {
            let from = bases.last().unwrap_or(&bases[0]).clone();
            let to = normalize(&from.join(&pair[1]));
            if !bases.contains(&to) {
                bases.push(to);
            }
        }
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    for word in words {
        // `--git-dir=/x` and `VAR=/x` name the part after the equals sign.
        let word = match word.split_once('=') {
            Some((_, value)) if !value.is_empty() => value.to_string(),
            _ => word,
        };
        if word.starts_with('-') || word.contains('$') {
            continue;
        }
        let word = match word.find(['*', '?', '[']) {
            Some(wild) => match word[..wild].rfind('/') {
                Some(slash) => word[..=slash].to_string(),
                None => ".".to_string(),
            },
            None => word,
        };
        let word = match word.strip_prefix("~/") {
            Some(rest) => match std::env::var_os("HOME") {
                Some(home) => Path::new(&home).join(rest),
                None => continue,
            },
            None => PathBuf::from(word),
        };
        for base in &bases {
            let path = normalize(&base.join(&word));
            if !paths.contains(&path) {
                paths.push(path);
            }
        }
        if paths.len() >= MAX_PATHS {
            break;
        }
    }
    paths.truncate(MAX_PATHS);
    paths
}

/// Every word of the command, as the shell would split it and with quotes dropped.
pub fn words(command: &str) -> Vec<String> {
    let mut words = shell_words(command);
    for word in segments(command).into_iter().flatten() {
        if !words.contains(&word) {
            words.push(word);
        }
    }
    words
}

/// More words than this in one command are not worth a look each: the worktree the command
/// runs in is snapshotted anyway.
const MAX_PATHS: usize = 256;

/// Words as a shell would split them: quotes group, a backslash keeps the next character.
fn shell_words(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => word.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                started = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    word.push(next);
                }
            }
            (None, c) if c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(' | ')' | '`') => {
                if started || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                started = false;
            }
            (None, c) => word.push(c),
        }
    }
    if started || !word.is_empty() {
        words.push(word);
    }
    words.retain(|w| !w.is_empty());
    words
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

#[cfg(test)]
mod tests {
    use super::*;

    fn label(command: &str) -> Option<&'static str> {
        destructive(command).map(|rule| rule.label)
    }

    #[test]
    fn commands_that_destroy_work_are_recognised() {
        for (command, expected) in [
            ("rm -rf build", "rm -r"),
            ("rm -fr ../other-worktree", "rm -r"),
            ("rm -R dir", "rm -r"),
            ("rm --recursive dir", "rm -r"),
            ("/bin/rm -rf .", "rm -r"),
            ("sudo rm -rf /srv/app", "rm -r"),
            ("ls | xargs rm -rf", "rm -r"),
            ("bash -c \"rm -rf 'my dir'\"", "rm -r"),
            ("cd ../x && rm -rf .", "rm -r"),
            ("FOO=1 rm -rf x", "rm -r"),
            ("echo start; (cd a; rm -rf b)", "rm -r"),
            ("find . -name '*.log' -delete", "find -delete"),
            ("git clean -fdx", "git clean"),
            ("git -C ../wt clean -fd", "git clean"),
            ("git reset --hard", "git reset --hard"),
            ("git reset --hard HEAD~3", "git reset --hard"),
            (
                "git -c core.hooksPath=/dev/null reset --hard",
                "git reset --hard",
            ),
            ("git worktree remove --force ../wt", "git worktree remove"),
            ("git worktree prune", "git worktree remove"),
            ("git checkout -- .", "git checkout (discard)"),
            ("git checkout -- src/main.rs", "git checkout (discard)"),
            ("git checkout .", "git checkout (discard)"),
            ("git checkout -f main", "git checkout (discard)"),
            (
                "git switch --discard-changes main",
                "git switch --discard-changes",
            ),
            ("git restore src/main.rs", "git restore"),
            ("git restore --staged --worktree f", "git restore"),
            ("git restore .", "git restore"),
            ("git stash -u", "git stash -u"),
            ("git stash push --include-untracked", "git stash -u"),
            ("git rm -rf vendor", "git rm"),
            ("true\ngit clean -fd\n", "git clean"),
            ("$(git clean -fd)", "git clean"),
        ] {
            assert_eq!(label(command), Some(expected), "{command}");
        }
    }

    #[test]
    fn ordinary_commands_are_left_alone() {
        for command in [
            "",
            "ls -la",
            "cargo test --release",
            "rm notes.txt",
            "rm -f notes.txt",
            "git status",
            "git checkout main",
            "git checkout -b feature",
            "git switch main",
            "git reset HEAD~1",
            "git reset --soft HEAD~1",
            "git restore --staged f",
            "git stash",
            "git stash pop",
            "git worktree add ../wt -b x",
            "git worktree list",
            "git commit -m 'clean up the reset code'",
            "git log --oneline -- .",
            "git rm --cached f",
            "find . -name '*.rs'",
            "grep -r rm src",
            "npm run clean",
            "firmware -r",
        ] {
            assert_eq!(label(command), None, "{command}");
        }
    }

    // Looser than a shell on purpose: what is inside quotes is read as if it were run.
    #[test]
    fn quoted_text_counts_as_a_command() {
        assert_eq!(label("echo 'rm -rf x'"), Some("rm -r"));
        assert_eq!(
            label("git commit -m 'git clean -fd broke it'"),
            Some("git clean")
        );
    }

    #[test]
    fn paths_are_taken_from_every_word() {
        let cwd = Path::new("/work/repo");
        let paths = |command: &str| -> Vec<String> {
            named_paths(command, cwd)
                .iter()
                .map(|p| p.display().to_string())
                .collect()
        };
        let has = |command: &str, path: &str| {
            assert!(
                paths(command).contains(&path.to_string()),
                "{command} should name {path}, got {:?}",
                paths(command)
            );
        };
        has("rm -rf ../wt-a", "/work/wt-a");
        has(
            "git worktree remove --force .claude/worktrees/fox",
            "/work/repo/.claude/worktrees/fox",
        );
        has("rm -rf /abs/dir/", "/abs/dir");
        has("cd ../other && rm -rf .", "/work/other");
        has("rm -rf 'my dir/sub'", "/work/repo/my dir/sub");
        has("rm -rf my\\ dir", "/work/repo/my dir");
        has("bash -c \"rm -rf ../wt-b\"", "/work/wt-b");
        has("git --git-dir=/x/.git --work-tree=/x clean -fd", "/x");
        has("rm -rf ../wt-*", "/work");
        has("rm -rf .claude/worktrees/*", "/work/repo/.claude/worktrees");
        has("rm -rf *", "/work/repo");
        has("cd ../a/b && rm -rf ../c", "/work/a/c");
        has("cd .. && cd a && rm -rf x", "/work/a/x");
        has("git -C ../other worktree remove wt", "/work/other/wt");
        // Options and variables name nothing.
        assert!(!paths("rm -rf $TARGET").iter().any(|p| p.contains('$')));
        assert!(!paths("rm -rf x").iter().any(|p| p.ends_with("-rf")));
        assert!(named_paths(&"a ".repeat(500), cwd).len() <= MAX_PATHS);
    }

    #[test]
    fn normalize_resolves_dots_without_the_disk() {
        assert_eq!(normalize(Path::new("/a/b/../c/./d")), Path::new("/a/c/d"));
        assert_eq!(normalize(Path::new("/../..")), Path::new("/"));
    }
}
