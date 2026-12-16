//! Aggregated dashboard state: agents (from hooks) and token/cost telemetry
//! (from transcripts).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::Sender;

use chrono::{DateTime, Duration, Local, TimeZone, Utc};

use crate::hooks::{self, BgTask, HookEvent, Multiplexer, Status};
use crate::pricing::{self, PriceTable, Usage};
use crate::transcripts::{Kind, Line};

/// Length of a Pro/Max usage window.
pub const BLOCK_HOURS: i64 = 5;

#[derive(Debug, Clone)]
pub struct Agent {
    pub session_id: String,
    pub status: Status,
    pub status_since: DateTime<Utc>,
    pub last_event: DateTime<Utc>,
    pub first_seen: DateTime<Utc>,
    pub cwd: Option<String>,
    pub transcript_path: Option<PathBuf>,
    pub mux: Multiplexer,
    pub permission_mode: Option<String>,
    pub last_message: Option<String>,
    /// Background shells still running as of the last `Stop` hook.
    pub bg_tasks: Vec<BgTask>,
    /// Subagents currently running (SubagentStart − SubagentStop).
    pub subagents: usize,
    /// The session's own agent id when it runs as `--agent`; hooks from other
    /// agent ids are subagents.
    pub agent_id: Option<String>,
    /// Model as reported by hooks (SessionStart / PostModelSwitch); the
    /// transcript's model wins once a response exists.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// When the current turn began (UserPromptSubmit); cleared when it ends.
    pub turn_started: Option<DateTime<Utc>>,
    /// Final assistant text of the latest turn (`Stop` hook).
    pub last_assistant: Option<String>,
    /// Hidden from the cards view by the `c` key (offline only; the inbox keeps it).
    pub dismissed: bool,
    /// Latest tool call (name, detail) and how often it ran back to back.
    pub last_tool: Option<(String, Option<String>)>,
    pub repeats: u32,
    /// Length of the latest finished turn, in seconds.
    pub last_turn_secs: i64,
    /// Open permission request of the session itself (not a subagent's).
    pub ask: Option<Ask>,
    /// Files this session wrote recently (Edit/Write/...), absolute path → last write.
    pub touched: HashMap<String, DateTime<Utc>>,
}

/// A `PermissionRequest` waiting for an answer.
#[derive(Debug, Clone)]
pub struct Ask {
    pub tool: String,
    pub input: Option<serde_json::Value>,
    /// Some string in `input` was cut by `cc-report`: never approve blind.
    pub truncated: bool,
}

/// Why an agent wants attention; see [`State::alerts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Alert {
    Blocked,
    /// Finished a turn of at least [`LONG_TURN_SECS`].
    Done,
    Error,
    /// In-flight status gone quiet (see [`State::stale_for`]).
    Stale,
    /// The same tool call [`LOOP_REPEATS`] times in a row.
    Loop,
    /// Context window at least [`CONTEXT_WARN`] full.
    Context,
    /// Shares a worktree or a written file with another live agent.
    Conflict,
}

/// What two live agents share; see [`State::conflicts`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Shared {
    Tree,
    File(String),
}

/// Writes older than this no longer count as a shared file.
const TOUCH_MINUTES: i64 = 30;

/// Nearest ancestor of `cwd` holding `.git` (a dir, or a file in a linked worktree).
fn worktree_root(cwd: &str) -> Option<&std::path::Path> {
    std::path::Path::new(cwd).ancestors().find(|p| p.join(".git").exists())
}

/// Shorter turns finish while you're still watching; no alert.
pub const LONG_TURN_SECS: i64 = 60;
pub const LOOP_REPEATS: u32 = 3;
pub const CONTEXT_WARN: f64 = 0.85;

/// Seconds of silence (no hook, no transcript line) after which an in-flight
/// status is flagged as possibly stale.
const STALE_THINKING_SECS: i64 = 120;
/// Tools can legitimately run long without emitting anything (builds, tests).
const STALE_TOOL_SECS: i64 = 600;

impl Agent {
    fn new(session_id: &str, now: DateTime<Utc>) -> Self {
        Self {
            session_id: session_id.to_string(),
            status: Status::Unknown,
            status_since: now,
            last_event: now,
            first_seen: now,
            cwd: None,
            transcript_path: None,
            mux: Multiplexer::default(),
            permission_mode: None,
            last_message: None,
            bg_tasks: Vec::new(),
            subagents: 0,
            agent_id: None,
            model: None,
            effort: None,
            turn_started: None,
            last_assistant: None,
            dismissed: false,
            last_tool: None,
            repeats: 0,
            last_turn_secs: 0,
            ask: None,
            touched: HashMap::new(),
        }
    }

    /// Back to work after a turn ended: the model was woken without a hook
    /// (background task notification, queued message).
    fn resume(&mut self, ts: DateTime<Utc>) {
        self.status = Status::Thinking;
        self.status_since = ts;
        self.last_event = ts;
    }

    /// Running the same tool call over and over within one turn.
    pub fn looping(&self) -> bool {
        self.repeats >= LOOP_REPEATS && !self.status.is_resting() && self.status != Status::Offline
    }

    /// Display name: last path component of the working directory.
    pub fn name(&self) -> String {
        self.cwd
            .as_deref()
            .and_then(|c| c.trim_end_matches('/').rsplit('/').next())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| self.session_id.chars().take(8).collect())
    }
}

