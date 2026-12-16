//! Claude Code hook payloads (as enriched by `cc-report`) and the mapping from
//! hook events to agent status.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct Multiplexer {
    #[serde(default)]
    pub herdr_pane: Option<String>,
    #[serde(default)]
    pub zellij_pane: Option<String>,
    #[serde(default)]
    pub zellij_session: Option<String>,
    #[serde(default)]
    pub tmux_pane: Option<String>,
    #[serde(default)]
    pub tmux_socket: Option<String>,
    #[serde(default)]
    pub wezterm_pane: Option<String>,
    #[serde(default)]
    pub kitty_window: Option<String>,
}

impl Multiplexer {
    /// Short label for the card title, e.g. `w1:p2`, `zj:4`, `%12`.
    pub fn label(&self) -> Option<String> {
        if let Some(p) = &self.herdr_pane {
            return Some(p.clone());
        }
        if let Some(p) = &self.zellij_pane {
            return Some(format!("zj:{p}"));
        }
        if let Some(p) = &self.tmux_pane {
            return Some(p.clone());
        }
        if let Some(p) = &self.wezterm_pane {
            return Some(format!("wez:{p}"));
        }
        self.kitty_window.as_ref().map(|p| format!("kitty:{p}"))
    }

    pub fn is_empty(&self) -> bool {
        self.label().is_none()
    }
}

/// A background job reported in the `background_tasks` array of `Stop` hooks.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct BgTask {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub status: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
}

impl BgTask {
    pub fn is_running(&self) -> bool {
        !matches!(self.status.as_str(), "completed" | "failed" | "killed" | "cancelled" | "stopped")
    }

