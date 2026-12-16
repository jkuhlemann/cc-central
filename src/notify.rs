//! Turns new [`Alert`]s into a desktop notification or a terminal bell.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::process::{Command, Stdio};

use chrono::{DateTime, Utc};

use crate::limits::{ALERT_AT, Kind, Limits, Reading};
use crate::mux::{self, Router, ZellijMode};
use crate::state::{Alert, State};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, clap::ValueEnum)]
pub enum Mode {
    /// macOS notification via `terminal-notifier` (click focuses the pane),
    /// else `osascript`.
    #[default]
    Desktop,
    /// Terminal bell (BEL), for terminals that flash the tab.
    Bell,
    Off,
}

#[derive(Default)]
pub struct Notifier {
    pub mode: Mode,
    /// Global options the `focus` command of a clicked notification needs.
    focus_args: Vec<String>,
    seen: HashSet<(String, Alert)>,
    primed: bool,
    /// Plan windows (by reset time) already announced; `None` before the first check.
    limits_seen: Option<HashSet<(Kind, i64)>>,
}

impl Notifier {
    pub fn new(mode: Mode, router: &Router) -> Self {
        let mut focus_args = Vec::new();
        if router.zellij_mode == ZellijMode::Pipe {
            focus_args.extend(["--zellij-mode".to_string(), "pipe".to_string()]);
        }
        if let Some(sock) = &router.herdr_socket {
            focus_args.extend(["--herdr-socket".to_string(), sock.clone()]);
        }
        Self { mode, focus_args, ..Default::default() }
    }

    /// Fire for alerts that weren't there on the previous check. The first
    /// check only records what is already pending at startup.
    /// `conflicts`: [`State::conflict_labels`], computed once by the caller.
    pub fn check(&mut self, state: &State, conflicts: &HashMap<String, String>, now: DateTime<Utc>) {
        let current: HashSet<_> = state.alerts(now).into_iter().collect();
        if self.primed && self.mode != Mode::Off {
            for (sid, alert) in current.difference(&self.seen) {
                let Some(agent) = state.agents.get(sid) else { continue };
                let body = match alert {
                    Alert::Blocked | Alert::Error | Alert::Done => agent.status.label(),
                    Alert::Stale => format!("quiet: {}", agent.status.label()),
                    Alert::Loop => format!("same tool call {}× in a row", agent.repeats),
                    Alert::Context => {
                        format!("context {:.0}% full", state.context_frac(sid).unwrap_or(0.0) * 100.0)
                    }
                    Alert::Conflict => conflicts.get(sid).cloned().unwrap_or_default(),
                };
                self.send(sid, &state.display_name(agent), &body);
            }
        }
        self.primed = true;
        self.seen = current;
    }

    /// Fire once per plan window that reaches [`ALERT_AT`]. Global, not tied to
    /// a session. Like [`Self::check`], the first call only records.
    pub fn check_limits(&mut self, limits: &Limits, now: DateTime<Utc>) {
        for (title, body) in self.new_limit_alerts(limits, now.timestamp()) {
            self.send("", &title, &body);
        }
    }

    fn new_limit_alerts(&mut self, limits: &Limits, now: i64) -> Vec<(String, String)> {
        let primed = self.limits_seen.is_some();
        let seen = self.limits_seen.get_or_insert_default();
        let mut out = Vec::new();
        for kind in [Kind::FiveHour, Kind::SevenDay] {
            if let Some(Reading::Used { percent, resets_at }) = limits.reading(kind, now)
                && percent >= ALERT_AT
                && seen.insert((kind, resets_at))
                && primed
            {
                let left = crate::ui::fmt_left(resets_at - now);
                out.push((format!("{} plan limit", kind.label()), format!("{percent:.0}% used, resets in {left}")));
            }
        }
        out
    }

