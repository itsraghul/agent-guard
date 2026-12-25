//! Telling a shell command that can destroy work in a worktree from one that cannot.
//!
//! A hook sees every command an agent runs, and a snapshot before each would be wasted on
//! `ls` and `cargo test`. This module reads the command text and says whether it matches a
//! rule for commands that delete or overwrite files. It runs no program and touches no file,
//! so a harmless command costs microseconds. What a matching command is aimed at is worked
//! out in [`crate::reach`].
//!
//! The reading is deliberately loose. Quotes are dropped before matching, so a command
//! inside `bash -c "…"` or after `sudo`, `xargs` or `env` is still seen. The price is a
//! snapshot for `echo "rm -rf"`, which costs a fraction of a second and loses nothing. The
//! other mistake, missing a real deletion, is the one that matters.
//!
//! What it cannot see: a script that deletes (`./clean.sh`), and anything a program does on
//! its own. The snapshot after each turn is the cover for those.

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
    segments(command)
        .iter()
        .find_map(|words| rule_at(words))
        .map(|(_, rule)| rule)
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

/// The rule one simple command matches, and which of its words is the program.
pub(crate) fn rule_at(words: &[String]) -> Option<(usize, Rule)> {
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
            return Some((at, Rule { label }));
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
}
