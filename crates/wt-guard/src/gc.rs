//! Cleanup: removes old snapshots on a thinning schedule, and vault files no snapshot needs.
//!
//! This is the only code in wt-guard that deletes anything a user might want back, so:
//! - the last [`KEEP_LAST`] snapshots of every worktree stay, however old they are and whether
//!   or not the worktree still exists;
//! - only refs that wt-guard made are removed, each only if it still points at the commit it
//!   was judged by, all in one step or not at all;
//! - vault files go after the refs, never before. A cleanup that is cut short leaves files
//!   nobody needs, not a snapshot whose files are gone;
//! - whenever it cannot tell whether a vault file is needed, the file stays.

use crate::error::{Result, bail};
use crate::lock::{self, Hold};
use crate::repo::Worktree;
use crate::store::{self, Record};
use crate::vault::{Swept, Vault};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::time::Duration;

const HOUR: u64 = 3_600;
const DAY: u64 = 24 * HOUR;

/// Never fewer than this many per worktree.
pub const KEEP_LAST: usize = 20;
/// Every snapshot this young stays.
const KEEP_ALL: u64 = DAY;
/// The last one of each hour stays this long, and so does each one taken just before work
/// was, or could have been, thrown away.
const KEEP_HOURLY: u64 = 7 * DAY;
/// The last one of each day stays this long.
const KEEP_DAILY: u64 = 30 * DAY;

/// How long to wait for snapshots that are being taken.
const PATIENCE: Duration = Duration::from_secs(10);

/// What the schedule says about the snapshots of one repository.
#[derive(Debug, Default)]
pub struct Plan {
    pub remove: Vec<Record>,
    pub keep: usize,
    /// Refs under `refs/agent-backup/` that wt-guard did not make or cannot read.
    pub foreign: usize,
}

/// Sorts snapshots into those to keep and those to remove. `now` is seconds since the epoch.
pub fn plan(records: Vec<Record>, now: u64) -> Plan {
    let mut plan = Plan::default();
    let mut worktrees: BTreeMap<String, Vec<Record>> = BTreeMap::new();
    for r in records {
        if is_ours(&r) {
            worktrees.entry(r.slug.clone()).or_default().push(r);
        } else {
            plan.foreign += 1;
        }
    }
    for mut snapshots in worktrees.into_values() {
        snapshots.sort_by(|a, b| b.stamp().cmp(a.stamp()));
        let mut hours = HashSet::new();
        let mut days = HashSet::new();
        let mut keep = Vec::with_capacity(snapshots.len());
        for (i, r) in snapshots.iter().enumerate() {
            let age = now.saturating_sub(r.time);
            // Newest first, so the first one seen in an hour or a day is its last.
            let last_of_hour = hours.insert(r.time / HOUR);
            let last_of_day = days.insert(r.time / DAY);
            let before_loss = r.trailer("Trigger") == Some(store::BEFORE_COMMAND)
                || i.checked_sub(1)
                    .is_some_and(|next| work_vanished(r, &snapshots[next]));
            keep.push(
                i < KEEP_LAST
                    || age < KEEP_ALL
                    || (age < KEEP_HOURLY && (last_of_hour || before_loss))
                    || (age < KEEP_DAILY && last_of_day),
            );
        }
        for (r, keep) in snapshots.into_iter().zip(keep) {
            if keep {
                plan.keep += 1;
            } else {
                plan.remove.push(r);
            }
        }
    }
    plan
}

/// A ref is only judged when it has the shape and the trailers a snapshot always has.
fn is_ours(r: &Record) -> bool {
    r.time > 0
        && r.trailer("Wt-Guard-Key").is_some()
        && r.refname == format!("{}/{}/{}", store::REF_PREFIX, r.slug, r.stamp())
}

/// Whether uncommitted work or ignored files that `before` holds were gone by the next
/// snapshot, on the same commit: the mark of a `git reset --hard` or `git clean`. The hook
/// does not take a snapshot of its own before such a command when nothing changed since the
/// last one, so the trigger alone does not find these.
fn work_vanished(before: &Record, next: &Record) -> bool {
    let count = |r: &Record, key: &str| r.trailer(key).and_then(|v| v.parse::<u64>().ok());
    let fewer = |key: &str| match (count(before, key), count(next, key)) {
        (Some(before), Some(next)) => next < before,
        (Some(before), None) => before > 0,
        _ => false,
    };
    before.trailer("Head") == next.trailer("Head") && (fewer("Changed") || fewer("Vault-Files"))
}