#[derive(Debug, Clone, Default)]
pub struct SessionStats {
    pub cost: f64,
    pub usage: Usage,
    pub turns: u32,
    pub requests: u32,
    pub model: Option<String>,
    /// Prompt size of the latest main-thread request.
    pub context: u64,
    context_ts: Option<DateTime<Utc>>,
    pub last_activity: Option<DateTime<Utc>>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    pub transcript_path: Option<PathBuf>,
    /// Claude Code's generated session title.
    pub title: Option<String>,
    /// First line of the latest prompt typed by the human.
    pub last_prompt: Option<String>,
    /// Claude Code's latest "while you were away" recap.
    pub away_summary: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Record {
    ts: DateTime<Utc>,
    cost: f64,
    usage: Usage,
}

#[derive(Debug, Clone, Default)]
pub struct Block {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub cost: f64,
    pub tokens: u64,
    pub active: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub today_cost: f64,
    pub today_tokens: u64,
    pub cache_hit_rate: Option<f64>,
    pub block: Option<Block>,
    /// USD per hour within the current block.
    pub burn_rate: Option<f64>,
}

pub struct State {
    pub agents: HashMap<String, Agent>,
    pub stats: HashMap<String, SessionStats>,
    records: Vec<Record>,
    prices: PriceTable,
    /// Show sessions that only appear in transcripts (no hooks configured).
    pub discover: bool,
    pub context_limit: Option<u64>,
    /// Bumped whenever something visible changed.
    pub generation: u64,
    /// `cc-report` processes holding a `PermissionRequest` open, by session:
    /// send one decision line (`{"behavior":"allow"}`), or drop to let the
    /// terminal decide.
    pub pending: HashMap<String, Sender<String>>,
}

impl State {
    pub fn new(prices: PriceTable, discover: bool, context_limit: Option<u64>) -> Self {
        Self {
            agents: HashMap::new(),
            stats: HashMap::new(),
            records: Vec::new(),
            prices,
            discover,
            context_limit,
            generation: 0,
            pending: HashMap::new(),
        }
    }

    pub fn apply_hook(&mut self, ev: HookEvent) {
        if ev.session_id.is_empty() {
            return;
        }
        let ts =
            ev.timestamp.and_then(|t| Utc.timestamp_millis_opt((t * 1000.0) as i64).single()).unwrap_or_else(Utc::now);
        let agent = self.agents.entry(ev.session_id.clone()).or_insert_with(|| Agent::new(&ev.session_id, ts));
        // events can arrive out of order (spool replay vs. socket)
        if ts < agent.last_event && agent.status != Status::Unknown {
            return;
        }
        agent.last_event = ts;
        if ev.session_agent_id.is_some() {
            agent.agent_id = ev.session_agent_id.clone();
        }
        // ponytail: the counter drifts if a SubagentStop hook times out; it
        // resets on the next SessionStart.
        match ev.hook_event_name.as_str() {
            "SubagentStart" => agent.subagents += 1,
            "SubagentStop" => agent.subagents = agent.subagents.saturating_sub(1),
            "SessionStart" => {
                agent.subagents = 0;
                agent.dismissed = false;
                agent.agent_id = ev.agent_id.clone();
            }
            "SessionEnd" => {
                agent.subagents = 0;
                agent.turn_started = None;
            }
            "UserPromptSubmit" => {
                agent.turn_started = Some(ts);
                agent.last_tool = None;
                agent.repeats = 0;
            }
            "Stop" | "StopFailure" => {
                if let Some(t) = agent.turn_started.take() {
                    agent.last_turn_secs = (ts - t).num_seconds();
                }
            }
            _ => {}
        }
        // Hooks fired inside a subagent carry its agent_id: they prove the
        // session is alive but must not overwrite the parent's status or cwd.
        if ev.agent_id.is_some() && ev.agent_id != agent.agent_id {
            // ...unless nothing better is known yet: same process, same pane
            if agent.mux.is_empty() {
                agent.mux = ev.multiplexer.clone();
            }
            if agent.cwd.is_none() {
                agent.cwd = ev.cwd.clone();
            }
            self.generation += 1;
            return;
        }
        // anything but the follow-up notification means the request was
        // answered elsewhere (terminal, auto mode) or abandoned
        if ev.hook_event_name != "Notification" {
            agent.ask = None;
            self.pending.remove(&ev.session_id);
        }
        if ev.hook_event_name == "PermissionRequest" {
            agent.ask = Some(Ask {
                tool: ev.tool_name.clone().unwrap_or_default(),
                input: ev.tool_input.clone(),
                truncated: ev.tool_input_truncated,
            });
        }
        if ev.cwd.is_some() {
            agent.cwd = ev.cwd.clone();
        }
        if let Some(m) = ev.to_model.clone().or_else(|| ev.model.clone()) {
            agent.model = Some(m);
        }
        if let Some(l) = ev.effort_level() {
            agent.effort = Some(l);
        }
        if let Some(p) = &ev.transcript_path {
            agent.transcript_path = Some(PathBuf::from(p));
        }
        if !ev.multiplexer.is_empty() {
            agent.mux = ev.multiplexer.clone();
        }
        if ev.permission_mode.is_some() {
            agent.permission_mode = ev.permission_mode.clone();
        }
        if ev.message.is_some() {
            agent.last_message = ev.message.clone();
        }
        if ev.last_assistant_message.is_some() {
            agent.last_assistant = ev.last_assistant_message.clone();
        }
        match ev.hook_event_name.as_str() {
            "Stop" => agent.bg_tasks = ev.background_tasks.iter().filter(|t| t.is_running()).cloned().collect(),
            "SessionStart" | "SessionEnd" => agent.bg_tasks.clear(),
            "PreToolUse" => {
                let tool = ev.tool_name.clone().unwrap_or_default();
                let key = (tool.clone(), hooks::tool_detail(&tool, ev.tool_input.as_ref()));
                if agent.last_tool.as_ref() == Some(&key) {
                    agent.repeats += 1;
                } else {
                    agent.last_tool = Some(key);
                    agent.repeats = 1;
                }
                let input = ev.tool_input.as_ref();
                let path = input.and_then(|i| i.get("file_path").or_else(|| i.get("notebook_path")));
                if matches!(tool.as_str(), "Edit" | "Write" | "MultiEdit" | "NotebookEdit")
                    && let Some(p) = path.and_then(serde_json::Value::as_str)
                {
                    let abs = match &agent.cwd {
                        Some(cwd) => std::path::Path::new(cwd).join(p),
                        None => PathBuf::from(p),
                    };
                    agent.touched.retain(|_, t| *t > ts - Duration::minutes(TOUCH_MINUTES));
                    agent.touched.insert(abs.display().to_string(), ts);
                }
            }
            _ => {}
        }
        if let Some(mut st) = hooks::next_status(&ev) {
            // e.g. an idle_prompt notification while shells are still running
            if st == Status::Done && !agent.bg_tasks.is_empty() {
                st = Status::Waiting(agent.bg_tasks.len());
            }
            // the notification that follows a held request says less than the request
            let repeats_ask = ev.hook_event_name == "Notification"
                && agent.ask.is_some()
                && matches!((&st, &agent.status), (Status::Blocked(_), Status::Blocked(_)));
            if st != agent.status && !repeats_ask {
                agent.status = st;
                agent.status_since = ts;
            }
        }
        self.generation += 1;
    }

