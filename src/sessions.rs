//! Liveness from `~/.claude/sessions/<pid>.json`, the per-process file Claude
//! Code writes for its own peer-session list. Undocumented: anything that does
//! not parse is ignored, so a format change degrades to "no liveness", never
//! to a false OFFLINE.

use std::collections::HashSet;
use std::path::Path;

use serde::Deserialize;

#[derive(Deserialize)]
struct Entry {
    pid: i32,
    #[serde(rename = "sessionId")]
    session_id: String,
}

/// `kill(pid, 0)` probes without signalling; EPERM still means the process exists.
fn alive(pid: i32) -> bool {
    if pid <= 0 {
        return true;
    }
    if unsafe { libc::kill(pid, 0) } == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// `(pid, session id)` of every parseable session file.
pub fn entries(dir: &Path) -> Vec<(i32, String)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .filter_map(|s| serde_json::from_str::<Entry>(&s).ok())
        .map(|e| (e.pid, e.session_id))
        .collect()
}

/// Session ids whose Claude Code process is gone. An id with any live pid file
/// is not dead (`claude --resume` keeps the id under a new pid).
// ponytail: pid reuse after a crash can hide a dead session until the next
// SessionEnd; walk the process tree if it ever matters.
pub fn dead_sessions(dir: &Path) -> Vec<String> {
    let (live, dead): (Vec<_>, Vec<_>) = entries(dir).into_iter().partition(|(pid, _)| alive(*pid));
    let live: HashSet<String> = live.into_iter().map(|(_, id)| id).collect();
    dead.into_iter().map(|(_, id)| id).filter(|id| !live.contains(id)).collect()
}

/// Session ids of running Claude Code processes, or `None` when the directory
/// can't be trusted (unreadable, or a `.json` file that no longer parses —
/// i.e. the undocumented format changed). Callers must treat `None` as "unknown".
pub fn live_sessions(dir: &Path) -> Option<HashSet<String>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut live = HashSet::new();
    for p in rd.flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "json")) {
        let e: Entry = serde_json::from_str(&std::fs::read_to_string(&p).ok()?).ok()?;
        if alive(e.pid) {
            live.insert(e.session_id);
        }
    }
    Some(live)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_set_or_unknown() {
        let dir = std::env::temp_dir().join(format!("ccc-live-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        std::fs::write(dir.join(format!("{me}.json")), format!(r#"{{"pid":{me},"sessionId":"live"}}"#)).unwrap();
        std::fs::write(dir.join("2147483000.json"), r#"{"pid":2147483000,"sessionId":"dead"}"#).unwrap();
        assert_eq!(live_sessions(&dir), Some(HashSet::from(["live".to_string()])));
        std::fs::write(dir.join("garbage.json"), "not json").unwrap();
        assert_eq!(live_sessions(&dir), None);
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(live_sessions(&dir), None);
    }

    #[test]
    fn detects_dead_pids() {
        let dir = std::env::temp_dir().join(format!("ccc-sessions-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        std::fs::write(dir.join(format!("{me}.json")), format!(r#"{{"pid":{me},"sessionId":"live","cwd":"/x"}}"#))
            .unwrap();
        std::fs::write(dir.join("2147483000.json"), r#"{"pid":2147483000,"sessionId":"dead"}"#).unwrap();
        std::fs::write(dir.join("garbage.json"), "not json").unwrap();
        std::fs::write(dir.join("1.key"), r#"{"pid":1,"sessionId":"key-file"}"#).unwrap();
        assert_eq!(dead_sessions(&dir), vec!["dead".to_string()]);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn resumed_session_with_live_pid_is_not_dead() {
        let dir = std::env::temp_dir().join(format!("ccc-resumed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        // `claude --resume`: old pid dead, new pid (us) alive, same id
        std::fs::write(dir.join("2147483001.json"), r#"{"pid":2147483001,"sessionId":"s"}"#).unwrap();
        std::fs::write(dir.join(format!("{me}.json")), format!(r#"{{"pid":{me},"sessionId":"s"}}"#)).unwrap();
        assert!(dead_sessions(&dir).is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }
}
