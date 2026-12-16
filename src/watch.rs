//! `cc-central watch`: the TUI's alerts without the TUI, plus the LaunchAgent
//! that runs it at login and `cc-central focus` for clicks on notifications.
//!
//! `cc-report` sends every event to a second socket next to the dashboard's
//! (`<socket>.watch`) and never waits for an answer there, so permission
//! requests stay between it and the TUI. While a TUI is listening on its own
//! socket, watch keeps tracking but stays quiet; a crashed TUI refuses
//! connections, so there is no lock to go stale.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use chrono::Utc;

use crate::app::Msg;
use crate::mux::{self, Router};
use crate::notify::{Mode, Notifier};
use crate::pricing::PriceTable;
use crate::state::State;
use crate::transcripts::Reader;
use crate::{app, limits, paths, sessions, socket};

const TICK: Duration = Duration::from_secs(2);
/// Probe for dead Claude Code processes every this many ticks.
const LIVENESS_EVERY_TICKS: u64 = 5;
/// How much of an already long transcript is read when a session is first
/// seen; enough for the latest usage line (context fill).
const TAIL_BYTES: u64 = 1024 * 1024;
/// `read_spool` deletes older files. Pruning is the TUI's job (`--retention-days`).
const KEEP_SPOOL: Duration = Duration::from_secs(3650 * 86400);

pub const LABEL: &str = "com.claude-central.watch";

/// Run until killed.
pub fn run(context_limit: Option<u64>, router: &Router) -> Result<()> {
    let sock = paths::watch_socket_path();
    let (tx, rx) = mpsc::channel();
    socket::spawn(socket::bind(&sock)?, tx.clone());

    let mut state = State::new(PriceTable::load(), false, context_limit);
    for ev in socket::read_spool(&paths::spool_dir(), KEEP_SPOOL) {
        state.apply_hook(ev);
    }
    if let Some(live) = sessions::live_sessions(&paths::sessions_dir()) {
        state.retire_missing(&live, Utc::now());
    }
    let mut notifier = Notifier::new(Mode::Desktop, router);
    let mut readers = HashMap::new();
    let mut tui_before = tui_running();
    for tick in 0u64.. {
        if tick > 0 {
            std::thread::sleep(TICK);
        }
        // /tmp cleaners may remove the socket of a process that runs for weeks
        if !sock.exists() {
            socket::spawn(socket::bind(&sock)?, tx.clone());
        }
        while tick > 0
            && let Ok(msg) = rx.try_recv()
        {
            // a dropped reply channel just closes the connection; cc-report isn't waiting on it
            if let Msg::Hook(ev) | Msg::Permission(ev, _) = msg {
                state.apply_hook(*ev);
            }
        }
        if tick.is_multiple_of(LIVENESS_EVERY_TICKS) {
            app::reap_dead(&mut state);
        }
        // closed sessions raise no alerts; drop them so memory stays flat
        state.clear_offline().iter().for_each(|sid| state.forget(sid));
        read_transcripts(&mut state, &mut readers);

        // the TUI may have announced something just before it quit
        let tui = tui_running();
        notifier.mode = if tui || tui_before { Mode::Off } else { Mode::Desktop };
        tui_before = tui;
        let now = Utc::now();
        notifier.check(&state, &state.conflict_labels(now), now);
        notifier.check_limits(&limits::load(&paths::limits_path()), now);
        if tick == 0 {
            eprintln!("watching {} agent(s) on {}", state.agents.len(), sock.display());
        }
    }
    Ok(())
}

fn tui_running() -> bool {
    UnixStream::connect(paths::socket_path()).is_ok()
}

/// New lines of the open sessions' own transcripts (one reader per session, so
/// its offsets and dedup keys go away with it).
fn read_transcripts(state: &mut State, readers: &mut HashMap<String, Reader>) {
    readers.retain(|sid, _| state.agents.contains_key(sid));
    let mut lines = Vec::new();
    for a in state.agents.values() {
        if let Some(path) = &a.transcript_path {
            let reader = readers.entry(a.session_id.clone()).or_default();
            reader.start_at_tail(path, TAIL_BYTES);
            lines.extend(reader.read_new(path));
        }
    }
    if !lines.is_empty() {
        state.apply_lines(lines);
    }
}