    pub fn apply_lines(&mut self, lines: Vec<Line>) {
        let now = Utc::now();
        for line in lines {
            let st = self.stats.entry(line.session_id.clone()).or_default();
            match &line.kind {
                Kind::Title(t) => {
                    st.title = Some(t.clone());
                    continue;
                }
                Kind::AwaySummary(t) => {
                    if !line.sidechain {
                        st.away_summary = Some(t.clone());
                    }
                    continue;
                }
                _ => {}
            }
            if line.cwd.is_some() {
                st.cwd = line.cwd.clone();
            }
            if line.git_branch.is_some() {
                st.git_branch = line.git_branch.clone();
            }
            if !line.sidechain {
                st.transcript_path = Some(line.transcript_path.clone());
            }
            st.last_activity = st.last_activity.max(Some(line.ts));
            if let Some(a) = self.agents.get_mut(&line.session_id)
                && a.cwd.is_none()
            {
                a.cwd = line.cwd.clone();
            }
            match &line.kind {
                Kind::UserPrompt(text) => {
                    if !line.sidechain {
                        st.turns += 1;
                        st.last_prompt = Some(text.clone());
                    }
                }
                Kind::Title(_) | Kind::AwaySummary(_) => unreachable!("handled above"),
                Kind::Wake => {
                    if let Some(a) = self.agents.get_mut(&line.session_id)
                        && !line.sidechain
                        && line.ts >= a.last_event
                        && a.status.is_resting()
                    {
                        a.resume(line.ts);
                    }
                }
                Kind::Interrupted => {
                    if let Some(a) = self.agents.get_mut(&line.session_id)
                        && !line.sidechain
                        && line.ts >= a.last_event
                        && matches!(a.status, Status::Thinking | Status::Tool(..) | Status::Blocked(_))
                    {
                        a.status = Status::Done;
                        a.status_since = line.ts;
                        a.last_event = line.ts;
                        // Esc in the dialog: nothing waits for an answer any more
                        a.ask = None;
                        self.pending.remove(&line.session_id);
                    }
                }
                Kind::Assistant { model, usage } => {
                    // model output after the turn ended means it was woken
                    // without a hook (a background shell finished), and output
                    // after a permission prompt means the human denied with a
                    // message and the model carried on
                    if let Some(a) = self.agents.get_mut(&line.session_id)
                        && !line.sidechain
                        && line.ts > a.last_event
                        && (a.status.is_resting() || matches!(a.status, Status::Blocked(_)))
                    {
                        a.resume(line.ts);
                    }
                    let cost = self.prices.cost(model, usage);
                    st.cost += cost;
                    st.requests += 1;
                    add(&mut st.usage, usage);
                    if !line.sidechain && st.context_ts.is_none_or(|t| line.ts >= t) {
                        st.context = usage.prompt_tokens();
                        st.context_ts = Some(line.ts);
                        st.model = Some(model.clone());
                    }
                    self.records.push(Record { ts: line.ts, cost, usage: *usage });
                }
            }

            if self.discover && !self.agents.contains_key(&line.session_id) && now - line.ts < Duration::minutes(30) {
                let mut a = Agent::new(&line.session_id, line.ts);
                a.cwd = line.cwd.clone();
                a.transcript_path = Some(line.transcript_path.clone());
                self.agents.insert(line.session_id.clone(), a);
            }
        }
        self.records.sort_by_key(|r| r.ts);
        // keep memory bounded: only the last 48h feed the header metrics
        let horizon = now - Duration::hours(48);
        let first = self.records.partition_point(|r| r.ts < horizon);
        self.records.drain(..first);
        self.generation += 1;
    }

