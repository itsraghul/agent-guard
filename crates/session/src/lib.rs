//! Shared pieces for `wt-guard` and `agentscope`.
//!
//! Implemented so far: state paths. Planned (see `docs/plan.md`): session ids and parsing of
//! agent hook payloads.

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;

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