#[derive(Debug)]
pub struct Report {
    pub removed: Vec<Record>,
    pub kept: usize,
    pub vault: Swept,
    pub problems: Vec<String>,
}

/// Cleans up one repository. With `dry_run` nothing is changed and the report says what would
/// have been.
pub fn gc(wt: &Worktree, now: u64, dry_run: bool) -> Result<Report> {
    let git = wt.git();
    let state = wt.state_dir()?;
    // Held to the end: see `lock`. It also keeps two cleanups apart.
    let _lock = if dry_run {
        None
    } else {
        let Some(lock) = lock::vault(&state, Hold::Alone, PATIENCE)? else {
            return bail(
                "a snapshot, a restore or another cleanup is running in this repository; nothing was removed, try again",
            );
        };
        Some(lock)
    };

    let plan = plan(store::list(&git, None, None)?, now);
    let going: BTreeSet<String> = plan.remove.iter().map(|r| r.refname.clone()).collect();
    if !dry_run {
        store::delete(&git, &plan.remove)?;
    }

    let mut problems = Vec::new();
    let vault = if plan.foreign > 0 {
        problems.push(format!(
            "{} ref(s) under {}/ were not made by wt-guard or cannot be read; they were left alone, and so were all saved ignored files",
            plan.foreign,
            store::REF_PREFIX
        ));
        Swept::default()
    } else {
        // Read again after the deletion: what counts is what git has now, not the plan.
        let named: BTreeSet<String> = store::list(&git, None, None)?
            .iter()
            .filter(|r| !(dry_run && going.contains(&r.refname)))
            .filter_map(|r| r.trailer("Vault").map(str::to_string))
            .collect();
        let released: BTreeSet<String> = plan
            .remove
            .iter()
            .filter_map(|r| r.trailer("Vault").map(str::to_string))
            .collect();
        let mut swept = Vault::at(&state).sweep(&named, &released, dry_run)?;
        problems.append(&mut swept.problems);
        swept
    };
    Ok(Report {
        removed: plan.remove,
        kept: plan.keep,
        vault,
        problems,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::utc_stamp;

    const NOW: u64 = 1_798_106_400; // 2026-12-24T10:00:00Z

    fn at(slug: &str, time: u64, trigger: &str, head: &str, changed: u64) -> Record {
        Record {
            refname: format!("refs/agent-backup/{slug}/{}-abcdef0", utc_stamp(time)),
            commit: format!("{time:040x}"),
            slug: slug.into(),
            time,
            message: format!(
                "wt-guard: snapshot of {slug}\n\nWorktree: /x/{slug}\nHead: {head}\nTrigger: {trigger}\nChanged: {changed}\nWt-Guard-Key: k\n"
            ),
        }
    }

    fn plain(time: u64) -> Record {
        at("fox", time, "manual", "h", 1)
    }

    /// Enough recent snapshots that "the last twenty" protects none of the older ones.
    fn recent() -> Vec<Record> {
        (0..KEEP_LAST as u64).map(|i| plain(NOW - i)).collect()
    }

    fn removed(mut old: Vec<Record>) -> Vec<u64> {
        old.extend(recent());
        let mut times: Vec<u64> = plan(old, NOW)
            .remove
            .iter()
            .map(|r| (NOW - r.time) / 60)
            .collect();
        times.sort();
        times
    }

    /// `minutes` before now.
    fn ago(minutes: u64) -> Record {
        plain(NOW - minutes * 60)
    }

    const NONE: [u64; 0] = [];
    const H: u64 = 60;
    const D: u64 = 24 * H;

    #[test]
    fn the_last_twenty_stay_whatever_their_age() {
        let year = 365 * D;
        let all: Vec<Record> = (0..25).map(|i| ago(year + i)).collect();
        let p = plan(all, NOW);
        assert_eq!(p.keep, 20);
        let gone: Vec<u64> = p
            .remove
            .iter()
            .map(|r| (NOW - r.time) / 60 - year)
            .collect();
        assert_eq!(gone, vec![20, 21, 22, 23, 24], "the oldest five go");
    }

    #[test]
    fn each_worktree_is_counted_on_its_own() {
        let mut all: Vec<Record> = (0..30).map(|i| ago(40 * D + i)).collect();
        all.push(at("owl", NOW - 90 * DAY, "manual", "h", 1));
        let p = plan(all, NOW);
        assert_eq!(p.remove.len(), 10);
        assert!(p.remove.iter().all(|r| r.slug == "fox"));
    }

    #[test]
    fn everything_from_the_last_day_stays() {
        assert_eq!(removed((1..200).map(|i| ago(i * 7)).collect()), NONE);
    }

    #[test]
    fn then_the_last_of_each_hour_then_of_each_day() {
        // NOW is on the hour, so 2 d + 10, 20 and 30 minutes ago share an hour.
        let hour = vec![ago(2 * D + 10), ago(2 * D + 20), ago(2 * D + 30)];
        assert_eq!(removed(hour), vec![2 * D + 20, 2 * D + 30]);
        // The same day in three different hours: all stay for a week, then only the last.
        let day = |d: u64| vec![ago(d * D + H), ago(d * D + 2 * H), ago(d * D + 3 * H)];
        assert_eq!(removed(day(3)), NONE);
        assert_eq!(removed(day(10)), vec![10 * D + 2 * H, 10 * D + 3 * H]);
        // After thirty days nothing but the last twenty stays.
        assert_eq!(removed(vec![ago(31 * D)]), vec![31 * D]);
    }

    #[test]
    fn cleaning_twice_removes_nothing_more() {
        let mut all: Vec<Record> = (0..900).map(|i| ago(i * 53)).collect();
        let first = plan(all.clone(), NOW);
        assert!(first.remove.len() > 500);
        let gone: HashSet<String> = first.remove.iter().map(|r| r.refname.clone()).collect();
        all.retain(|r| !gone.contains(&r.refname));
        assert!(plan(all, NOW).remove.is_empty());
    }

    #[test]
    fn a_snapshot_from_before_a_loss_stays_for_a_week() {
        let t = |minutes: u64| NOW - minutes * 60;
        let ordinary = |d: u64| at("fox", t(d * D + 5), "claude:stop", "h", 1);
        // Taken by the hook ahead of a destructive command.
        let before = |d: u64| at("fox", t(d * D + 30), store::BEFORE_COMMAND, "h", 1);
        assert_eq!(removed(vec![ordinary(2), before(2)]), NONE);
        assert_eq!(removed(vec![ordinary(8), before(8)]), vec![8 * D + 30]);
        // Taken after a turn, with the work gone by the next one on the same commit.
        let full = |head: &str| at("fox", t(2 * D + 30), "claude:stop", head, 4);
        assert_eq!(removed(vec![ordinary(2), full("h")]), NONE);
        // On another commit the work was most likely committed.
        assert_eq!(removed(vec![ordinary(2), full("other")]), vec![2 * D + 30]);
    }

    #[test]
    fn losing_only_ignored_files_counts_as_a_loss() {
        let with = |time: u64, files: Option<u64>| {
            let mut r = plain(time);
            if let Some(n) = files {
                r.message.push_str(&format!("Vault-Files: {n}\n"));
            }
            r
        };
        let (older, newer) = (NOW - 2 * DAY - 1800, NOW - 2 * DAY - 300);
        for after in [Some(1), None] {
            let kept = removed(vec![with(newer, after), with(older, Some(2))]);
            assert_eq!(kept, NONE, "{after:?}");
        }
        let same = removed(vec![with(newer, Some(2)), with(older, Some(2))]);
        assert_eq!(same.len(), 1);
    }

    #[test]
    fn refs_that_are_not_snapshots_are_never_judged() {
        let old = NOW - 400 * DAY;
        let mut no_key = plain(old);
        no_key.message = "someone's own backup\n".into();
        let mut no_time = plain(old - 1);
        no_time.time = 0;
        let mut deeper = plain(old - 2);
        deeper.refname = "refs/agent-backup/fox/mine/20251101T000000Z-abcdef0".into();
        let mut all = vec![no_key, no_time, deeper];
        all.extend(recent());
        let p = plan(all, NOW);
        assert_eq!((p.remove.len(), p.foreign, p.keep), (0, 3, KEEP_LAST));
    }

    #[test]
    fn a_clock_that_was_wrong_deletes_nothing() {
        // Snapshots dated in the future count as new.
        let mut all: Vec<Record> = (0..30).map(|i| plain(NOW + 90 * DAY + i)).collect();
        all.extend(recent());
        assert!(plan(all, NOW).remove.is_empty());
    }
}