    /// The agent's process is gone (no `SessionEnd` was ever delivered).
    /// `last_event` stays: it is the last real sign of life, which the inbox
    /// uses to age the session.
    /// A `PermissionRequest` whose `cc-report` waits on `reply` for a decision.
    pub fn hold(&mut self, ev: HookEvent, reply: Sender<String>) {
        let sid = ev.session_id.clone();
        // a subagent's request leaves the parent's card alone; let the terminal take it
        let own = self.agents.get(&sid).is_none_or(|a| ev.agent_id.is_none() || ev.agent_id == a.agent_id);
        self.apply_hook(ev);
        if own && self.agents.get(&sid).is_some_and(|a| a.ask.is_some()) {
            self.pending.insert(sid, reply);
        }
    }

    /// Answer a held permission request. `false` when nothing waits any more.
    pub fn decide(&mut self, session_id: &str, allow: bool) -> bool {
        let d = if allow {
            serde_json::json!({"behavior": "allow"})
        } else {
            serde_json::json!({"behavior": "deny", "message": "Denied from Claude Command Central."})
        };
        self.answer(session_id, &d)
    }

    /// Send a decision line to the waiting `cc-report`; see [`crate::prompt`].
    pub fn answer(&mut self, session_id: &str, d: &serde_json::Value) -> bool {
        let Some(tx) = self.pending.remove(session_id) else { return false };
        if let Some(a) = self.agents.get_mut(session_id) {
            a.ask = None;
        }
        self.generation += 1;
        tx.send(d.to_string()).is_ok()
    }

    pub fn mark_offline(&mut self, session_id: &str, ts: DateTime<Utc>) {
        self.pending.remove(session_id);
        if let Some(a) = self.agents.get_mut(session_id)
            && a.status != Status::Offline
        {
            a.status = Status::Offline;
            a.status_since = ts;
            self.generation += 1;
        }
    }

    /// Spooled agents whose process is not among `live` are gone (machine
    /// restarted, process killed before its pid file could be probed).
    pub fn retire_missing(&mut self, live: &std::collections::HashSet<String>, ts: DateTime<Utc>) {
        let gone: Vec<String> = self
            .agents
            .values()
            .filter(|a| a.status != Status::Offline && !live.contains(&a.session_id))
            .map(|a| a.session_id.clone())
            .collect();
        for id in gone {
            self.mark_offline(&id, ts);
        }
    }

    /// Hide offline agents from the cards view (they stay in the inbox).
    /// Returns their session ids.
    pub fn clear_offline(&mut self) -> Vec<String> {
        let mut gone = Vec::new();
        for a in self.agents.values_mut().filter(|a| a.status == Status::Offline && !a.dismissed) {
            a.dismissed = true;
            gone.push(a.session_id.clone());
        }
        self.generation += 1;
        gone
    }

    /// Drop a session entirely (the inbox `x` key).
    pub fn forget(&mut self, session_id: &str) {
        self.agents.remove(session_id);
        self.stats.remove(session_id);
        self.generation += 1;
    }

    /// Forget accumulated per-session statistics (the [r] key). Cost/context
    /// are rebuilt from new transcript lines only.
    pub fn reset_stats(&mut self) {
        self.stats.clear();
        self.records.clear();
        self.generation += 1;
    }

    /// Agents in stable display order (first seen), optionally attention-first.
    /// Sessions offline for more than a day live only in the inbox.
    pub fn ordered_agents(&self, attention_first: bool) -> Vec<&Agent> {
        let horizon = Utc::now() - Duration::hours(24);
        let mut v: Vec<&Agent> = self
            .agents
            .values()
            .filter(|a| a.status != Status::Offline || (!a.dismissed && a.last_event > horizon))
            .collect();
        v.sort_by(|a, b| {
            let k = |x: &Agent| (if attention_first { x.status.rank() } else { 0 }, x.first_seen, x.session_id.clone());
            k(a).cmp(&k(b))
        });
        v
    }

    /// Agent name, falling back to the transcript's cwd when hooks didn't carry one.
    pub fn display_name(&self, agent: &Agent) -> String {
        if agent.cwd.is_none()
            && let Some(cwd) = self.stats.get(&agent.session_id).and_then(|s| s.cwd.clone())
        {
            let mut a = agent.clone();
            a.cwd = Some(cwd);
            return a.name();
        }
        agent.name()
    }

    /// What the agent is working on: the generated session title, else the
    /// latest prompt.
    pub fn task_label(&self, agent: &Agent) -> Option<String> {
        let s = self.stats.get(&agent.session_id)?;
        s.title.clone().or_else(|| s.last_prompt.clone())
    }

    /// Seconds since the last sign of life if an in-flight status has gone
    /// quiet for suspiciously long (missed hook, crashed session).
    pub fn stale_for(&self, agent: &Agent, now: DateTime<Utc>) -> Option<i64> {
        let limit = match agent.status {
            Status::Thinking | Status::Compacting => STALE_THINKING_SECS,
            Status::Tool(..) => STALE_TOOL_SECS,
            _ => return None,
        };
        let last = self.stats.get(&agent.session_id).and_then(|s| s.last_activity).max(Some(agent.last_event))?;
        let quiet = (now - last).num_seconds();
        (quiet > limit).then_some(quiet)
    }

    /// Context fill (0.0–1.0) of a session, if its transcript was seen.
    /// Per conflicted session: `shares worktree with api` / `also edits auth.rs: api`.
    pub fn conflict_labels(&self, now: DateTime<Utc>) -> HashMap<String, String> {
        self.conflicts(now)
            .into_iter()
            .map(|(sid, (other, shared))| {
                let name = self.agents.get(&other).map(|a| self.display_name(a)).unwrap_or(other);
                let label = match shared {
                    Shared::Tree => format!("shares worktree with {name}"),
                    Shared::File(p) => format!("also edits {}: {name}", p.rsplit('/').next().unwrap_or(&p)),
                };
                (sid, label)
            })
            .collect()
    }

