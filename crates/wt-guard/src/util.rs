//! Small helpers with no dependencies: hashing for names, UTC time formatting, JSON strings.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// FNV-1a, 64 bit. Used for directory and ref names, where it must stay stable across
/// versions of the tool. Not used where a collision could hide data.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// A 128-bit fingerprint as 32 hex digits, for telling apart the states one worktree goes
/// through. Not cryptographic: nobody gains by forging one, and a chance collision would
/// skip a single snapshot.
pub fn fingerprint(bytes: &[u8]) -> String {
    let forward = fnv1a64(bytes);
    // The second half reads the bytes backwards, starting from the first half, so the two
    // do not fail together.
    let mut backward = forward ^ 0x9e37_79b9_7f4a_7c15;
    for b in bytes.iter().rev() {
        backward ^= u64::from(*b);
        backward = backward.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{forward:016x}{backward:016x}")
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// (year, month, day, hour, minute, second) in UTC for seconds since the epoch.
fn civil(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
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

/// `20261224T100144Z`: sorts by time as plain text, and is valid inside a ref name.
pub fn utc_stamp(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}Z")
}

/// `20261224T100144.482913Z`: the same with microseconds. Snapshot refs are named with it, so
/// that several snapshots taken within one second still sort in the order they were taken.
pub fn utc_stamp_micros(since_epoch: Duration) -> String {
    let (y, mo, d, h, mi, s) = civil(since_epoch.as_secs());
    let micros = since_epoch.subsec_micros();
    format!("{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}.{micros:06}Z")
}

pub fn since_epoch() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

/// `2026-12-24T10:01:44Z`.
pub fn utc_iso(secs: u64) -> String {
    let (y, mo, d, h, mi, s) = civil(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

/// A short "how long ago" for listings.
pub fn ago(now: u64, then: u64) -> String {
    let d = now.saturating_sub(then);
    match d {
        0..=59 => "just now".to_string(),
        60..=3_599 => format!("{} min ago", d / 60),
        3_600..=86_399 => format!("{} h ago", d / 3_600),
        _ => format!("{} d ago", d / 86_400),
    }
}

/// A JSON string literal, quotes included.
pub fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// A path for display: relative to `base` when it is inside it, otherwise with the home
/// directory shown as `~`.
pub fn display_path(path: &Path, base: Option<&Path>) -> String {
    if let Some(rel) = base.and_then(|b| path.strip_prefix(b).ok()) {
        if rel.as_os_str().is_empty() {
            return ".".to_string();
        }
        return rel.display().to_string();
    }
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(rel) = path.strip_prefix(Path::new(&home))
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamps_match_known_dates() {
        assert_eq!(utc_stamp(0), "19700101T000000Z");
        assert_eq!(utc_iso(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(utc_iso(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(utc_stamp(1_798_106_504), "20261224T100144Z");
        let precise = |micros: u32| utc_stamp_micros(Duration::new(1_798_106_504, micros * 1000));
        assert_eq!(precise(482_913), "20261224T100144.482913Z");
        assert_eq!(precise(7), "20261224T100144.000007Z");
        assert!(
            precise(9) < precise(10)
                && precise(999_999) < utc_stamp_micros(Duration::new(1_798_106_505, 0))
        );
    }

    #[test]
    fn fnv_is_the_published_function() {
        assert_eq!(fnv1a64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fingerprint(b"ab").len(), 32);
        assert_ne!(fingerprint(b"ab"), fingerprint(b"ba"));
        assert_ne!(fingerprint(b"ab")[16..], fingerprint(b"ac")[16..]);
    }

    #[test]
    fn json_strings_escape_what_json_requires() {
        assert_eq!(json_string("a\"b\\c\n\u{1}"), "\"a\\\"b\\\\c\\n\\u0001\"");
    }

    #[test]
    fn ago_picks_a_unit() {
        assert_eq!(ago(100, 90), "just now");
        assert_eq!(ago(1_000, 700), "5 min ago");
        assert_eq!(ago(10_000, 0), "2 h ago");
        assert_eq!(ago(200_000, 0), "2 d ago");
    }
}
