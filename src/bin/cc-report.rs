//! `cc-report` — the Claude Code hook command.
//!
//! Claude Code pipes a JSON payload to stdin for every lifecycle hook. We
//! enrich it with the multiplexer pane identifiers inherited from the shell
//! that runs Claude Code, then:
//!
//! 1. send it as one JSON line to the Command Central socket (if it's running),
//! 2. persist it as the session's latest event in the spool directory, so a
//!    TUI started later still sees the agent (a subagent's event never
//!    replaces the session's own).
//!
//! `cc-report limits` is a separate mode for the status line command: it saves
//! the plan limits from stdin (see `limits.rs`) and does nothing else.
//!
//! It always exits 0 so it can never break an agent. The one thing it prints
//! is a permission decision: on `PermissionRequest` it keeps the socket open
//! for up to [`APPROVE_WAIT`] and, if you allow or deny in the dashboard,
//! prints Claude Code's decision JSON. Claude Code shows its own dialog
//! meanwhile, so answering in the terminal still works (whichever is first).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use claude_central::prompt::{PLAN, QUESTION};
use claude_central::{limits, paths};
use serde_json::{Map, Value, json};

const MAX_INPUT: u64 = 4 * 1024 * 1024;

/// Longest plan sent to the dashboard; a plan is read in full before approval,
/// and real ones exceed the 8 KB other fields get.
const MAX_PLAN: usize = 256 * 1024;

/// Stays below the 600 s hook timeout `install-hooks` sets for `PermissionRequest`.
const APPROVE_WAIT: Duration = Duration::from_secs(590);

fn main() {
    let _ = run();
    std::process::exit(0);
}

fn env(name: &str) -> Value {
    match std::env::var(name) {
        Ok(v) if !v.is_empty() => Value::String(v),
        _ => Value::Null,
    }
}

fn cut(s: &mut String, max: usize) {
    if s.len() > max {
        let mut at = max;
        while !s.is_char_boundary(at) {
            at -= 1;
        }
        s.truncate(at);
    }
}