    pub fn context_frac(&self, session_id: &str) -> Option<f64> {
        let s = self.stats.get(session_id)?;
        Some(s.context as f64 / self.context_limit_for(s) as f64)
    }

    /// Everything that currently wants the human's attention, one entry per
    /// (session, kind). Level-triggered: an entry stays while its condition holds.
    pub fn alerts(&self, now: DateTime<Utc>) -> Vec<(String, Alert)> {
        let mut out = Vec::new();
        for a in self.agents.values().filter(|a| a.status != Status::Offline) {
            let mut push = |k| out.push((a.session_id.clone(), k));
            match a.status {
                Status::Blocked(_) => push(Alert::Blocked),
                Status::Error(_) => push(Alert::Error),
                Status::Done if a.last_turn_secs >= LONG_TURN_SECS => push(Alert::Done),
                _ => {}
            }
            if self.stale_for(a, now).is_some() {
                push(Alert::Stale);
            }
            if a.looping() {
                push(Alert::Loop);
            }
            if self.context_frac(&a.session_id).is_some_and(|f| f >= CONTEXT_WARN) {
                push(Alert::Context);
            }
        }
        out.extend(self.conflicts(now).into_keys().map(|sid| (sid, Alert::Conflict)));
        out
    }

    /// Live agents that can overwrite each other's work: session → (another
    /// session, what they share). A shared file wins over a shared tree.
    // ponytail: O(agents² × files) per call, fine for the dozen agents a person runs
    pub fn conflicts(&self, now: DateTime<Utc>) -> HashMap<String, (String, Shared)> {
        let cutoff = now - Duration::minutes(TOUCH_MINUTES);
        let mut live: Vec<&Agent> = self.agents.values().filter(|a| a.status != Status::Offline).collect();
        live.sort_by_key(|a| a.first_seen);
        let mut out = HashMap::new();
        for (i, a) in live.iter().enumerate() {
            for b in &live[i + 1..] {
                let file = a
                    .touched
                    .iter()
                    .find(|(p, t)| **t >= cutoff && b.touched.get(*p).is_some_and(|u| *u >= cutoff))
                    .map(|(p, _)| Shared::File(p.clone()));
                let tree = || {
                    let root = |x: &Agent| x.cwd.as_deref().and_then(worktree_root).map(|p| p.to_path_buf());
                    root(a).is_some_and(|r| Some(r) == root(b)).then_some(Shared::Tree)
                };
                if let Some(s) = file.or_else(tree) {
                    out.entry(a.session_id.clone()).or_insert((b.session_id.clone(), s.clone()));
                    out.entry(b.session_id.clone()).or_insert((a.session_id.clone(), s));
                }
            }
        }
        out
    }

    pub fn context_limit_for(&self, stats: &SessionStats) -> u64 {
        if let Some(l) = self.context_limit {
            return l;
        }
        let base = stats.model.as_deref().map(pricing::default_context_limit).unwrap_or(200_000);
        if stats.context > base { 1_000_000 } else { base }
    }