/// launchd and clicked notifications start us with `/usr/bin:/bin:…`; add the
/// places where `hc`, `herdr-app`, `terminal-notifier`, `tmux` etc. live.
pub fn full_path(current: Option<OsString>, home: &Path) -> OsString {
    let mut dirs: Vec<PathBuf> = current.iter().flat_map(std::env::split_paths).collect();
    let extra = [home.join(".local/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into(), home.join(".cargo/bin")];
    dirs.extend(extra);
    let mut seen = HashSet::new();
    dirs.retain(|d| seen.insert(d.clone()));
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Bring the pane of `session_id` to the front, going by its latest hook event.
pub fn focus(session_id: &str, router: &Router) -> Result<String> {
    if !mux::is_session_id(session_id) {
        bail!("unexpected session id {session_id:?}");
    }
    let file = socket::spool_file(&paths::spool_dir(), session_id);
    let raw = std::fs::read_to_string(&file).with_context(|| format!("no known session {session_id}"))?;
    let mut state = State::new(PriceTable::default(), false, None);
    state.apply_hook(serde_json::from_str(raw.trim())?);
    let agent = state.agents.get(session_id).context("spool file of another session")?;
    let done = router.focus(agent)?;
    mux::raise_app(agent);
    Ok(done)
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn plist(argv: &[String], env: &[(String, String)], log: &Path) -> String {
    let args: String = argv.iter().map(|a| format!("    <string>{}</string>\n", xml(a))).collect();
    let env: String =
        env.iter().map(|(k, v)| format!("    <key>{}</key>\n    <string>{}</string>\n", xml(k), xml(v))).collect();
    let log = xml(&log.display().to_string());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{LABEL}</string>
  <key>ProgramArguments</key>
  <array>
{args}  </array>
  <key>EnvironmentVariables</key>
  <dict>
{env}  </dict>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>30</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardErrorPath</key>
  <string>{log}</string>
</dict>
</plist>
"#
    )
}

fn agent_path() -> Result<PathBuf> {
    if !cfg!(target_os = "macos") {
        bail!("LaunchAgents exist only on macOS; run `cc-central watch` from your own service manager");
    }
    Ok(dirs::home_dir().context("no home directory")?.join(format!("Library/LaunchAgents/{LABEL}.plist")))
}

fn launchctl(args: &[&str]) -> Result<()> {
    let out = Command::new("launchctl").args(args).output().context("running launchctl")?;
    if !out.status.success() {
        bail!("launchctl {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(())
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Write the LaunchAgent and (re)start it. `flags` are global options to run it with.
pub fn install(flags: Vec<String>, dry_run: bool) -> Result<()> {
    let path = agent_path()?;
    let exe = std::env::current_exe()?.canonicalize()?;
    let mut argv = vec![exe.display().to_string()];
    argv.extend(flags);
    argv.push("watch".into());
    // launchd doesn't see the shell's environment; keep overrides that decide where we look
    let env: Vec<_> = [
        "CLAUDE_CONFIG_DIR",
        "CLAUDE_CENTRAL_SOCK",
        "CLAUDE_CENTRAL_SPOOL",
        "CLAUDE_CENTRAL_LIMITS",
        "CLAUDE_CENTRAL_PRICING",
        "HERDR_APP_HOME",
    ]
    .iter()
    .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| (k.to_string(), v)))
    .collect();
    let log = dirs::home_dir().context("no home directory")?.join("Library/Logs/claude-central-watch.log");
    let text = plist(&argv, &env, &log);
    let (domain, file) = (domain(), path.display().to_string());
    if dry_run {
        print!("{text}");
        eprintln!("would write {file} and run `launchctl bootstrap {domain} {file}`");
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, text).with_context(|| format!("writing {file}"))?;
    let _ = launchctl(&["bootout", &format!("{domain}/{LABEL}")]);
    // bootout returns before the old job is gone and bootstrap fails until then
    let mut result = launchctl(&["bootstrap", &domain, &file]);
    for _ in 0..20 {
        if result.is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
        result = launchctl(&["bootstrap", &domain, &file]);
    }
    result?;
    println!("started {LABEL}; it runs at every login ({file}, log: {})", log.display());
    Ok(())
}

pub fn uninstall(dry_run: bool) -> Result<()> {
    let path = agent_path()?;
    let target = format!("{}/{LABEL}", domain());
    if dry_run {
        println!("would run `launchctl bootout {target}` and remove {}", path.display());
        return Ok(());
    }
    let stopped = launchctl(&["bootout", &target]);
    if !path.exists() {
        println!("not installed ({} does not exist)", path.display());
        return Ok(());
    }
    std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    println!("removed {}", path.display());
    if let Err(e) = stopped {
        println!("it was not running ({e})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_gets_tool_dirs_once() {
        let p = full_path(Some("/usr/bin:/opt/homebrew/bin".into()), Path::new("/h"));
        assert_eq!(p, "/usr/bin:/opt/homebrew/bin:/h/.local/bin:/usr/local/bin:/h/.cargo/bin");
        assert!(full_path(None, Path::new("/h")).to_str().unwrap().starts_with("/h/.local/bin"));
    }

    #[test]
    fn plist_escapes_values() {
        let env = [("CLAUDE_CONFIG_DIR".to_string(), "/a&b".to_string())];
        let p = plist(&["/x/<y>/cc-central".into(), "watch".into()], &env, Path::new("/l.log"));
        assert!(p.contains("<string>/x/&lt;y&gt;/cc-central</string>\n    <string>watch</string>"));
        assert!(p.contains("<key>CLAUDE_CONFIG_DIR</key>\n    <string>/a&amp;b</string>"));
    }

    #[test]
    fn focus_refuses_paths_as_session_id() {
        let router = Router { zellij_mode: mux::ZellijMode::Tab, herdr_socket: None };
        assert!(focus("../../etc/x", &router).unwrap_err().to_string().contains("unexpected session id"));
        assert!(focus("", &router).is_err());
    }
}