    /// Short human label: description, falling back to the command.
    pub fn label(&self) -> String {
        let raw = self.description.as_deref().or(self.command.as_deref()).unwrap_or(&self.id);
        truncate(raw.lines().next().unwrap_or("").trim(), 40)
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct HookEvent {
    pub session_id: String,
    #[serde(default)]
    pub hook_event_name: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub transcript_path: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_input: Option<Value>,
    /// Set by `cc-report` when a string in `tool_input` was cut.
    #[serde(default)]
    pub tool_input_truncated: bool,
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub notification_type: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub reason: Option<String>,
    /// `StopFailure` error kind (`rate_limit`, `overloaded`, ...).
    #[serde(default)]
    pub error: Option<String>,
    /// Final assistant text of the turn (on `Stop`), truncated by `cc-report`.
    #[serde(default)]
    pub last_assistant_message: Option<String>,
    /// Background jobs still known to the session (on `Stop`).
    #[serde(default)]
    pub background_tasks: Vec<BgTask>,
    /// Set when the hook fired inside a subagent (or the session itself runs
    /// as `--agent`).
    #[serde(default)]
    pub agent_id: Option<String>,
    /// The `agent_id` of the session's `SessionStart`, kept by `cc-report` in
    /// the spool so a replay can tell the session's own events from a subagent's.
    #[serde(default)]
    pub session_agent_id: Option<String>,
    #[serde(default)]
    pub agent_type: Option<String>,
    /// `SessionStart` carries the model; `PostModelSwitch` carries `to_model`.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub to_model: Option<String>,
    /// `PostCompact`: `manual` or `auto`.
    #[serde(default)]
    pub trigger: Option<String>,
    /// `Elicitation`: which MCP server is asking.
    #[serde(default)]
    pub mcp_server_name: Option<String>,
    /// `{"level": "xhigh"}` today; kept loose so a shape change can't drop the event.
    #[serde(default)]
    pub effort: Option<Value>,
    #[serde(default)]
    pub multiplexer: Multiplexer,
    /// Unix seconds, added by `cc-report`.
    #[serde(default)]
    pub timestamp: Option<f64>,
}

impl HookEvent {
    pub fn effort_level(&self) -> Option<String> {
        let e = self.effort.as_ref()?;
        e.get("level").and_then(Value::as_str).or_else(|| e.as_str()).map(str::to_string)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Status {
    /// Session started/resumed, nothing asked yet.
    Idle,
    /// Prompt submitted, model is generating.
    Thinking,
    /// Running a tool: (tool name, short detail).
    Tool(String, Option<String>),
    /// Waiting on the human (permission prompt, elicitation, ...).
    Blocked(String),
    /// Turn finished, waiting for the next instruction.
    Done,
    /// Turn finished but N background shells are still running; the model
    /// wakes again when one completes.
    Waiting(usize),
    /// Turn ended with an API error (`StopFailure`).
    Error(String),
    /// Context compaction in progress.
    Compacting,
    /// SessionEnd received.
    Offline,
    /// Seen only in transcripts, no hook state.
    Unknown,
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Status::Idle => "IDLE (ready)".into(),
            Status::Thinking => "Thinking…".into(),
            Status::Tool(name, Some(d)) => format!("Running `{name}` ({d})"),
            Status::Tool(name, None) => format!("Running `{name}`"),
            Status::Blocked(why) => format!("BLOCKED ({why})"),
            Status::Done => "DONE (turn complete)".into(),
            Status::Waiting(1) => "WAITING (1 bg shell)".into(),
            Status::Waiting(n) => format!("WAITING ({n} bg shells)"),
            Status::Error(why) => format!("ERROR ({why})"),
            Status::Compacting => "Compacting context…".into(),
            Status::Offline => "OFFLINE".into(),
            Status::Unknown => "unknown (no hook events yet)".into(),
        }
    }

    /// Turn over; any model output now means it was woken without a hook.
    pub fn is_resting(&self) -> bool {
        matches!(self, Status::Idle | Status::Done | Status::Waiting(_) | Status::Error(_))
    }

    /// Sort priority for the grid: things needing attention first.
    pub fn rank(&self) -> u8 {
        match self {
            Status::Blocked(_) => 0,
            Status::Done | Status::Error(_) => 1,
            Status::Tool(..) | Status::Thinking | Status::Compacting | Status::Waiting(_) => 2,
            Status::Idle => 3,
            Status::Unknown => 4,
            Status::Offline => 5,
        }
    }
}

/// One-line summary of what a tool call is doing.
pub fn tool_detail(tool: &str, input: Option<&Value>) -> Option<String> {
    let input = input?;
    let s = |k: &str| input.get(k).and_then(Value::as_str);
    let raw = match tool {
        "Bash" => s("description").or(s("command"))?.to_string(),
        "Read" | "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let p = s("file_path").or(s("notebook_path"))?;
            p.rsplit('/').next().unwrap_or(p).to_string()
        }
        "Grep" | "Glob" => s("pattern")?.to_string(),
        "Task" | "Agent" => s("description").or(s("subagent_type"))?.to_string(),
        "WebFetch" => s("url")?.to_string(),
        "WebSearch" => s("query")?.to_string(),
        _ => return None,
    };
    let one_line = raw.lines().next().unwrap_or("").trim().to_string();
    Some(truncate(&one_line, 40))
}

pub fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// New status for an event, or `None` if the event doesn't change status.
pub fn next_status(ev: &HookEvent) -> Option<Status> {
    let tool = || ev.tool_name.clone().unwrap_or_else(|| "tool".into());
    Some(match ev.hook_event_name.as_str() {
        "SessionStart" => match ev.source.as_deref() {
            // after /compact the conversation simply continues
            Some("compact") => Status::Done,
            _ => Status::Idle,
        },
        "UserPromptSubmit" => Status::Thinking,
        "PreToolUse" => Status::Tool(tool(), tool_detail(&tool(), ev.tool_input.as_ref())),
        "PostToolUse" | "PostToolUseFailure" | "PostToolBatch" | "PermissionDenied" | "ElicitationResult" => {
            Status::Thinking
        }
        // SubagentStart/Stop only move the counter; they also fire for internal
        // agents (prompt suggestions, /btw) while the main turn is over.
        "SubagentStart" | "SubagentStop" | "PostModelSwitch" | "CwdChanged" => return None,
        "PermissionRequest" => {
            let input = ev.tool_input.as_ref();
            Status::Blocked(match (crate::prompt::summary(&tool(), input), tool_detail(&tool(), input)) {
                (Some(s), _) => s,
                (None, Some(d)) => format!("{}: {d}", tool()),
                (None, None) => format!("{} permission", tool()),
            })
        }
        "Elicitation" => Status::Blocked(format!("{} asks", ev.mcp_server_name.as_deref().unwrap_or("MCP server"))),
        "Notification" => {
            let msg = ev.message.clone().unwrap_or_default();
            match ev.notification_type.as_deref() {
                Some("permission_prompt") => Status::Blocked(permission_reason(&msg)),
                Some("elicitation_dialog") => Status::Blocked("question".into()),
                Some("idle_prompt") => Status::Done,
                Some(_) => return None,
                None => {
                    let lower = msg.to_lowercase();
                    if lower.contains("permission") {
                        Status::Blocked(permission_reason(&msg))
                    } else if lower.contains("waiting for your input") {
                        Status::Done
                    } else if lower.contains("needs your") || lower.contains("approval") {
                        Status::Blocked("input needed".into())
                    } else {
                        return None;
                    }
                }
            }
        }
        "Stop" => match ev.background_tasks.iter().filter(|t| t.is_running()).count() {
            0 => Status::Done,
            n => Status::Waiting(n),
        },
        "StopFailure" => Status::Error(ev.error.clone().unwrap_or_else(|| "unknown".into())),
        "PreCompact" => Status::Compacting,
        // auto-compaction happens mid-turn and the model carries on
        "PostCompact" => match ev.trigger.as_deref() {
            Some("manual") => Status::Done,
            _ => Status::Thinking,
        },
        "SessionEnd" => Status::Offline,
        _ => return None,
    })
}

/// "Claude needs your permission to use Bash" → "Bash permission"; any other
/// wording is shown as is rather than collapsed to a bare "permission".
fn permission_reason(msg: &str) -> String {
    if let Some((_, tool)) = msg.rsplit_once(" to use ") {
        return format!("{} permission", tool.trim_end_matches('.'));
    }
    let msg = msg.trim();
    if msg.is_empty() { "permission".into() } else { truncate(msg, 40) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(v: Value) -> HookEvent {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn maps_lifecycle() {
        let e = ev(json!({"session_id":"a","hook_event_name":"UserPromptSubmit"}));
        assert_eq!(next_status(&e), Some(Status::Thinking));
        let e = ev(json!({"session_id":"a","hook_event_name":"PreToolUse","tool_name":"Bash",
            "tool_input":{"command":"pytest -x tests/\nsecond line"}}));
        assert_eq!(next_status(&e), Some(Status::Tool("Bash".into(), Some("pytest -x tests/".into()))));
        let e = ev(json!({"session_id":"a","hook_event_name":"Notification",
            "message":"Claude needs your permission to use Bash"}));
        assert_eq!(next_status(&e), Some(Status::Blocked("Bash permission".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"Notification",
            "notification_type":"permission_prompt","message":"Auto mode needs a decision"}));
        assert_eq!(next_status(&e), Some(Status::Blocked("Auto mode needs a decision".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"PermissionRequest","tool_name":"Bash",
            "tool_input":{"command":"pytest -q"}}));
        assert_eq!(next_status(&e), Some(Status::Blocked("Bash: pytest -q".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"PermissionRequest","tool_name":"mcp__x__y"}));
        assert_eq!(next_status(&e), Some(Status::Blocked("mcp__x__y permission".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"Notification",
            "notification_type":"idle_prompt","message":"Claude is waiting for your input"}));
        assert_eq!(next_status(&e), Some(Status::Done));
        let e = ev(json!({"session_id":"a","hook_event_name":"Stop"}));
        assert_eq!(next_status(&e), Some(Status::Done));
        let e = ev(json!({"session_id":"a","hook_event_name":"Stop","background_tasks":[
            {"id":"b1","type":"shell","status":"running","description":"dev server"},
            {"id":"b2","type":"shell","status":"completed"}]}));
        assert_eq!(next_status(&e), Some(Status::Waiting(1)));
        let e = ev(json!({"session_id":"a","hook_event_name":"StopFailure","error":"rate_limit"}));
        assert_eq!(next_status(&e), Some(Status::Error("rate_limit".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"SessionEnd"}));
        assert_eq!(next_status(&e), Some(Status::Offline));
        let e = ev(json!({"session_id":"a","hook_event_name":"SomethingNew"}));
        assert_eq!(next_status(&e), None);
    }

    #[test]
    fn maps_newer_events() {
        for name in ["SubagentStart", "SubagentStop", "PostModelSwitch", "CwdChanged"] {
            let e = ev(json!({"session_id":"a","hook_event_name":name,"agent_id":"x"}));
            assert_eq!(next_status(&e), None, "{name} must not touch status");
        }
        for name in ["PermissionDenied", "PostToolBatch", "ElicitationResult"] {
            let e = ev(json!({"session_id":"a","hook_event_name":name}));
            assert_eq!(next_status(&e), Some(Status::Thinking), "{name}");
        }
        let e = ev(json!({"session_id":"a","hook_event_name":"Elicitation","mcp_server_name":"linear"}));
        assert_eq!(next_status(&e), Some(Status::Blocked("linear asks".into())));
        let e = ev(json!({"session_id":"a","hook_event_name":"PostCompact","trigger":"auto"}));
        assert_eq!(next_status(&e), Some(Status::Thinking));
        let e = ev(json!({"session_id":"a","hook_event_name":"PostCompact","trigger":"manual"}));
        assert_eq!(next_status(&e), Some(Status::Done));
        let e = ev(json!({"session_id":"a","effort":{"level":"xhigh"}}));
        assert_eq!(e.effort_level().as_deref(), Some("xhigh"));
        let e = ev(json!({"session_id":"a","effort":"low"}));
        assert_eq!(e.effort_level().as_deref(), Some("low"));
    }

    #[test]
    fn parses_multiplexer() {
        let e = ev(json!({"session_id":"a","multiplexer":{"herdr_pane":"w1:p2","zellij_pane":null}}));
        assert_eq!(e.multiplexer.label().as_deref(), Some("w1:p2"));
        let e = ev(json!({"session_id":"a"}));
        assert!(e.multiplexer.is_empty());
    }

    #[test]
    fn edit_detail_is_basename() {
        let d = tool_detail("Edit", Some(&json!({"file_path":"/a/b/main.rs"})));
        assert_eq!(d.as_deref(), Some("main.rs"));
    }
}