fn run() -> Option<()> {
    if std::env::args_os().nth(1).is_some_and(|a| a == "limits") {
        return limits::report(std::io::stdin());
    }
    // set by claude-central for its own helper `claude -p` runs
    if std::env::var_os("CLAUDE_CENTRAL_IGNORE").is_some() {
        return None;
    }
    let mut raw = String::new();
    std::io::stdin().take(MAX_INPUT).read_to_string(&mut raw).ok()?;
    let mut event: Map<String, Value> = match serde_json::from_str(&raw).ok()? {
        Value::Object(m) => m,
        _ => return None,
    };

    let ask = event.get("hook_event_name").and_then(Value::as_str) == Some("PermissionRequest");
    // Large tool payloads (file contents for Write, etc.) are useless for the
    // dashboard; keep the socket messages small. A permission request keeps
    // more so it can be judged; a cut one is flagged and can't be approved.
    let max = if ask { 8192 } else { 512 };
    // questions and plans are answered by returning their whole input
    let tool = event.get("tool_name").and_then(Value::as_str).unwrap_or_default().to_string();
    let original = match tool.as_str() {
        QUESTION | PLAN if ask => event.get("tool_input").cloned(),
        _ => None,
    };
    let mut truncated = false;
    if let Some(Value::Object(input)) = event.get_mut("tool_input") {
        for (k, v) in input.iter_mut() {
            if let Value::String(s) = v {
                let max = if ask && tool == PLAN && k == "plan" { MAX_PLAN } else { max };
                truncated |= s.len() > max;
                cut(s, max);
            }
        }
    }
    if truncated {
        event.insert("tool_input_truncated".into(), json!(true));
    }
    event.remove("tool_response");
    if let Some(Value::String(s)) = event.get_mut("last_assistant_message") {
        cut(s, 2048);
    }

    event.insert(
        "multiplexer".into(),
        json!({
            // herdr TUI pane (`w1:p2`), else Herdr app / herdr-core terminal (`t7`)
            "herdr_pane": match env("HERDR_PANE_ID") { Value::Null => env("HC_TERMINAL_ID"), v => v },
            "zellij_pane": env("ZELLIJ_PANE_ID"),
            "zellij_session": env("ZELLIJ_SESSION_NAME"),
            "tmux_pane": env("TMUX_PANE"),
            "tmux_socket": env("TMUX"),
            "wezterm_pane": env("WEZTERM_PANE"),
            "kitty_window": env("KITTY_WINDOW_ID"),
        }),
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?.as_secs_f64();
    event.insert("timestamp".into(), json!(now));

    let mut line = serde_json::to_string(&Value::Object(event.clone())).ok()?;
    line.push('\n');

    spool(&paths::spool_dir(), &event, &line);

    // `cc-central watch` only listens: send and hang up, never wait for it
    if let Ok(mut s) = UnixStream::connect(paths::watch_socket_path()) {
        let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
        let _ = s.write_all(line.as_bytes());
    }

    let mut stream = UnixStream::connect(paths::socket_path()).ok()?;
    let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
    stream.write_all(line.as_bytes()).ok()?;
    if ask {
        let _ = stream.shutdown(Shutdown::Write);
        let _ = stream.set_read_timeout(Some(APPROVE_WAIT));
        let mut reply = String::new();
        BufReader::new(stream).read_line(&mut reply).ok()?;
        let decision: Value = serde_json::from_str(reply.trim()).ok()?;
        if let Some(decision) = complete(decision, &tool, original) {
            let out = json!({"hookSpecificOutput": {"hookEventName": "PermissionRequest", "decision": decision}});
            println!("{out}");
        }
    }
    Some(())
}

/// The dashboard's decision as Claude Code wants it. It ignores a bare "allow"
/// for questions and plans: those need `updatedInput`, built from the uncut
/// input, with the `answers` the dashboard collected. `None`: print nothing,
/// the dialog in the terminal stays.
fn complete(mut decision: Value, tool: &str, original: Option<Value>) -> Option<Value> {
    match decision.get("behavior")?.as_str()? {
        "deny" => return Some(decision),
        "allow" => {}
        _ => return None,
    }
    let answers = decision.as_object_mut()?.remove("answers");
    if matches!(tool, QUESTION | PLAN) {
        let mut input = original?;
        if tool == QUESTION {
            let answers = answers.filter(|a| a.as_object().is_some_and(|a| !a.is_empty()))?;
            input.as_object_mut()?.insert("answers".into(), answers);
        }
        decision["updatedInput"] = input;
    }
    Some(decision)
}

fn spool(dir: &Path, event: &Map<String, Value>, line: &str) -> Option<()> {
    let sid = event.get("session_id")?.as_str()?;
    // session ids are UUIDs; refuse anything that could escape the directory
    if sid.is_empty() || !sid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return None;
    }
    std::fs::create_dir_all(dir).ok()?;
    let path = dir.join(format!("{sid}.json"));

    // The spool keeps only the latest event; carry over context fields that
    // some events don't repeat so a restarted TUI still knows where the agent lives.
    let prev = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok());
    let foreign = is_foreign(prev.as_ref(), event);
    let line =
        serde_json::to_string(&Value::Object(merge(prev, event))).map_or_else(|_| line.to_string(), |s| s + "\n");
    let tmp = dir.join(format!(".{sid}.{}.tmp", std::process::id()));
    std::fs::write(&tmp, line).ok()?;
    if foreign {
        // Only a placeholder until the session's own first event: unlike a
        // rename, a link can't replace a file another cc-report just wrote.
        let _ = std::fs::hard_link(&tmp, path);
        return std::fs::remove_file(&tmp).ok();
    }
    std::fs::rename(&tmp, path).ok()
}

/// Fired inside a subagent? Mirrors `State::apply_hook`: the session's own
/// `agent_id` is the one its `SessionStart` carried (normally none).
fn is_foreign(prev: Option<&Value>, event: &Map<String, Value>) -> bool {
    let id = event.get("agent_id").filter(|v| !v.is_null());
    id.is_some()
        && event.get("hook_event_name").and_then(Value::as_str) != Some("SessionStart")
        && id != prev.and_then(|p| p.get("session_agent_id"))
}

