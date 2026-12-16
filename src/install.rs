//! `cc-central install-hooks` / `uninstall-hooks`: register `cc-report` for
//! every relevant lifecycle event in `~/.claude/settings.json`.

use std::path::Path;

use anyhow::{Context, Result, bail};
use serde_json::{Map, Value, json};

pub const EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "Notification",
    "PermissionDenied",
    "PostToolBatch",
    "Elicitation",
    "ElicitationResult",
    "Stop",
    "StopFailure",
    "SubagentStart",
    "SubagentStop",
    "PreCompact",
    "PostCompact",
    "PostModelSwitch",
    "CwdChanged",
    "SessionEnd",
];

/// Transcript retention set when `cleanupPeriodDays` is absent (Claude Code's
/// default is 30; `0` would disable transcripts entirely, so never write that).
pub const RETENTION_DAYS: u64 = 365;

/// Set `cleanupPeriodDays` if the user hasn't chosen one. Returns whether it changed.
pub fn ensure_retention(settings: &mut Value) -> Result<bool> {
    let root = settings.as_object_mut().context("settings.json is not a JSON object")?;
    if root.contains_key("cleanupPeriodDays") {
        return Ok(false);
    }
    root.insert("cleanupPeriodDays".into(), json!(RETENTION_DAYS));
    Ok(true)
}

/// Hook timeout in seconds: `PermissionRequest` waits for an answer from the
/// dashboard (cc-report gives up after 590 s), everything else is fire-and-forget.
fn timeout_for(event: &str) -> u64 {
    if event == "PermissionRequest" { 600 } else { 5 }
}

fn is_ours(hook: &Value, command: &str) -> bool {
    hook.get("command").and_then(Value::as_str).is_some_and(|c| c == command || c.ends_with("/cc-report"))
}

/// Add `command` to every event; idempotent. Returns the number of events changed.
pub fn add_hooks(settings: &mut Value, command: &str) -> Result<usize> {
    let root = settings.as_object_mut().context("settings.json is not a JSON object")?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().context("`hooks` is not an object")?;
    let mut changed = 0;
    for ev in EVENTS {
        let groups = hooks.entry(*ev).or_insert_with(|| json!([]));
        let Some(groups) = groups.as_array_mut() else {
            bail!("hooks.{ev} is not an array");
        };
        let timeout = timeout_for(ev);
        let ours = groups
            .iter_mut()
            .filter_map(|g| g.get_mut("hooks").and_then(Value::as_array_mut))
            .flatten()
            .find(|h| is_ours(h, command));
        match ours {
            Some(h) if h.get("timeout") != Some(&json!(timeout)) => {
                h["timeout"] = json!(timeout);
                changed += 1;
            }
            Some(_) => {}
            None => {
                groups.push(json!({ "hooks": [{ "type": "command", "command": command, "timeout": timeout }] }));
                changed += 1;
            }
        }
    }
    Ok(changed)
}

/// Remove every hook pointing at cc-report. Returns the number of hooks removed.
pub fn remove_hooks(settings: &mut Value, command: &str) -> usize {
    let Some(hooks) = settings.get_mut("hooks").and_then(Value::as_object_mut) else {
        return 0;
    };
    let mut removed = 0;
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else { continue };
        for g in groups.iter_mut() {
            if let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                let before = hs.len();
                hs.retain(|h| !is_ours(h, command));
                removed += before - hs.len();
            }
        }
        groups.retain(|g| g.get("hooks").and_then(Value::as_array).is_none_or(|hs| !hs.is_empty()));
    }
    hooks.retain(|_, g| g.as_array().is_none_or(|a| !a.is_empty()));
    if hooks.is_empty()
        && let Some(root) = settings.as_object_mut()
    {
        root.remove("hooks");
    }
    removed
}

pub fn load(path: &Path) -> Result<Value> {
    match std::fs::read_to_string(path) {
        Ok(s) if !s.trim().is_empty() => {
            serde_json::from_str(&s).with_context(|| format!("parsing {}", path.display()))
        }
        Ok(_) => Ok(Value::Object(Map::new())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Value::Object(Map::new())),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

pub fn save(path: &Path, settings: &Value) -> Result<Option<std::path::PathBuf>> {
    let mut backup = None;
    if path.exists() {
        let b = path.with_extension(format!("json.bak-{}", chrono::Local::now().format("%Y%m%d-%H%M%S")));
        std::fs::copy(path, &b).with_context(|| format!("backing up to {}", b.display()))?;
        backup = Some(b);
    } else if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.cc-central.tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(settings)? + "\n")?;
    std::fs::rename(&tmp, path)?;
    Ok(backup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_is_idempotent_and_preserves_other_hooks() {
        let mut s = json!({
            "model": "opus",
            "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "say done" }] }] }
        });
        assert_eq!(add_hooks(&mut s, "~/.local/bin/cc-report").unwrap(), EVENTS.len());
        assert_eq!(add_hooks(&mut s, "~/.local/bin/cc-report").unwrap(), 0);
        assert_eq!(s["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"], 600);
        // an install from before the approve feature gets its timeout raised
        s["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"] = json!(5);
        assert_eq!(add_hooks(&mut s, "~/.local/bin/cc-report").unwrap(), 1);
        assert_eq!(s["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"], 600);
        assert_eq!(s["hooks"]["Stop"].as_array().unwrap().len(), 2);
        assert_eq!(remove_hooks(&mut s, "~/.local/bin/cc-report"), EVENTS.len());
        assert_eq!(s["hooks"].as_object().unwrap().len(), 1);
        assert_eq!(s["hooks"]["Stop"][0]["hooks"][0]["command"], "say done");
        assert_eq!(s["model"], "opus");
    }

    #[test]
    fn retention_only_set_when_absent() {
        let mut s = json!({});
        assert!(ensure_retention(&mut s).unwrap());
        assert_eq!(s["cleanupPeriodDays"], RETENTION_DAYS);
        assert!(!ensure_retention(&mut s).unwrap());
        let mut s = json!({ "cleanupPeriodDays": 7 });
        assert!(!ensure_retention(&mut s).unwrap());
        assert_eq!(s["cleanupPeriodDays"], 7);
    }
}
