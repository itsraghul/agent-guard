//! Shared pieces for `wt-guard` and `sweepup`.
//!
//! State paths, the session variable and UTC time.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

/// Set by `sweepup` for the agent and all it starts: the id of the session. `wt-guard` notes it
/// in the snapshots it takes there.
pub const SESSION_VAR: &str = "SWEEPUP_SESSION";

/// Where a tool keeps its state: `${XDG_STATE_HOME:-~/.local/state}/<tool>`.
///
/// The same rule is used on every platform so that other tools can find the directory.
/// Returns `None` when neither `XDG_STATE_HOME` nor `HOME` holds an absolute path.
pub fn state_dir(tool: &str) -> Option<PathBuf> {
    state_dir_from(env::var_os("XDG_STATE_HOME"), env::var_os("HOME"), tool)
}

fn state_dir_from(xdg: Option<OsString>, home: Option<OsString>, tool: &str) -> Option<PathBuf> {
    let xdg = xdg.map(PathBuf::from).filter(|p| p.is_absolute());
    let base = match xdg {
        Some(dir) => dir,
        None => {
            let home = PathBuf::from(home?);
            if !home.is_absolute() {
                return None;
            }
            home.join(".local").join("state")
        }
    };
    Some(base.join(tool))
}

/// (year, month, day, hour, minute, second) in UTC for seconds since the epoch.
pub fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    // Days to civil date, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day, rem / 3_600, rem % 3_600 / 60, rem % 60)
}

/// `2026-12-24T10:01:44Z`.
pub fn utc_iso(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    #[test]
    fn xdg_state_home_wins_when_absolute() {
        let got = state_dir_from(os("/x/state"), os("/home/u"), "wt-guard");
        assert_eq!(got, Some(PathBuf::from("/x/state/wt-guard")));
    }

    #[test]
    fn falls_back_to_home() {
        let got = state_dir_from(None, os("/home/u"), "wt-guard");
        assert_eq!(got, Some(PathBuf::from("/home/u/.local/state/wt-guard")));
        let got = state_dir_from(os("relative"), os("/home/u"), "wt-guard");
        assert_eq!(got, Some(PathBuf::from("/home/u/.local/state/wt-guard")));
    }

    #[test]
    fn none_without_a_usable_base() {
        assert_eq!(state_dir_from(None, None, "wt-guard"), None);
        assert_eq!(state_dir_from(None, os("relative"), "wt-guard"), None);
    }
}