fn merge(prev: Option<Value>, event: &Map<String, Value>) -> Map<String, Value> {
    let mut merged = event.clone();
    // a subagent's final reply is not the session's (apply_hook drops it by
    // agent_id); keep the session's own reply instead
    if event.get("hook_event_name").and_then(Value::as_str) == Some("SubagentStop") {
        merged.remove("last_assistant_message");
    }
    let start = event.get("hook_event_name").and_then(Value::as_str) == Some("SessionStart");
    if start && let Some(id) = event.get("agent_id") {
        merged.insert("session_agent_id".into(), id.clone());
    }
    if let Some(Value::Object(prev)) = prev {
        if !start && let Some(id) = prev.get("session_agent_id") {
            merged.insert("session_agent_id".into(), id.clone());
        }
        for key in ["cwd", "transcript_path", "last_assistant_message"] {
            if merged.get(key).is_none_or(Value::is_null)
                && let Some(v) = prev.get(key)
            {
                merged.insert(key.into(), v.clone());
            }
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn questions_and_plans_get_their_input_back() {
        let allow = json!({"behavior": "allow"});
        let input = json!({"questions": [{"question": "Which?"}]});
        let answered = json!({"behavior": "allow", "answers": {"Which?": "A"}});
        assert_eq!(
            complete(answered, QUESTION, Some(input.clone())).unwrap(),
            json!({"behavior": "allow", "updatedInput": {"questions": [{"question": "Which?"}], "answers": {"Which?": "A"}}})
        );
        // never an empty answer
        assert_eq!(complete(allow.clone(), QUESTION, Some(input.clone())), None);
        assert_eq!(complete(json!({"behavior": "allow", "answers": {}}), QUESTION, Some(input)), None);
        let plan = json!({"plan": "x"});
        assert_eq!(
            complete(allow.clone(), PLAN, Some(plan.clone())).unwrap(),
            json!({"behavior": "allow", "updatedInput": plan})
        );
        assert_eq!(complete(allow.clone(), "Bash", None).unwrap(), allow);
        let deny = json!({"behavior": "deny", "message": "no"});
        assert_eq!(complete(deny.clone(), PLAN, None).unwrap(), deny);
        assert_eq!(complete(json!({"behavior": "x"}), "Bash", None), None);
    }

    /// Spool the events in order, return what a restarted TUI would read.
    fn spooled(name: &str, events: &[Value]) -> Value {
        let dir = std::env::temp_dir().join(format!("cc-report-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for e in events {
            let mut e = e.as_object().unwrap().clone();
            e.insert("session_id".into(), json!("a"));
            spool(&dir, &e, "").unwrap();
        }
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|f| f.file_name()).collect();
        assert_eq!(files, ["a.json"], "no temp files left behind");
        let out = serde_json::from_str(&std::fs::read_to_string(dir.join("a.json")).unwrap()).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        out
    }

    #[test]
    fn subagent_events_never_replace_the_sessions_own() {
        let stop = json!({"hook_event_name":"Stop","last_assistant_message":"parent"});
        for name in ["SubagentStart", "PreToolUse", "PostToolUse", "PermissionRequest", "SubagentStop"] {
            let sub = json!({"hook_event_name":name,"agent_id":"s1","last_assistant_message":"child"});
            let out = spooled("own", &[stop.clone(), sub]);
            assert_eq!(out["hook_event_name"], "Stop", "{name}");
            assert_eq!(out["last_assistant_message"], "parent");
        }
    }

    #[test]
    fn subagent_event_is_a_placeholder_until_the_first_own_one() {
        let sub = json!({"hook_event_name":"SubagentStop","agent_id":"s1","cwd":"/x","last_assistant_message":"child"});
        let out = spooled("first", std::slice::from_ref(&sub));
        assert_eq!(out["cwd"], "/x");
        assert!(out.get("last_assistant_message").is_none(), "a subagent's reply is not the session's");
        let out = spooled("first", &[sub, json!({"hook_event_name":"Notification"})]);
        assert_eq!(out["hook_event_name"], "Notification");
        assert_eq!(out["cwd"], "/x");
        assert!(out.get("last_assistant_message").is_none());
    }

    #[test]
    fn agent_session_keeps_its_own_id() {
        let start = json!({"hook_event_name":"SessionStart","agent_id":"me"});
        let prompt = json!({"hook_event_name":"UserPromptSubmit","agent_id":"me"});
        let stop = json!({"hook_event_name":"Stop","agent_id":"me"});
        let sub = json!({"hook_event_name":"PreToolUse","agent_id":"s1"});
        let out = spooled("agent", &[start.clone(), prompt, sub.clone(), stop, sub]);
        assert_eq!(out["hook_event_name"], "Stop");
        assert_eq!(out["session_agent_id"], "me");
        // resumed without --agent
        let out = spooled("agent", &[start, json!({"hook_event_name":"SessionStart"})]);
        assert!(out.get("session_agent_id").is_none());
    }
}
