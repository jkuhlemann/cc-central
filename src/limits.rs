//! Real plan limits (5-hour and 7-day usage), as Claude Code reports them.
//!
//! Claude Code passes `rate_limits` only to the status line command, so the
//! status line script pipes it on to `cc-report limits`, which merges it into
//! one small file ([`paths::limits_path`]) that `cc-central` reads.
//!
//! Every session reports what its *own* last API response said, without a
//! timestamp, so an idle session keeps repeating old numbers. [`newest`]
//! decides which value is the current one.

use std::fs::File;
use std::io::Read;
use std::os::fd::AsRawFd;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::paths;

/// Percent used at which a window raises an alert.
pub const ALERT_AT: f64 = 80.0;

const MAX_INPUT: u64 = 4 * 1024 * 1024;
const HOUR: i64 = 3600;
/// Reset times this close together (seconds) mean the same window.
const SAME_WINDOW: i64 = 60;
/// An unchanged value is written again only after this many seconds.
const REWRITE_AFTER: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    FiveHour,
    SevenDay,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::FiveHour => "5h",
            Kind::SevenDay => "7d",
        }
    }

    /// Window length in seconds.
    fn length(self) -> i64 {
        match self {
            Kind::FiveHour => 5 * HOUR,
            Kind::SevenDay => 7 * 24 * HOUR,
        }
    }

    /// A value nobody has reported for this long (seconds) is not shown.
    fn max_age(self) -> i64 {
        match self {
            Kind::FiveHour => HOUR,
            Kind::SevenDay => 24 * HOUR,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub used_percentage: f64,
    /// Unix seconds.
    pub resets_at: i64,
    /// Unix seconds when a session last reported this value.
    pub seen_at: i64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub five_hour: Option<Window>,
    pub seven_day: Option<Window>,
}

/// What a window says right now.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Reading {
    Used {
        percent: f64,
        resets_at: i64,
    },
    /// The reset time has passed and no session has reported the next window yet.
    Expired {
        resets_at: i64,
    },
}

impl Window {
    fn too_old(&self, kind: Kind, now: i64) -> bool {
        !(-SAME_WINDOW..=kind.max_age()).contains(&(now - self.seen_at))
    }
}

impl Limits {
    fn get(&self, kind: Kind) -> Option<Window> {
        match kind {
            Kind::FiveHour => self.five_hour,
            Kind::SevenDay => self.seven_day,
        }
    }

    /// `None` when nothing is known or the last report is too old to trust.
    pub fn reading(&self, kind: Kind, now: i64) -> Option<Reading> {
        let w = self.get(kind).filter(|w| !w.too_old(kind, now))?;
        Some(if w.resets_at <= now {
            Reading::Expired { resets_at: w.resets_at }
        } else {
            Reading::Used { percent: w.used_percentage, resets_at: w.resets_at }
        })
    }

    /// For `cc-central snapshot`.
    pub fn to_json(&self, now: i64) -> Value {
        let time = |t: i64| chrono::DateTime::from_timestamp(t, 0).map(|t| t.to_rfc3339());
        let window = |kind| match self.reading(kind, now)? {
            Reading::Used { percent, resets_at } => {
                Some(json!({"used_percentage": percent, "resets_at": time(resets_at), "expired": false}))
            }
            Reading::Expired { resets_at } => {
                Some(json!({"used_percentage": null, "resets_at": time(resets_at), "expired": true}))
            }
        };
        json!({"five_hour": window(Kind::FiveHour), "seven_day": window(Kind::SevenDay)})
    }
}

