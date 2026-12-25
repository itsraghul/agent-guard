//! Reading snapshots back.
//!
//! Refs under `refs/agent-backup/` and the trailers of the commits they point at are the only
//! record. There is no separate database to lose or to fall out of step.

use crate::error::{Result, bail};
use crate::git::Git;
use std::path::PathBuf;

pub const REF_PREFIX: &str = "refs/agent-backup";

/// The `Trigger` of a snapshot the hook took ahead of a command that can destroy work.
pub const BEFORE_COMMAND: &str = "claude:pre-bash";

#[derive(Clone, Debug)]
pub struct Record {
    pub refname: String,
    pub commit: String,
    pub slug: String,
    /// Commit time, seconds since the epoch.
    pub time: u64,
    pub message: String,
}

impl Record {
    /// The short name shown to people, `s_` plus the first seven digits of the commit.
    pub fn id(&self) -> String {
        format!("s_{}", &self.commit[..self.commit.len().min(7)])
    }

    /// The time part of the ref name, which sorts as text in the order snapshots were taken.
    /// Commit times are whole seconds; an agent can cause several snapshots within one.
    pub fn stamp(&self) -> &str {
        self.refname.rsplit('/').next().unwrap_or_default()
    }

    /// A trailer of the snapshot commit, such as `Worktree` or `Head`.
    pub fn trailer(&self, key: &str) -> Option<&str> {
        let last = self.message.trim_end().rsplit("\n\n").next()?;
        last.lines().find_map(|line| {
            let (k, v) = line.split_once(": ")?;
            (k == key).then_some(v.trim())
        })
    }

    pub fn worktree(&self) -> Option<PathBuf> {
        self.trailer("Worktree").map(PathBuf::from)
    }

    /// Whether the worktree the snapshot came from still exists.
    pub fn worktree_present(&self) -> bool {
        self.worktree().is_some_and(|p| p.join(".git").exists())
    }

    /// The lines of a body paragraph that starts with `heading`, such as `Not captured:`.
    pub fn section(&self, heading: &str) -> Vec<&str> {
        self.message
            .split("\n\n")
            .find_map(|para| para.strip_prefix(heading))
            .map(|body| {
                body.lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Snapshots in this repository, optionally of one worktree, newest ref name first.
pub fn list(git: &Git, slug: Option<&str>, limit: Option<usize>) -> Result<Vec<Record>> {
    let pattern = match slug {
        Some(slug) => format!("{REF_PREFIX}/{slug}"),
        None => REF_PREFIX.to_string(),
    };
    let mut args = vec![
        "for-each-ref".to_string(),
        "--sort=-refname".to_string(),
        "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(contents)%1e".to_string(),
    ];
    if let Some(n) = limit {
        args.push(format!("--count={n}"));
    }
    args.push(pattern);
    let out = git.run(&args)?;
    let text = String::from_utf8_lossy(&out);
    let mut records = Vec::new();
    for raw in text.split('\u{1e}') {
        let mut fields = raw.trim_start_matches('\n').splitn(4, '\0');
        let (Some(refname), Some(commit), Some(time), Some(message)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Some(slug) = refname
            .strip_prefix(REF_PREFIX)
            .and_then(|rest| rest.trim_start_matches('/').split('/').next())
        else {
            continue;
        };
        records.push(Record {
            refname: refname.to_string(),
            commit: commit.to_string(),
            slug: slug.to_string(),
            time: time.trim().parse().unwrap_or(0),
            message: message.to_string(),
        });
    }
    Ok(records)
}

/// The most recent snapshot of one worktree.
pub fn last_for_slug(git: &Git, slug: &str) -> Result<Option<Record>> {
    Ok(list(git, Some(slug), Some(1))?.into_iter().next())
}

/// Removes snapshots, all of them or, if any has changed since it was read, none.
pub fn delete(git: &Git, records: &[Record]) -> Result<()> {
    if records.is_empty() {
        return Ok(());
    }
    let mut input = Vec::new();
    for r in records {
        input.extend_from_slice(format!("delete {}\0{}\0", r.refname, r.commit).as_bytes());
    }
    // `--no-deref`: a symbolic ref someone put here must not take the ref it points at with it.
    git.run_stdin(["update-ref", "--no-deref", "-z", "--stdin"], &input)?;
    Ok(())
}

/// Resolves what a person typed (`s_8f2c1a0`, or a longer or shorter commit prefix).
pub fn find(git: &Git, id: &str) -> Result<Record> {
    let wanted = id.strip_prefix("s_").unwrap_or(id).to_ascii_lowercase();
    if wanted.len() < 4 || !wanted.bytes().all(|b| b.is_ascii_hexdigit()) {
        return bail(format!(
            "'{id}' is not a snapshot id (they look like s_8f2c1a0)"
        ));
    }
    let mut hits: Vec<Record> = list(git, None, None)?
        .into_iter()
        .filter(|r| r.commit.starts_with(&wanted))
        .collect();
    match hits.len() {
        0 => bail(format!(
            "no snapshot {id} in this repository; see `wt-guard ls`"
        )),
        1 => Ok(hits.remove(0)),
        n => bail(format!("{id} matches {n} snapshots; give more digits")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(message: &str) -> Record {
        Record {
            refname: "refs/agent-backup/fox-0a1b2c3d/20261224T100144Z-8f2c1a0".into(),
            commit: "8f2c1a0d00000000000000000000000000000000".into(),
            slug: "fox-0a1b2c3d".into(),
            time: 0,
            message: message.into(),
        }
    }

    #[test]
    fn trailers_come_from_the_last_paragraph_only() {
        let r = record(
            "wt-guard: snapshot of fox\n\nNot captured:\n  nested repo: a/\n  large file: b (9 bytes)\n\nWorktree: /x/fox\nHead: none\n",
        );
        assert_eq!(r.id(), "s_8f2c1a0");
        assert_eq!(r.trailer("Worktree"), Some("/x/fox"));
        assert_eq!(r.trailer("Head"), Some("none"));
        assert_eq!(r.trailer("Missing"), None);
        assert_eq!(
            r.section("Not captured:"),
            vec!["nested repo: a/", "large file: b (9 bytes)"]
        );
        assert!(r.section("Notes:").is_empty());
    }
}