    pub fn summary(&self, now: DateTime<Utc>) -> Summary {
        let today = Local::now().date_naive();
        let mut sum = Summary::default();
        let (mut read, mut prompt) = (0u64, 0u64);
        for r in &self.records {
            if r.ts.with_timezone(&Local).date_naive() == today {
                sum.today_cost += r.cost;
                sum.today_tokens += r.usage.total();
                read += r.usage.cache_read;
                prompt += r.usage.prompt_tokens();
            }
        }
        if prompt > 0 {
            sum.cache_hit_rate = Some(read as f64 / prompt as f64);
        }
        sum.block = current_block(&self.records, now);
        if let Some(b) = &sum.block
            && b.active
        {
            let hours = (now - b.start).num_seconds() as f64 / 3600.0;
            if hours > 0.05 {
                sum.burn_rate = Some(b.cost / hours);
            }
        }
        sum
    }
}

fn add(acc: &mut Usage, u: &Usage) {
    acc.input += u.input;
    acc.output += u.output;
    acc.cache_write_5m += u.cache_write_5m;
    acc.cache_write_1h += u.cache_write_1h;
    acc.cache_read += u.cache_read;
}

/// 5-hour billing blocks, ccusage-style: a block starts at the full hour of
/// its first message and lasts 5h; a message after the block end (or after a
/// 5h gap) opens a new block. Returns the latest block.
fn current_block(records: &[Record], now: DateTime<Utc>) -> Option<Block> {
    let len = Duration::hours(BLOCK_HOURS);
    let mut cur: Option<Block> = None;
    let mut last_ts: Option<DateTime<Utc>> = None;
    for r in records {
        let new_block = match (&cur, last_ts) {
            (Some(b), Some(l)) => r.ts >= b.end || r.ts - l >= len,
            _ => true,
        };
        if new_block {
            let start = floor_hour(r.ts);
            cur = Some(Block { start, end: start + len, ..Default::default() });
        }
        let b = cur.as_mut()?;
        b.cost += r.cost;
        b.tokens += r.usage.total();
        last_ts = Some(r.ts);
    }
    let mut b = cur?;
    b.active = now < b.end;
    Some(b)
}

fn floor_hour(ts: DateTime<Utc>) -> DateTime<Utc> {
    let secs = ts.timestamp();
    Utc.timestamp_opt(secs - secs.rem_euclid(3600), 0).single().unwrap_or(ts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn line(sid: &str, ts: DateTime<Utc>, kind: Kind, sidechain: bool) -> Line {
        Line {
            session_id: sid.into(),
            ts,
            cwd: Some("/src/audio-edge".into()),
            git_branch: Some("feat/fft".into()),
            sidechain,
            transcript_path: PathBuf::from("/t.jsonl"),
            kind,
        }
    }

    fn usage(prompt: u64) -> Usage {
        Usage { input: prompt / 10, cache_read: prompt - prompt / 10, output: 100, ..Default::default() }
    }

    #[test]
    fn aggregates_session_stats() {
        let mut st = State::new(PriceTable::default(), false, None);
        let t0 = Utc::now() - Duration::minutes(10);
        let m = || "claude-sonnet-4-6".to_string();
        st.apply_lines(vec![
            line("a", t0, Kind::UserPrompt("fix the tests".into()), false),
            line("a", t0 + Duration::seconds(1), Kind::Assistant { model: m(), usage: usage(50_000) }, false),
            line("a", t0 + Duration::seconds(2), Kind::Assistant { model: m(), usage: usage(9_000) }, true),
        ]);
        let s = &st.stats["a"];
        assert_eq!(s.turns, 1);
        assert_eq!(s.requests, 2);
        assert_eq!(s.context, 50_000, "subagent traffic must not change parent context");
        assert!(s.cost > 0.0);
        assert_eq!(st.context_limit_for(s), 200_000);
        assert!(st.agents.is_empty(), "no discovery without flag");
        assert_eq!(s.last_prompt.as_deref(), Some("fix the tests"));

        let agent = Agent::new("a", t0);
        assert_eq!(st.task_label(&agent).as_deref(), Some("fix the tests"));
        st.apply_lines(vec![line("a", DateTime::<Utc>::MIN_UTC, Kind::Title("FFT pipeline".into()), false)]);
        assert_eq!(st.task_label(&agent).as_deref(), Some("FFT pipeline"), "title beats the prompt");
        assert_eq!(st.stats["a"].last_activity, Some(t0 + Duration::seconds(2)), "title lines are not activity");
    }

    #[test]
    fn hooks_drive_status() {
        let mut st = State::new(PriceTable::default(), false, None);
        let ev = |name: &str, extra: serde_json::Value| {
            let mut v = json!({"session_id":"a","hook_event_name":name,"cwd":"/src/webapp-e2e",
                "multiplexer":{"herdr_pane":"w1:p5"}});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<HookEvent>(v).unwrap()
        };
        st.apply_hook(ev("SessionStart", json!({})));
        assert_eq!(st.agents["a"].status, Status::Idle);
        assert_eq!(st.agents["a"].name(), "webapp-e2e");
        st.apply_hook(ev("PreToolUse", json!({"tool_name":"Bash","tool_input":{"command":"pytest"}})));
        assert!(matches!(st.agents["a"].status, Status::Tool(..)));
        st.apply_hook(ev("SessionEnd", json!({})));
        assert_eq!(st.clear_offline(), vec!["a".to_string()]);
    }

    #[test]
    fn subagent_hooks_do_not_drive_parent_status() {
        let mut st = State::new(PriceTable::default(), false, None);
        let t0 = Utc::now() - Duration::minutes(5);
        let ts = |d: i64| (t0 + Duration::seconds(d)).timestamp_millis() as f64 / 1000.0;
        let ev = |name: &str, d: i64, extra: serde_json::Value| {
            let mut v = json!({"session_id":"a","hook_event_name":name,"timestamp":ts(d),"cwd":"/src/app"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<HookEvent>(v).unwrap()
        };
        st.apply_hook(ev("SessionStart", 0, json!({"model":"claude-opus-5-5"})));
        assert_eq!(st.agents["a"].model.as_deref(), Some("claude-opus-5-5"));
        st.apply_hook(ev("UserPromptSubmit", 1, json!({"effort":{"level":"high"}})));
        assert_eq!(st.agents["a"].turn_started.map(|t| t.timestamp()), Some((t0 + Duration::seconds(1)).timestamp()));
        st.apply_hook(ev("PreToolUse", 2, json!({"tool_name":"Agent","tool_input":{"description":"review"}})));
        st.apply_hook(ev("SubagentStart", 3, json!({"agent_id":"s1","agent_type":"Explore"})));
        st.apply_hook(ev("PreToolUse", 4, json!({"agent_id":"s1","tool_name":"Read","cwd":"/elsewhere"})));
        let a = &st.agents["a"];
        assert_eq!(a.status, Status::Tool("Agent".into(), Some("review".into())), "subagent tool must not leak");
        assert_eq!(a.cwd.as_deref(), Some("/src/app"));
        assert_eq!(a.subagents, 1);
        assert_eq!(a.effort.as_deref(), Some("high"));
        st.apply_hook(ev("SubagentStop", 5, json!({"agent_id":"s1"})));
        assert_eq!(st.agents["a"].subagents, 0);
        assert!(matches!(st.agents["a"].status, Status::Tool(..)), "SubagentStop no longer flips to Thinking");
        st.apply_hook(ev("PostModelSwitch", 6, json!({"from_model":"claude-opus-5-5","to_model":"claude-sonnet-5-5"})));
        assert_eq!(st.agents["a"].model.as_deref(), Some("claude-sonnet-5-5"));

        // a --agent session: its own agent_id drives status normally
        st.apply_hook(ev("SessionStart", 10, json!({"session_id":"b","agent_id":"me"})));
        st.apply_hook(ev("UserPromptSubmit", 11, json!({"session_id":"b","agent_id":"me"})));
        assert_eq!(st.agents["b"].status, Status::Thinking);
        // the same session replayed from the spool, without its SessionStart
        st.apply_hook(ev("Stop", 12, json!({"session_id":"c","agent_id":"me","session_agent_id":"me"})));
        assert_eq!(st.agents["c"].status, Status::Done);
        // only a subagent's event is known: pane and cwd, but no status
        let mux = json!({"herdr_pane":"w1:p2"});
        st.apply_hook(ev("SubagentStop", 13, json!({"session_id":"d","agent_id":"s1","multiplexer":mux})));
        let d = &st.agents["d"];
        assert_eq!((&d.status, d.mux.label().as_deref()), (&Status::Unknown, Some("w1:p2")));
        assert_eq!(d.cwd.as_deref(), Some("/src/app"));

        // denied permission: the model's next output means it carried on
        st.apply_hook(ev("PermissionRequest", 20, json!({"tool_name":"Bash"})));
        assert!(matches!(st.agents["a"].status, Status::Blocked(_)));
        let m = || "claude-sonnet-4-6".to_string();
        st.apply_lines(vec![line(
            "a",
            t0 + Duration::seconds(25),
            Kind::Assistant { model: m(), usage: usage(1_000) },
            false,
        )]);
        assert_eq!(st.agents["a"].status, Status::Thinking);
        st.apply_hook(ev("Stop", 30, json!({})));
        assert_eq!(st.agents["a"].turn_started, None);
    }

    #[test]
    fn background_shell_lifecycle() {
        let mut st = State::new(PriceTable::default(), false, None);
        let t0 = Utc::now() - Duration::minutes(5);
        let ts = |d: i64| (t0 + Duration::seconds(d)).timestamp_millis() as f64 / 1000.0;
        let ev = |name: &str, d: i64, extra: serde_json::Value| {
            let mut v = json!({"session_id":"a","hook_event_name":name,"timestamp":ts(d)});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<HookEvent>(v).unwrap()
        };
        st.apply_hook(ev("UserPromptSubmit", 0, json!({})));
        st.apply_hook(ev(
            "Stop",
            10,
            json!({"background_tasks":[{"id":"b1","status":"running","description":"serve"}]}),
        ));
        assert_eq!(st.agents["a"].status, Status::Waiting(1));
        // idle_prompt must not flatten WAITING into DONE
        st.apply_hook(ev("Notification", 20, json!({"notification_type":"idle_prompt"})));
        assert_eq!(st.agents["a"].status, Status::Waiting(1));
        // shell finished: model produces output with no hook in between
        let m = || "claude-sonnet-4-6".to_string();
        st.apply_lines(vec![line("a", t0 + Duration::seconds(30), Kind::Wake, false)]);
        assert_eq!(st.agents["a"].status, Status::Thinking);
        st.apply_hook(ev("Stop", 40, json!({"background_tasks":[]})));
        assert_eq!(st.agents["a"].status, Status::Done);
        st.apply_lines(vec![line(
            "a",
            t0 + Duration::seconds(50),
            Kind::Assistant { model: m(), usage: usage(1_000) },
            false,
        )]);
        assert_eq!(st.agents["a"].status, Status::Thinking);
        // sidechain output never wakes the parent
        st.apply_hook(ev("Stop", 60, json!({})));
        st.apply_lines(vec![line(
            "a",
            t0 + Duration::seconds(70),
            Kind::Assistant { model: m(), usage: usage(1_000) },
            true,
        )]);
        assert_eq!(st.agents["a"].status, Status::Done);
    }

    #[test]
    fn flags_stale_in_flight_status() {
        let mut st = State::new(PriceTable::default(), false, None);
        let now = Utc::now();
        let ts = |d: i64| (now - Duration::seconds(d)).timestamp_millis() as f64 / 1000.0;
        let ev = |name: &str, d: i64| {
            serde_json::from_value::<HookEvent>(json!({"session_id":"a","hook_event_name":name,"timestamp":ts(d)}))
                .unwrap()
        };
        st.apply_hook(ev("UserPromptSubmit", 300));
        assert!(st.stale_for(&st.agents["a"], now).is_some());
        st.apply_hook(ev("Stop", 290));
        assert!(st.stale_for(&st.agents["a"], now).is_none(), "done is never stale");
        st.apply_hook(ev("UserPromptSubmit", 30));
        assert!(st.stale_for(&st.agents["a"], now).is_none());
    }

    #[test]
    fn alerts_follow_status() {
        let mut st = State::new(PriceTable::default(), false, None);
        let now = Utc::now();
        let ts = |d: i64| (now - Duration::seconds(d)).timestamp_millis() as f64 / 1000.0;
        let ev = |name: &str, d: i64, extra: serde_json::Value| {
            let mut v = json!({"session_id":"a","hook_event_name":name,"timestamp":ts(d)});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<HookEvent>(v).unwrap()
        };
        let kinds = |st: &State| st.alerts(now).into_iter().map(|(_, k)| k).collect::<Vec<_>>();

        // short turn: no Done alert
        st.apply_hook(ev("UserPromptSubmit", 100, json!({})));
        st.apply_hook(ev("Stop", 90, json!({})));
        assert!(kinds(&st).is_empty());
        // long turn: Done
        st.apply_hook(ev("UserPromptSubmit", 80, json!({})));
        st.apply_hook(ev("Stop", 10, json!({})));
        assert_eq!(kinds(&st), vec![Alert::Done]);

        // same Bash command three times in a row: Loop; another tool resets it
        st.apply_hook(ev("UserPromptSubmit", 9, json!({})));
        let bash = json!({"tool_name":"Bash","tool_input":{"command":"pytest -q"}});
        for d in [8, 7, 6] {
            st.apply_hook(ev("PreToolUse", d, bash.clone()));
        }
        assert_eq!(kinds(&st), vec![Alert::Loop]);
        st.apply_hook(ev("PreToolUse", 5, json!({"tool_name":"Read","tool_input":{"file_path":"/x"}})));
        assert!(kinds(&st).is_empty());

        st.apply_hook(ev("PermissionRequest", 4, bash));
        assert_eq!(kinds(&st), vec![Alert::Blocked]);
    }

    #[test]
    fn held_question_keeps_its_label_and_ends_on_esc() {
        let mut st = State::new(PriceTable::default(), false, None);
        let now = Utc::now();
        let ev = |v: serde_json::Value| serde_json::from_value::<HookEvent>(v).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        st.hold(
            ev(json!({"session_id": "a", "hook_event_name": "PermissionRequest", "tool_name": "AskUserQuestion",
                "timestamp": now.timestamp() as f64, "tool_input": {"questions": [{"question": "Which color?"}]}})),
            tx,
        );
        let label = "BLOCKED (question: Which color?)";
        assert_eq!(st.agents["a"].status.label(), label);
        st.apply_hook(ev(json!({"session_id": "a", "hook_event_name": "Notification",
            "timestamp": now.timestamp() as f64 + 1.0,
            "notification_type": "permission_prompt", "message": "Claude needs your permission"})));
        assert_eq!(st.agents["a"].status.label(), label);
        assert!(st.alerts(now).contains(&("a".into(), Alert::Blocked)));
        assert!(st.pending.contains_key("a"));

        st.apply_lines(vec![line("a", now + Duration::seconds(5), Kind::Interrupted, false)]);
        assert!(st.agents["a"].ask.is_none() && rx.recv().is_err());
        assert!(!st.answer("a", &json!({"behavior": "allow"})));
    }

    #[test]
    fn holds_and_answers_permission_requests() {
        let mut st = State::new(PriceTable::default(), false, None);
        let ev = |name: &str, agent: Option<&str>| {
            serde_json::from_value::<HookEvent>(json!({
                "session_id": "a", "hook_event_name": name, "agent_id": agent,
                "tool_name": "Bash", "tool_input": {"command": "rm -rf build"},
            }))
            .unwrap()
        };
        let (tx, rx) = std::sync::mpsc::channel();
        st.hold(ev("PermissionRequest", None), tx);
        assert_eq!(st.agents["a"].ask.as_ref().unwrap().tool, "Bash");
        // the permission_prompt notification that follows keeps it open
        st.apply_hook(ev("Notification", None));
        assert!(st.decide("a", true));
        assert_eq!(rx.recv().unwrap(), r#"{"behavior":"allow"}"#);
        assert!(!st.decide("a", false), "answered once");

        // answered in the terminal: the next event drops the reply channel
        let (tx, rx) = std::sync::mpsc::channel();
        st.hold(ev("PermissionRequest", None), tx);
        st.apply_hook(ev("PostToolUse", None));
        assert!(rx.recv().is_err());
        assert!(st.agents["a"].ask.is_none());

        // a subagent's request is never held
        let (tx, rx) = std::sync::mpsc::channel();
        st.hold(ev("PermissionRequest", Some("sub-1")), tx);
        assert!(rx.recv().is_err());
    }

    #[test]
    fn flags_agents_sharing_a_tree_or_a_file() {
        let mut st = State::new(PriceTable::default(), false, None);
        let ev = |sid: &str, name: &str, cwd: &str, input: serde_json::Value| {
            serde_json::from_value::<HookEvent>(json!({
                "session_id": sid, "hook_event_name": name, "cwd": cwd,
                "tool_name": "Write", "tool_input": input,
            }))
            .unwrap()
        };
        let repo = env!("CARGO_MANIFEST_DIR");
        st.apply_hook(ev("a", "SessionStart", repo, json!({})));
        st.apply_hook(ev("b", "SessionStart", &format!("{repo}/src"), json!({})));
        st.apply_hook(ev("c", "SessionStart", "/nowhere/c", json!({})));
        st.apply_hook(ev("d", "SessionStart", "/nowhere/d", json!({})));
        let c = st.conflicts(Utc::now());
        assert_eq!(c["a"], ("b".to_string(), Shared::Tree));
        assert!(!c.contains_key("c"), "no repo, no shared file");

        // relative and absolute paths to the same file
        st.apply_hook(ev("c", "PreToolUse", "/nowhere/c", json!({"file_path": "x.rs"})));
        st.apply_hook(ev("d", "PreToolUse", "/nowhere/d", json!({"file_path": "/nowhere/c/x.rs"})));
        let c = st.conflicts(Utc::now());
        assert_eq!(c["d"], ("c".to_string(), Shared::File("/nowhere/c/x.rs".into())));
        assert!(st.alerts(Utc::now()).contains(&("c".to_string(), Alert::Conflict)));
    }

    #[test]
    fn five_hour_blocks() {
        let base = Utc.with_ymd_and_hms(2026, 10, 27, 9, 17, 0).unwrap();
        let rec = |h: i64| Record { ts: base + Duration::minutes(h), cost: 1.0, usage: Usage::default() };
        let records = vec![rec(0), rec(60), rec(250), rec(400)]; // 9:17, 10:17, 13:27 | 15:57
        let b = current_block(&records, base + Duration::minutes(410)).unwrap();
        assert_eq!(b.start, Utc.with_ymd_and_hms(2026, 10, 27, 15, 0, 0).unwrap());
        assert_eq!(b.cost, 1.0);
        assert!(b.active);
    }
}