    /// `sid`: session a click focuses; empty when the alert is about none.
    fn send(&self, sid: &str, title: &str, body: &str) {
        match self.mode {
            Mode::Desktop => {
                let mut click = Command::new("terminal-notifier");
                // a leading backslash is stripped again; without it values
                // starting with `[`, `(`, `-` … are parsed as something else
                click.args(["-title", &format!("\\{title}"), "-message", &format!("\\{body}")]);
                if let Some(c) = focus_command(sid, &self.focus_args) {
                    click.args(["-execute", &format!("\\{c}")]);
                }
                click.stdin(Stdio::null());
                // text goes in as argv, never spliced into the script
                let mut plain = Command::new("osascript");
                plain.args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display notification (item 2 of argv) with title (item 1 of argv)",
                    "-e",
                    "end run",
                    title,
                    body,
                ]);
                // reap the child off the UI thread
                std::thread::spawn(move || {
                    // not installed, or not allowed to notify
                    if !click.output().is_ok_and(|o| o.status.success()) {
                        let _ = plain.output();
                    }
                });
            }
            Mode::Bell => {
                let _ = std::io::stdout().write_all(b"\x07").and_then(|_| std::io::stdout().flush());
            }
            Mode::Off => {}
        }
    }
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// `sh -c` line that focuses the session's pane, run by `terminal-notifier` in
/// a fresh environment when the notification is clicked.
fn focus_command(sid: &str, args: &[String]) -> Option<String> {
    if !mux::is_session_id(sid) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let mut words = Vec::new();
    if let Ok(spool) = std::env::var("CLAUDE_CENTRAL_SPOOL") {
        words.push(format!("CLAUDE_CENTRAL_SPOOL={}", sh_quote(&spool)));
    }
    words.push(sh_quote(exe.to_str()?));
    words.extend(args.iter().map(|a| sh_quote(a)));
    words.push(format!("focus {}", sh_quote(sid)));
    Some(words.join(" "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::Window;

    #[test]
    fn focus_command_survives_the_shell() {
        let evil = "/a b/$(touch x)'; echo pwned; '".to_string();
        let cmd = focus_command("abc-1", &["--herdr-socket".into(), evil.clone()]).unwrap();
        // let a real shell split it, printing the words instead of running them
        let out = Command::new("sh").args(["-c", &format!("printf '%s\\n' {cmd}")]).output().unwrap();
        let words: Vec<_> = std::str::from_utf8(&out.stdout).unwrap().lines().rev().take(4).collect();
        assert_eq!(words, ["abc-1", "focus", evil.as_str(), "--herdr-socket"]);
        for bad in ["", "a b", "$(id)", "x';id;'", "../x"] {
            assert_eq!(focus_command(bad, &[]), None, "{bad}");
        }
    }

    #[test]
    fn limit_alert_fires_once_per_window() {
        let at = |pct: f64, resets_at: i64| Limits {
            five_hour: Some(Window { used_percentage: pct, resets_at, seen_at: 0 }),
            ..Default::default()
        };
        let mut n = Notifier::default();
        assert!(n.new_limit_alerts(&at(50.0, 1000), 0).is_empty());
        assert!(n.new_limit_alerts(&at(79.9, 1000), 0).is_empty());
        let fired = n.new_limit_alerts(&at(80.0, 1000), 0);
        assert_eq!(fired, [("5h plan limit".to_string(), "80% used, resets in 0h 16m".to_string())]);
        assert!(n.new_limit_alerts(&at(95.0, 1000), 0).is_empty());
        // expired: the old percentage says nothing about the next window
        assert!(n.new_limit_alerts(&at(95.0, 1000), 1000).is_empty());
        assert_eq!(n.new_limit_alerts(&at(81.0, 3000), 1000).len(), 1);

        // already above the threshold at startup: recorded, not announced
        let mut n = Notifier::default();
        assert!(n.new_limit_alerts(&at(90.0, 1000), 0).is_empty());
        assert!(n.new_limit_alerts(&at(91.0, 1000), 0).is_empty());
    }
}