/// A missing or unreadable file reads as "nothing known".
pub fn load(path: &Path) -> Limits {
    std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// `cc-report limits`: merge the status line JSON on stdin into the limits file.
pub fn report(stdin: impl Read) -> Option<()> {
    let payload: Value = serde_json::from_reader(stdin.take(MAX_INPUT)).ok()?;
    store(&paths::limits_path(), &payload, chrono::Utc::now().timestamp())
}

fn store(path: &Path, payload: &Value, now: i64) -> Option<()> {
    let new = parse(payload, now);
    if new == Limits::default() {
        return None;
    }
    std::fs::create_dir_all(path.parent()?).ok()?;
    // Held for the read-merge-write below; released when the file is closed.
    let _lock = lock(&path.with_extension("lock"))?;
    let old = load(path);
    let merged = Limits {
        five_hour: newest(Kind::FiveHour, old.five_hour, new.five_hour, now),
        seven_day: newest(Kind::SevenDay, old.seven_day, new.seven_day, now),
    };
    if merged == old {
        return Some(());
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_vec(&merged).ok()?).ok()?;
    std::fs::rename(&tmp, path).ok()
}

/// Gives up after ~100 ms: the next status line update reports again.
fn lock(path: &Path) -> Option<File> {
    let file = File::options().create(true).append(true).open(path).ok()?;
    for _ in 0..50 {
        // SAFETY: plain syscall on a descriptor `file` keeps open.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Some(file);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    None
}

/// The usable windows of a status line payload. Drops windows that already
/// reset, and reset times further away than the window is long: such a value
/// would win against every real one.
fn parse(payload: &Value, now: i64) -> Limits {
    let window = |key: &str, kind: Kind| {
        let w = payload.get("rate_limits")?.get(key)?;
        let used_percentage = w.get("used_percentage")?.as_f64().filter(|p| *p >= 0.0)?;
        let resets_at = w.get("resets_at")?.as_f64()? as i64;
        let plausible = resets_at > now && resets_at <= now + kind.length() + HOUR;
        plausible.then_some(Window { used_percentage, resets_at, seen_at: now })
    };
    Limits { five_hour: window("five_hour", Kind::FiveHour), seven_day: window("seven_day", Kind::SevenDay) }
}

/// Pick the current value. The window that resets later is the newer one.
/// Within one window usage only grows, so the higher percentage is the newer
/// one. A stored value nobody has confirmed for [`Kind::max_age`] gives way to
/// any report, so a lowered percentage (plan upgrade) doesn't stick forever.
fn newest(kind: Kind, old: Option<Window>, new: Option<Window>, now: i64) -> Option<Window> {
    let (Some(o), Some(n)) = (old, new) else { return new.or(old) };
    if o.too_old(kind, now) || n.resets_at > o.resets_at + SAME_WINDOW {
        return Some(n);
    }
    if n.resets_at < o.resets_at - SAME_WINDOW || n.used_percentage < o.used_percentage {
        return Some(o);
    }
    if n.used_percentage == o.used_percentage && now - o.seen_at < REWRITE_AFTER {
        return Some(o);
    }
    // keep the first reset time: alerts use it to recognise the window
    Some(Window { resets_at: o.resets_at, ..n })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn payload(five: Option<(f64, i64)>, seven: Option<(f64, i64)>) -> Value {
        let w = |v: Option<(f64, i64)>| v.map(|(p, r)| json!({"used_percentage": p, "resets_at": r}));
        let mut limits = serde_json::Map::new();
        for (key, v) in [("five_hour", w(five)), ("seven_day", w(seven))] {
            if let Some(v) = v {
                limits.insert(key.into(), v);
            }
        }
        json!({"session_id": "s", "rate_limits": limits})
    }

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("cc-limits-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("limits.json")
    }

    fn used(l: &Limits, kind: Kind, now: i64) -> Option<f64> {
        match l.reading(kind, now)? {
            Reading::Used { percent, .. } => Some(percent),
            Reading::Expired { .. } => None,
        }
    }

    #[test]
    fn keeps_the_newest_real_value() {
        let path = temp("newest");
        let reset = NOW + 2 * HOUR;
        let put = |p: Value, now| {
            store(&path, &p, now);
            load(&path)
        };
        put(payload(Some((40.0, reset)), Some((10.0, NOW + 90 * HOUR))), NOW);
        // an idle session repeats an older, lower value
        let l = put(payload(Some((25.0, reset)), None), NOW + 5);
        assert_eq!(used(&l, Kind::FiveHour, NOW + 5), Some(40.0));
        // ...and a missing window doesn't erase a known one
        assert_eq!(used(&l, Kind::SevenDay, NOW + 5), Some(10.0));
        // usage grew; a jittering reset time is still the same window
        let l = put(payload(Some((45.0, reset + 1)), None), NOW + 10);
        assert_eq!(l.five_hour, Some(Window { used_percentage: 45.0, resets_at: reset, seen_at: NOW + 10 }));
        // next window starts low and wins; the previous one can't come back
        let later = reset + 5 * HOUR;
        put(payload(Some((2.0, later)), None), reset + 60);
        let l = put(payload(Some((99.0, reset)), None), reset + 70);
        assert_eq!(used(&l, Kind::FiveHour, reset + 70), Some(2.0));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn useless_payloads_write_nothing() {
        let path = temp("useless");
        for p in [
            json!(null),
            json!([1]),
            json!({"session_id": "s"}),
            json!({"rate_limits": null}),
            json!({"rate_limits": {"five_hour": {"used_percentage": null, "resets_at": NOW + 60}}}),
            json!({"rate_limits": {"five_hour": {"used_percentage": 50}}}),
            payload(Some((50.0, NOW - 1)), None),
            payload(Some((50.0, NOW + 100 * HOUR)), None),
        ] {
            store(&path, &p, NOW);
            assert!(!path.exists(), "{p}");
        }
    }

    #[test]
    fn unchanged_value_is_rewritten_once_a_minute() {
        let w = |seen_at| Some(Window { used_percentage: 5.0, resets_at: NOW + HOUR, seen_at });
        assert_eq!(newest(Kind::FiveHour, w(NOW), w(NOW + 30), NOW + 30), w(NOW));
        assert_eq!(newest(Kind::FiveHour, w(NOW), w(NOW + 60), NOW + 60), w(NOW + 60));
    }

    #[test]
    fn expired_and_old_windows() {
        let l = Limits {
            five_hour: Some(Window { used_percentage: 90.0, resets_at: NOW + 600, seen_at: NOW }),
            seven_day: Some(Window { used_percentage: 30.0, resets_at: NOW + 50 * HOUR, seen_at: NOW }),
        };
        assert_eq!(used(&l, Kind::FiveHour, NOW + 599), Some(90.0));
        assert_eq!(l.reading(Kind::FiveHour, NOW + 600), Some(Reading::Expired { resets_at: NOW + 600 }));
        assert_eq!(l.reading(Kind::FiveHour, NOW + HOUR + 1), None);
        assert_eq!(used(&l, Kind::SevenDay, NOW + HOUR + 1), Some(30.0));
        assert_eq!(l.reading(Kind::SevenDay, NOW + 24 * HOUR + 1), None);
        // a value nobody confirmed for that long also yields to a lower report
        let low = Some(Window { used_percentage: 3.0, resets_at: NOW + 50 * HOUR, seen_at: NOW + 25 * HOUR });
        assert_eq!(newest(Kind::SevenDay, l.seven_day, low, NOW + 25 * HOUR), low);

        let j = l.to_json(NOW + 600);
        assert_eq!(j["five_hour"]["expired"], true);
        assert!(j["five_hour"]["used_percentage"].is_null());
        assert_eq!(j["seven_day"]["used_percentage"], 30.0);
        assert!(Limits::default().to_json(NOW)["five_hour"].is_null());
    }

    #[test]
    fn concurrent_reports_keep_the_highest_value() {
        let path = temp("race");
        std::thread::scope(|s| {
            for i in 0..8 {
                let path = &path;
                s.spawn(move || {
                    for j in 0..10 {
                        let p = payload(Some(((i * 10 + j) as f64, NOW + HOUR)), None);
                        // a busy lock gives up; a live status line reports again
                        while store(path, &p, NOW).is_none() {}
                    }
                });
            }
        });
        assert_eq!(used(&load(&path), Kind::FiveHour, NOW), Some(79.0));
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }
}
