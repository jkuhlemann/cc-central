//! Well-known file locations. Every path can be overridden by an environment
//! variable so tests and unusual setups don't need to touch `$HOME`.

use std::path::PathBuf;

/// Unix socket the TUI listens on and `cc-report` writes to.
pub fn socket_path() -> PathBuf {
    std::env::var_os("CLAUDE_CENTRAL_SOCK")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp/claude-central.sock"))
}

/// Socket of `cc-central watch`, next to the TUI's so one override moves both.
pub fn watch_socket_path() -> PathBuf {
    let mut p = socket_path().into_os_string();
    p.push(".watch");
    p.into()
}

/// Directory where `cc-report` keeps the last event of every session, so a
/// freshly started TUI immediately knows about agents that are already running.
pub fn spool_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("CLAUDE_CENTRAL_SPOOL") {
        return PathBuf::from(p);
    }
    dirs::cache_dir().unwrap_or_else(std::env::temp_dir).join("claude-central").join("sessions")
}

/// LLM session cards (`g` in the inbox), one `<session id>.json` each.
pub fn cards_dir() -> PathBuf {
    spool_dir().with_file_name("cards")
}

/// Plan limits saved by `cc-report limits`.
pub fn limits_path() -> PathBuf {
    std::env::var_os("CLAUDE_CENTRAL_LIMITS")
        .map(PathBuf::from)
        .unwrap_or_else(|| spool_dir().with_file_name("limits.json"))
}

/// Durable data (the cost history): `~/Library/Application Support/claude-central`
/// on macOS, `~/.local/share/claude-central` on Linux.
pub fn data_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("CLAUDE_CENTRAL_DATA") {
        return PathBuf::from(p);
    }
    dirs::data_dir().unwrap_or_default().join("claude-central")
}

/// Root of the Claude Code configuration (`~/.claude`, or `$CLAUDE_CONFIG_DIR`).
pub fn claude_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("CLAUDE_CONFIG_DIR") {
        return PathBuf::from(p);
    }
    dirs::home_dir().unwrap_or_default().join(".claude")
}

/// `~/.claude/projects` — the JSONL transcripts.
pub fn projects_dir() -> PathBuf {
    claude_dir().join("projects")
}

/// `~/.claude/sessions` — one `<pid>.json` per running Claude Code process.
pub fn sessions_dir() -> PathBuf {
    claude_dir().join("sessions")
}

/// `~/.claude/settings.json` — where the hooks get registered.
pub fn settings_path() -> PathBuf {
    claude_dir().join("settings.json")
}

/// The Herdr app's home (`~/.config/herdr-app` on every platform, or `$HERDR_APP_HOME`).
pub fn herdr_app_dir() -> PathBuf {
    if let Some(p) = std::env::var_os("HERDR_APP_HOME") {
        return PathBuf::from(p);
    }
    dirs::home_dir().unwrap_or_default().join(".config").join("herdr-app")
}

/// Optional pricing override file.
pub fn pricing_override_path() -> PathBuf {
    if let Some(p) = std::env::var_os("CLAUDE_CENTRAL_PRICING") {
        return PathBuf::from(p);
    }
    dirs::config_dir().unwrap_or_default().join("claude-central").join("pricing.json")
}
