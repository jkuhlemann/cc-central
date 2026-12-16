//! Rendering: header metrics, clickable agent card grid, system panel, footer.

use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use ratatui::Frame;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph, Sparkline, Wrap};

use crate::github::{Ci, Pr};
use crate::hooks::{Status, truncate};
use crate::inbox::{self, Detail, GitInfo, Probe, Tier};
use crate::limits::{Kind, Limits, Reading};
use crate::pricing;
use crate::state::{Agent, SessionStats, State, Summary};
use crate::sysmon::Snapshot;

pub const CARD_HEIGHT: u16 = 8;
const SYS_HEIGHT: u16 = 4;
/// Below this terminal height the system panel yields its rows to the cards.
const SYS_MIN_TERM_HEIGHT: u16 = 18;
/// CPU samples kept for the sparkline (2 s each).
const CPU_HIST: usize = 120;
const MIN_CARD_WIDTH: u16 = 40;
const MAX_COLUMNS: u16 = 4;
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

#[derive(Default)]
pub struct UiState {
    pub approve: Option<Approve>,
    /// A question or plan being answered (`a`).
    pub prompt: Option<crate::prompt::Prompt>,
    pub notifier: crate::notify::Notifier,
    /// Plan limits from the status line, re-read every second.
    pub limits: Limits,
    pub selected: usize,
    /// Agent the selection belongs to; `selected` follows it when the order changes.
    pub selected_id: Option<String>,
    /// First visible card row.
    pub scroll: usize,
    pub attention_first: bool,
    /// One row per agent instead of cards (the `v` key).
    pub list_view: bool,
    /// Footer message: (text, is_error, shown_at).
    pub flash: Option<(String, bool, std::time::Instant)>,
    /// `/` filter text; `filtering` while it is being typed.
    pub filter: Option<String>,
    pub filtering: bool,
    /// Sessions marked with `b` for a broadcast prompt (`P`).
    pub marked: std::collections::HashSet<String>,
    /// [`State::conflict_labels`], refreshed every second.
    pub conflicts: std::collections::HashMap<String, String>,
    /// Card bounding boxes of the last frame → session id (for mouse clicks).
    pub hitmap: Vec<(Rect, String)>,
    /// Grid geometry of the last frame, for keyboard navigation.
    pub columns: usize,
    pub visible_rows: usize,
    pub tick: u64,
    /// Header metrics: (state generation, computed at, summary). Recomputed on
    /// change or once a second instead of every frame.
    pub summary: Option<(u64, Instant, Summary)>,
    /// System panel visible (the `m` key).
    pub show_sys: bool,
    /// Key binding overlay (the `?` key).
    pub show_help: bool,
    /// `NO_COLOR` is set.
    pub no_color: bool,
    pub sys: Option<Snapshot>,
    /// Host CPU % per sample, newest last.
    pub cpu_hist: VecDeque<u64>,
    /// Inbox view instead of the agent cards (the `i` key).
    pub inbox: bool,
    pub inbox_sel: usize,
    /// Session the inbox selection belongs to; `inbox_sel` follows it.
    pub inbox_sel_id: Option<String>,
    /// Inbox worker results: git state per cwd, transcript digest per session.
    pub git: HashMap<String, Probe<GitInfo>>,
    pub details: HashMap<String, Probe<Detail>>,
    /// Cwds with a git probe in flight (a cwd absent from `git` reads "checking…").
    pub git_pending: HashSet<String>,
    /// Sessions with a `g` card request in flight.
    pub card_pending: HashSet<String>,
    /// `Space`: recent output of the selected agent's herdr pane.
    pub peek: Option<Peek>,
    /// `p`: one-line reply being typed.
    pub reply: Option<Reply>,
    /// PRs per repo root (`gh`), `None` value when `gh` is unavailable.
    pub prs: HashMap<String, Probe<HashMap<String, Pr>>>,
    /// `x`: removal waiting for `y`.
    pub confirm: Option<Confirm>,
}

/// Case-insensitive substring match of the `/` filter against any field.
fn hit(filter: Option<&str>, fields: &[Option<&str>]) -> bool {
    let Some(f) = filter.map(str::to_lowercase).filter(|f| !f.is_empty()) else { return true };
    fields.iter().flatten().any(|s| s.to_lowercase().contains(&f))
}

fn agent_hit(state: &State, ui: &UiState, a: &Agent) -> bool {
    let Some(f) = ui.filter.as_deref() else { return true };
    let s = state.stats.get(&a.session_id);
    let name = state.display_name(a);
    // closed sessions: the title from the inbox's transcript digest
    let digest = ui.details.get(&a.session_id).and_then(|p| p.value.as_ref()).and_then(|d| d.title.as_deref());
    hit(
        Some(f),
        &[
            digest,
            Some(&name),
            a.cwd.as_deref(),
            s.and_then(|s| s.git_branch.as_deref()),
            s.and_then(|s| s.title.as_deref()),
            s.and_then(|s| s.last_prompt.as_deref()),
        ],
    )
}

/// Agents of the cards / list view, narrowed by the `/` filter.
pub fn shown_agents<'a>(state: &'a State, ui: &UiState) -> Vec<&'a Agent> {
    state.ordered_agents(ui.attention_first).into_iter().filter(|a| agent_hit(state, ui, a)).collect()
}

/// Inbox rows narrowed by the `/` filter.
pub fn shown_rows<'a>(state: &'a State, ui: &UiState, now: DateTime<Utc>) -> Vec<inbox::Row<'a>> {
    inbox::rows(state, &ui.git, now).into_iter().filter(|r| agent_hit(state, ui, r.agent)).collect()
}

pub struct Confirm {
    pub sid: String,
    pub name: String,
    /// Worktree to remove; `None` only forgets the session.
    pub worktree: Option<String>,
}

/// PR of `branch` in the repo at `cwd`, if `gh` knows one.
pub fn pr_for<'a>(ui: &'a UiState, cwd: Option<&str>, branch: Option<&str>) -> Option<&'a Pr> {
    ui.prs.get(inbox::repo_root(cwd?))?.value.as_ref()?.get(branch?)
}

fn pr_style(pr: &Pr) -> Style {
    match (pr.state.as_str(), pr.ci) {
        ("MERGED", _) => Style::new().magenta(),
        ("CLOSED", _) => Style::new().dark_gray(),
        (_, Ci::Fail) => Style::new().red(),
        _ if pr.review == "CHANGES_REQUESTED" => Style::new().yellow(),
        (_, Ci::Pass) => Style::new().green(),
        _ => Style::new(),
    }
}

pub struct Peek {
    pub name: String,
    pub pane: String,
    /// Last refresh request.
    pub at: Option<Instant>,
    /// A read is in flight; no new one is queued until it answers.
    pub pending: bool,
    /// `None` until the first read returns.
    pub text: Option<Result<String, String>>,
}

/// The `a` overlay: a held permission request, shown in full before answering.
pub struct Approve {
    pub sid: String,
    pub name: String,
    pub tool: String,
    pub lines: Vec<String>,
    pub truncated: bool,
}

impl Approve {
    /// Input lines that fit in a terminal `height` rows tall.
    pub fn room(height: u16) -> usize {
        height.saturating_sub(8) as usize
    }

    /// Still the request the agent waits on? It may have been answered in its
    /// pane, and the next one must not get this one's answer.
    pub fn is_current(&self, state: &State) -> bool {
        state.pending.contains_key(&self.sid)
            && state.agents.get(&self.sid).and_then(|a| a.ask.as_ref()).is_some_and(|a| {
                a.tool == self.tool && a.truncated == self.truncated && input_lines(a.input.as_ref()) == self.lines
            })
    }

    /// Only what was shown in full can be allowed.
    pub fn can_allow(&self, height: u16) -> bool {
        !self.truncated && self.lines.len() <= Self::room(height)
    }
}

/// `tool_input` as `key:` blocks with string values verbatim, so a command reads as typed.
pub fn input_lines(input: Option<&serde_json::Value>) -> Vec<String> {
    let Some(serde_json::Value::Object(map)) = input else {
        return input.map(|v| vec![v.to_string()]).unwrap_or_default();
    };
    let mut out = Vec::new();
    for (k, v) in map {
        out.push(format!("{k}:"));
        match v {
            serde_json::Value::String(s) => out.extend(s.lines().map(|l| format!("  {l}"))),
            other => out.push(format!("  {other}")),
        }
    }
    out
}

pub struct Reply {
    pub name: String,
    pub pane: String,
    pub text: String,
    /// Goes to every marked agent instead of `pane`.
    pub broadcast: bool,
}

/// Marked agents a broadcast reaches: (name, herdr pane), and the names of
/// those skipped because they're busy, blocked or gone.
pub fn broadcast_targets(
    state: &State,
    marked: &std::collections::HashSet<String>,
) -> (Vec<(String, String)>, Vec<String>) {
    let (mut send, mut skip) = (Vec::new(), Vec::new());
    for a in state.ordered_agents(false).into_iter().filter(|a| marked.contains(&a.session_id)) {
        let name = state.display_name(a);
        match &a.mux.herdr_pane {
            // a prompt mid-turn would queue; herdr rejects one at a permission dialog
            Some(pane) if a.status.is_resting() => send.push((name, pane.clone())),
            _ => skip.push(format!("{name} ({})", a.status.label().to_lowercase())),
        }
    }
    (send, skip)
}

impl UiState {
    pub fn push_sys(&mut self, snap: Snapshot) {
        if self.cpu_hist.len() == CPU_HIST {
            self.cpu_hist.pop_front();
        }
        self.cpu_hist.push_back(snap.cpu.round() as u64);
        self.sys = Some(snap);
    }
}

pub fn status_color(s: &Status) -> Color {
    match s {
        // terminal default fg: Gray is near-invisible on light themes
        Status::Idle => Color::Reset,
        Status::Thinking | Status::Compacting => Color::Cyan,
        Status::Tool(..) => Color::Yellow,
        Status::Blocked(_) | Status::Error(_) => Color::Red,
        Status::Done => Color::Green,
        Status::Waiting(_) => Color::Magenta,
        Status::Offline | Status::Unknown => Color::DarkGray,
    }
}

pub fn fmt_tokens(n: u64) -> String {
    match n {
        0..1_000 => n.to_string(),
        1_000..1_000_000 => format!("{}k", n / 1_000),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

pub fn fmt_bytes(n: u64) -> String {
    const K: u64 = 1024;
    match n {
        0..K => format!("{n}B"),
        K..0x10_0000 => format!("{}K", n / K),
        0x10_0000..0x4000_0000 => format!("{}M", n / 0x10_0000),
        _ => format!("{:.1}G", n as f64 / 0x4000_0000 as f64),
    }
}

/// Green / yellow ≥60% / red ≥85%.
fn level_color(frac: f64) -> Color {
    match frac {
        f if f >= 0.85 => Color::Red,
        f if f >= 0.6 => Color::Yellow,
        _ => Color::Green,
    }
}

/// `3h 12m`, or `2d 04h` from a day up.
pub fn fmt_left(secs: i64) -> String {
    let (h, m) = (secs / 3600, secs / 60 % 60);
    if h >= 24 { format!("{}d {:02}h", h / 24, h % 24) } else { format!("{h}h {m:02}m") }
}

fn frac(part: u64, total: u64) -> f64 {
    if total == 0 { 0.0 } else { part as f64 / total as f64 }
}

/// `3% · 412M · 5 procs` for a live session's process tree.
fn proc_badge(ui: &UiState, agent: &Agent) -> Option<String> {
    if agent.status == Status::Offline {
        return None;
    }
    let t = ui.sys.as_ref()?.per_session.get(&agent.session_id)?;
    Some(format!("{:.0}% · {} · {} procs", t.cpu, fmt_bytes(t.rss), t.procs))
}

pub fn fmt_ago(since: DateTime<Utc>, now: DateTime<Utc>) -> String {
    let s = (now - since).num_seconds().max(0);
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m", s / 60),
        3600..86400 => format!("{}h {}m", s / 3600, (s % 3600) / 60),
        _ => format!("{}d", s / 86400),
    }
}

/// `fable-5-1 · xhigh · plan`: model (transcript, else hooks), effort level,
/// permission mode unless default.
fn model_badges(agent: &Agent, stats: Option<&SessionStats>) -> String {
    let mut out = stats
        .and_then(|s| s.model.clone())
        .or_else(|| agent.model.clone())
        .map(|m| pricing::normalize(&m))
        .unwrap_or_else(|| "—".into());
    if let Some(e) = &agent.effort {
        out = format!("{out} · {e}");
    }
    if let Some(p) = agent.permission_mode.as_deref().filter(|p| *p != "default") {
        out = format!("{out} · {p}");
    }
    out
}

fn bar(frac: f64, width: usize) -> String {
    let filled = ((frac.clamp(0.0, 1.0) * width as f64).round() as usize).min(width);
    format!("[{}{}]", "█".repeat(filled), "░".repeat(width - filled))
}

pub fn draw(f: &mut Frame, state: &State, ui: &mut UiState) {
    let now = Utc::now();
    // every view rebuilds it; a view without clickable rects must not leave stale ones
    ui.hitmap.clear();
    let sys_h = if ui.show_sys && f.area().height >= SYS_MIN_TERM_HEIGHT { SYS_HEIGHT } else { 0 };
    let [header, body, sys, footer] = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(CARD_HEIGHT),
        Constraint::Length(sys_h),
        Constraint::Length(1),
    ])
    .areas(f.area());

    draw_header(f, header, state, ui, now);
    if sys_h > 0 {
        draw_sys(f, sys, ui);
    }

    if ui.inbox {
        draw_inbox(f, body, state, ui, now);
        draw_footer(f, footer, ui);
        return;
    }

    let agents = shown_agents(state, ui);
    if let Some(i) = ui.selected_id.as_ref().and_then(|id| agents.iter().position(|a| &a.session_id == id)) {
        ui.selected = i;
    }
    let active = agents.iter().filter(|a| a.status != Status::Offline).count();
    let body_block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(format!(" ACTIVE AGENTS ({active}) "))
        .title_style(Style::new().bold());
    let inner = body_block.inner(body);
    f.render_widget(body_block, body);

    if agents.is_empty() {
        let msg = vec![
            Line::from("No agents yet."),
            Line::from(""),
            Line::from("Run `cc-central install-hooks` once, then start (or prompt) a Claude Code session."),
            Line::from("Use `--discover` to also list sessions found only in ~/.claude/projects transcripts."),
        ];
        f.render_widget(Paragraph::new(msg).dark_gray(), inner);
    } else if ui.list_view {
        draw_list(f, inner, state, &agents, ui, now);
    } else {
        draw_grid(f, inner, state, &agents, ui, now);
    }
    ui.selected_id = agents.get(ui.selected).map(|a| a.session_id.clone());
    draw_footer(f, footer, ui);
}

/// Flash message or key hints, then the overlays that cover the whole frame.
fn draw_footer(f: &mut Frame, footer: Rect, ui: &mut UiState) {
    let line = match &ui.flash {
        Some((msg, err, at)) if at.elapsed().as_secs() < 6 => {
            Line::from(Span::styled(format!(" {msg}"), if *err { Style::new().red() } else { Style::new().green() }))
        }
        _ => match &ui.filter {
            Some(f) if ui.filtering => {
                Line::from(vec![Span::raw(format!(" /{f}▏")).bold(), Span::raw("  ⏎ keep · Esc clear").dark_gray()])
            }
            Some(f) => Line::from(vec![Span::raw(format!(" filter: {f}")).yellow(), Span::raw("  / edit").dark_gray()]),
            None => footer_help(footer.width),
        },
    };
    f.render_widget(Paragraph::new(line), footer);
    if let Some(p) = &ui.peek {
        draw_peek(f, p);
    }
    if let Some(r) = &ui.reply {
        draw_reply(f, r);
    }
    if let Some(c) = &ui.confirm {
        draw_confirm(f, c);
    }
    if let Some(a) = &ui.approve {
        draw_approve(f, a);
    }
    if let Some(p) = &mut ui.prompt {
        crate::prompt::draw(f, p);
    }
    if ui.show_help {
        draw_help(f);
    }
    // https://no-color.org: drop colors, keep bold/thick borders/blinking dots
    if ui.no_color {
        for cell in &mut f.buffer_mut().content {
            cell.fg = Color::Reset;
            cell.bg = Color::Reset;
        }
    }
}

/// Key bindings, most useful first: (key, footer label, help text).
const KEYS: &[(&str, &str, &str)] = &[
    ("click/1-9", "focus pane", "focus the agent's multiplexer pane"),
    ("←↑↓→/hjkl ⏎", "select", "move the selection, Enter focuses it"),
    ("i", "inbox", "quiet ≥2h sessions; Enter focuses or resumes"),
    ("/", "filter", "narrow cards or inbox by name, branch, title or prompt"),
    ("a", "answer", "blocked agent: allow or deny a permission, answer a question, approve a plan"),
    ("b / P", "mark / broadcast", "mark idle herdr agents, then send one prompt to all of them"),
    ("␣ / p", "peek / reply", "live herdr agent: recent output / send a one-line prompt"),
    ("x", "clean up", "inbox, closed session: remove its worktree if clean and pushed/merged"),
    ("g / f", "card / fork", "inbox: LLM summary (haiku) / new session with a handoff"),
    ("v", "view", "cards / one row per agent"),
    ("s", "sort", "first seen / attention first"),
    ("m", "monitor", "show / hide the system panel"),
    ("r", "reset stats", "recount cost and tokens from new lines"),
    ("c", "clear offline", "drop offline agents"),
    ("q", "quit", "quit (also Ctrl-C)"),
];

/// As many bindings as fit, then `[?] help` for the rest.
fn footer_help(width: u16) -> Line<'static> {
    let more = Span::raw(" [?] help").bold();
    let mut budget = (width as usize).saturating_sub(more.width());
    let mut spans = Vec::new();
    for (i, (key, label, _)) in KEYS.iter().enumerate() {
        let s = Span::raw(format!(" [{key}] {label} "));
        if s.width() > budget {
            break;
        }
        budget -= s.width();
        spans.push(if i == 0 { s } else { s.dark_gray() });
    }
    spans.push(more);
    Line::from(spans)
}

/// Centered box covering most of the frame.
pub(crate) fn overlay(f: &mut Frame, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Max(width)]).flex(Flex::Center).areas(f.area());
    let [area] = Layout::vertical([Constraint::Max(height)]).flex(Flex::Center).areas(area);
    f.render_widget(Clear, area);
    area
}

fn draw_peek(f: &mut Frame, p: &Peek) {
    let area = overlay(f, 120, f.area().height.saturating_sub(4));
    let title = format!(" PEEK {} · {} — p reply · ␣/Esc close ", p.name, p.pane);
    let block = Block::bordered().border_type(BorderType::Rounded).title(title).title_style(Style::new().bold());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let text = match &p.text {
        None => Text::from("reading pane…").dark_gray(),
        Some(Err(e)) => Text::from(e.clone()).red(),
        Some(Ok(t)) => {
            // newest output at the bottom: keep the last lines that fit
            let lines: Vec<&str> = t.trim_end().lines().collect();
            let skip = lines.len().saturating_sub(inner.height as usize);
            Text::from(lines[skip..].iter().map(|l| Line::from(l.to_string())).collect::<Vec<_>>())
        }
    };
    f.render_widget(Paragraph::new(text), inner);
}

fn draw_reply(f: &mut Frame, r: &Reply) {
    let area = overlay(f, 100, 3);
    let title = format!(" REPLY to {} — ⏎ send · Esc cancel ", r.name);
    let block = Block::bordered().border_type(BorderType::Rounded).title(title).title_style(Style::new().bold());
    let inner = block.inner(area);
    f.render_widget(block, area);
    // keep the cursor end visible when the text is wider than the box
    let shown: String = {
        let chars: Vec<char> = r.text.chars().collect();
        chars[chars.len().saturating_sub(inner.width.saturating_sub(2) as usize)..].iter().collect()
    };
    f.render_widget(Paragraph::new(format!("{shown}▏")), inner);
}

fn draw_confirm(f: &mut Frame, c: &Confirm) {
    let what = match &c.worktree {
        Some(wt) => vec![
            Line::from("Remove worktree (clean, work pushed or merged):"),
            Line::from(format!("  {wt}")).bold(),
            Line::from("and forget the session?"),
        ],
        None => vec![Line::from("No worktree to remove. Forget the session?")],
    };
    let mut lines = what;
    lines.extend([Line::from(""), Line::from("y remove · any other key cancels").dark_gray()]);
    let area = overlay(f, 90, lines.len() as u16 + 2);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" CLEAN UP {} ", c.name))
        .title_style(Style::new().bold().red());
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_approve(f: &mut Frame, a: &Approve) {
    let room = Approve::room(f.area().height);
    let mut lines: Vec<Line> = a.lines.iter().take(room).map(|l| Line::from(l.as_str())).collect();
    lines.push(Line::from(""));
    if a.truncated {
        lines.push(Line::from("Input was cut by cc-report: answer in the agent's pane.").red());
    } else if a.lines.len() > room {
        lines.push(
            Line::from(format!("{} more lines don't fit: answer in the agent's pane.", a.lines.len() - room)).red(),
        );
    }
    let keys = if a.can_allow(f.area().height) { "y allow once · n deny · Esc close" } else { "n deny · Esc close" };
    lines.push(Line::from(keys).dark_gray());
    let area = overlay(f, 100, lines.len() as u16 + 2);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .title(format!(" {} wants to run {} ", a.name, a.tool))
        .title_style(Style::new().bold().yellow());
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_help(f: &mut Frame) {
    let mut lines: Vec<Line> =
        KEYS.iter().map(|(key, _, text)| Line::from(vec![format!(" {key:>12}  ").bold(), Span::raw(*text)])).collect();
    lines.extend([Line::from(""), Line::from(" any key closes this").dark_gray()]);
    let [area] = Layout::horizontal([Constraint::Length(58)]).flex(Flex::Center).areas(f.area());
    let [area] = Layout::vertical([Constraint::Length(lines.len() as u16 + 2)]).flex(Flex::Center).areas(area);
    f.render_widget(Clear, area);
    let block = Block::bordered().border_type(BorderType::Rounded).title(" KEYS ").title_style(Style::new().bold());
    f.render_widget(Paragraph::new(lines).block(block), area);
}

fn draw_header(f: &mut Frame, area: Rect, state: &State, ui: &mut UiState, now: DateTime<Utc>) {
    let fresh =
        matches!(&ui.summary, Some((g, at, _)) if *g == state.generation && at.elapsed() < Duration::from_secs(1));
    if !fresh {
        ui.summary = Some((state.generation, Instant::now(), state.summary(now)));
    }
    let Some((_, _, s)) = &ui.summary else { return };
    let sep = || Span::raw("  │  ").dark_gray();
    let mut spans = vec![
        Span::raw(" Today: ").dark_gray(),
        Span::raw(format!("${:.2}", s.today_cost)).bold().green(),
        Span::raw(format!(" ({} tok)", fmt_tokens(s.today_tokens))),
        sep(),
        Span::raw("Cache hit: ").dark_gray(),
        Span::raw(s.cache_hit_rate.map(|r| format!("{:.1}%", r * 100.0)).unwrap_or_else(|| "—".into())).bold(),
    ];
    let now_s = now.timestamp();
    let limit = |kind: Kind, r: Reading| {
        let mut out = vec![sep(), Span::raw(format!("{}: ", kind.label())).dark_gray()];
        match r {
            Reading::Used { percent, resets_at } => {
                let style = Style::new().bold().fg(level_color(percent / 100.0));
                out.push(Span::styled(format!("{percent:.0}%"), style));
                out.push(Span::raw(format!(" ({} left)", fmt_left(resets_at - now_s))));
            }
            Reading::Expired { .. } => out.push(Span::raw("reset").dark_gray()),
        }
        out
    };
    let five = ui.limits.reading(Kind::FiveHour, now_s);
    match (five, &s.block) {
        (Some(r), _) => spans.extend(limit(Kind::FiveHour, r)),
        // no usable report from the status line: estimate from the transcripts
        (None, Some(b)) if b.active => {
            spans.extend([sep(), Span::raw("5h window: ").dark_gray()]);
            spans.push(Span::raw(format!("{} left", fmt_left((b.end - now).num_seconds()))).bold().yellow());
            spans.push(Span::raw(format!(" (${:.2}", b.cost)));
            if let Some(rate) = s.burn_rate {
                spans.push(Span::raw(format!(", ${rate:.2}/h")));
            }
            spans.push(Span::raw(")"));
        }
        _ => spans.extend([sep(), Span::raw("5h window: ").dark_gray(), Span::raw("idle").dark_gray()]),
    }
    if let Some(r) = ui.limits.reading(Kind::SevenDay, now_s) {
        spans.extend(limit(Kind::SevenDay, r));
    }
    if let (Some(_), Some(rate)) = (five, s.burn_rate) {
        spans.extend([sep(), Span::raw(format!("${rate:.2}/h"))]);
    }
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" CLAUDE COMMAND CENTRAL ")
        .title_style(Style::new().bold().fg(Color::Magenta));
    f.render_widget(Paragraph::new(Line::from(spans)).block(block), area);
}

/// Host resources plus what the Claude Code process trees use, with a CPU sparkline.
fn draw_sys(f: &mut Frame, area: Rect, ui: &UiState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(" SYSTEM ")
        .title_style(Style::new().bold());
    let inner = block.inner(area);
    f.render_widget(block, area);
    let Some(s) = &ui.sys else {
        f.render_widget(Paragraph::new(" sampling…").dark_gray(), inner);
        return;
    };

    let spark_w = if inner.width >= 110 { 30 } else { 0 };
    let [text, spark] = Layout::horizontal([Constraint::Fill(1), Constraint::Length(spark_w)]).areas(inner);
    let sep = || Span::raw("  │  ").dark_gray();
    let label = |s: &str| Span::raw(format!("{s} ")).dark_gray();
    let gauge = |name: &str, fr: f64, detail: String| {
        [label(name), Span::styled(bar(fr, 8), Style::new().fg(level_color(fr))), Span::raw(format!(" {detail}"))]
    };

    let mut top: Vec<Span> = Vec::new();
    top.extend(gauge("CPU", s.cpu as f64 / 100.0, format!("{:>3.0}% ({}c)", s.cpu, s.cores)));
    top.push(sep());
    let mem = frac(s.mem_used, s.mem_total);
    top.extend(gauge("RAM", mem, format!("{}/{}", fmt_bytes(s.mem_used), fmt_bytes(s.mem_total))));
    if s.swap_total > 0 {
        top.push(sep());
        top.push(label("Swap"));
        // swapping under load is what makes many agents feel sluggish
        let swap_style = if s.swap_used > 0 && mem >= 0.85 { Style::new().yellow() } else { Style::new() };
        top.push(Span::styled(format!("{}/{}", fmt_bytes(s.swap_used), fmt_bytes(s.swap_total)), swap_style));
    }
    if s.disk_total > 0 {
        top.push(sep());
        top.push(label("Disk"));
        let free = frac(s.disk_free, s.disk_total);
        let disk_style = if free < 0.1 { Style::new().red().bold() } else { Style::new() };
        top.push(Span::styled(format!("{} free", fmt_bytes(s.disk_free)), disk_style));
    }

    let bottom = Line::from(vec![
        label("Claude"),
        Span::raw(format!("{} live", s.sessions)).bold(),
        Span::raw(format!(" · {:.0}% CPU · {} RSS · {} procs", s.claude.cpu, fmt_bytes(s.claude.rss), s.claude.procs)),
        sep(),
        label("Net"),
        Span::raw(format!("↓{}/s ↑{}/s", fmt_bytes(s.net_rx), fmt_bytes(s.net_tx))),
        sep(),
        label("Load"),
        Span::raw(format!("{:.1} {:.1} {:.1}", s.load[0], s.load[1], s.load[2])),
    ]);
    f.render_widget(Paragraph::new(vec![Line::from(top), bottom]), text);

    if spark_w > 0 {
        let data: Vec<u64> =
            ui.cpu_hist.iter().skip(ui.cpu_hist.len().saturating_sub(spark_w as usize)).copied().collect();
        f.render_widget(Sparkline::default().data(data).max(100).style(Style::new().fg(Color::Cyan)), spark);
    }
}

fn draw_grid(f: &mut Frame, area: Rect, state: &State, agents: &[&Agent], ui: &mut UiState, now: DateTime<Utc>) {
    let cols = (area.width / MIN_CARD_WIDTH).clamp(1, MAX_COLUMNS) as usize;
    let rows_visible = (area.height / CARD_HEIGHT).max(1) as usize;
    ui.columns = cols;
    ui.visible_rows = rows_visible;
    ui.selected = ui.selected.min(agents.len() - 1);

    // keep the selection on screen
    let sel_row = ui.selected / cols;
    if sel_row < ui.scroll {
        ui.scroll = sel_row;
    } else if sel_row >= ui.scroll + rows_visible {
        ui.scroll = sel_row + 1 - rows_visible;
    }
    let total_rows = agents.len().div_ceil(cols);
    ui.scroll = ui.scroll.min(total_rows.saturating_sub(rows_visible));

    let card_w = area.width / cols as u16;
    for (i, agent) in agents.iter().enumerate() {
        let (row, col) = (i / cols, i % cols);
        if row < ui.scroll || row >= ui.scroll + rows_visible {
            continue;
        }
        let x = area.x + col as u16 * card_w;
        let w = if col + 1 == cols { area.x + area.width - x } else { card_w };
        let rect = Rect::new(x, area.y + (row - ui.scroll) as u16 * CARD_HEIGHT, w, CARD_HEIGHT);
        let stats = state.stats.get(&agent.session_id);
        draw_card(f, rect, i, agent, stats, state, ui, now);
        ui.hitmap.push((rect, agent.session_id.clone()));
    }
    if total_rows > rows_visible {
        draw_more(f, area, ui.scroll + rows_visible, total_rows);
    }
}

/// One row per agent: for narrow panes or many agents.
fn draw_list(f: &mut Frame, area: Rect, state: &State, agents: &[&Agent], ui: &mut UiState, now: DateTime<Utc>) {
    let rows_visible = area.height.max(1) as usize;
    ui.columns = 1;
    ui.visible_rows = rows_visible;
    ui.selected = ui.selected.min(agents.len() - 1);
    if ui.selected < ui.scroll {
        ui.scroll = ui.selected;
    } else if ui.selected >= ui.scroll + rows_visible {
        ui.scroll = ui.selected + 1 - rows_visible;
    }
    ui.scroll = ui.scroll.min(agents.len().saturating_sub(rows_visible));

    let col = |s: &str, w: usize| format!("{:<w$} ", truncate(s, w));
    // Fixed: marker/dot/key (5), context and cost (13 each). Name and status
    // shrink on narrow panes; model and procs only show when the task still
    // gets 20 columns.
    const MODEL_W: usize = 20;
    const PROCS_W: usize = 22;
    let width = area.width as usize;
    let half = width.saturating_sub(5 + 26 + 2 + 16) / 2; // 16: keep some task visible
    let (name_w, status_w) = (half.clamp(8, 26), half.clamp(8, 28));
    let rest = width.saturating_sub(5 + name_w + status_w + 2 + 26);
    let show_procs = rest >= PROCS_W + 1 + 20;
    let show_model = rest >= PROCS_W + MODEL_W + 2 + 20;
    for (i, agent) in agents.iter().enumerate().skip(ui.scroll).take(rows_visible) {
        let rect = Rect::new(area.x, area.y + (i - ui.scroll) as u16, area.width, 1);
        let stats = state.stats.get(&agent.session_id);
        let stale = state.stale_for(agent, now);
        let color = if stale.is_some() { Color::DarkGray } else { status_color(&agent.status) };
        let blink_off = matches!(agent.status, Status::Blocked(_)) && (ui.tick / 5) % 2 == 1;
        let dot = if blink_off { "○" } else { "●" };
        let marker = if i == ui.selected { "▶" } else { " " };
        let key = if ui.marked.contains(&agent.session_id) {
            "◆".into()
        } else if i < 9 {
            (i + 1).to_string()
        } else {
            " ".into()
        };
        let pane = agent.mux.label().map(|p| format!("[{p}] ")).unwrap_or_default();
        let branch = stats.and_then(|s| s.git_branch.as_deref()).map(|b| format!(" ({b})")).unwrap_or_default();
        let name = format!("{pane}{}{branch}", state.display_name(agent));
        let mut status = agent.status.label();
        if let Some(quiet) = stale {
            status = format!("{status} · quiet {}", fmt_ago(now - chrono::Duration::seconds(quiet), now));
        } else if matches!(agent.status, Status::Thinking | Status::Tool(..) | Status::Compacting) {
            status = format!("{} {status}", SPINNER[ui.tick as usize % SPINNER.len()]);
        }
        if agent.subagents > 0 {
            status = format!("{status} ⤷{}", agent.subagents);
        }
        if agent.looping() {
            status = format!("{status} · loop ×{}", agent.repeats);
        }
        if state.pending.contains_key(&agent.session_id) {
            status = format!("{status} · [a] answer");
        }
        if let Some(c) = ui.conflicts.get(&agent.session_id) {
            status = format!("{status} · ⚠ {c}");
        }
        let (ctx, cost) = match stats {
            Some(s) => {
                let frac = s.context as f64 / state.context_limit_for(s) as f64;
                (format!("{} {:>3.0}%", bar(frac, 5), frac * 100.0), format!("${:>6.2} T{}", s.cost, s.turns))
            }
            None => ("—".into(), "—".into()),
        };
        let task = state.task_label(agent).unwrap_or_else(|| "—".into());
        let mut spans = vec![
            Span::raw(marker).bold(),
            Span::styled(format!("{dot} "), Style::new().fg(color)),
            Span::raw(format!("{key} ")),
            Span::raw(col(&name, name_w)),
            Span::styled(col(&status, status_w), Style::new().fg(color)),
        ];
        if show_model {
            spans.push(Span::raw(col(&model_badges(agent, stats), MODEL_W)).dark_gray());
        }
        spans.extend([Span::raw(col(&ctx, 12)), Span::raw(col(&cost, 12))]);
        if show_procs {
            spans.push(Span::raw(col(&proc_badge(ui, agent).unwrap_or_else(|| "—".into()), PROCS_W)).dark_gray());
        }
        spans.push(Span::raw(task).dark_gray());
        let mut line = Line::from(spans);
        if i == ui.selected {
            line = line.bold();
        }
        if agent.status == Status::Offline {
            line = line.dark_gray();
        }
        f.render_widget(Paragraph::new(line), rect);
        ui.hitmap.push((rect, agent.session_id.clone()));
    }
    if agents.len() > rows_visible {
        draw_more(f, area, ui.scroll + rows_visible, agents.len());
    }
}

/// `5h`, `3d`: fixed-width age for the inbox column.
fn short_age(secs: i64) -> String {
    if secs < 86400 { format!("{}h", secs / 3600) } else { format!("{}d", secs / 86400) }
}

fn tier_color(t: Tier) -> Color {
    match t {
        Tier::Warm => Color::Yellow,
        Tier::Stale => Color::Magenta,
        Tier::Zombie => Color::Red,
    }
}

/// Quiet sessions on the left, the selected one's "where did I leave off" on the right.
fn draw_inbox(f: &mut Frame, area: Rect, state: &State, ui: &mut UiState, now: DateTime<Utc>) {
    let rows = shown_rows(state, ui, now);
    if let Some(i) = ui.inbox_sel_id.as_ref().and_then(|id| rows.iter().position(|r| &r.agent.session_id == id)) {
        ui.inbox_sel = i;
    }
    ui.inbox_sel = ui.inbox_sel.min(rows.len().saturating_sub(1));
    ui.inbox_sel_id = rows.get(ui.inbox_sel).map(|r| r.agent.session_id.clone());

    let wide = area.width >= 110;
    let [list_area, detail_area] = if wide {
        Layout::horizontal([Constraint::Percentage(45), Constraint::Fill(1)]).areas(area)
    } else {
        Layout::vertical([Constraint::Percentage(40), Constraint::Fill(1)]).areas(area)
    };
    let block = |title: String| {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .title(title)
            .title_style(Style::new().bold())
    };
    let list_block = block(format!(" INBOX ({}) — quiet ≥2h ", rows.len()));
    let inner = list_block.inner(list_area);
    f.render_widget(list_block, list_area);
    ui.hitmap.clear();
    if rows.is_empty() {
        f.render_widget(Paragraph::new(" Nothing quiet for 2h+. [i] back to agents").dark_gray(), inner);
        return;
    }

    let visible = inner.height.max(1) as usize;
    ui.visible_rows = visible;
    if ui.inbox_sel < ui.scroll {
        ui.scroll = ui.inbox_sel;
    } else if ui.inbox_sel >= ui.scroll + visible {
        ui.scroll = ui.inbox_sel + 1 - visible;
    }
    ui.scroll = ui.scroll.min(rows.len().saturating_sub(visible));
    let mut prev_repo = None;
    for (i, r) in rows.iter().enumerate().skip(ui.scroll).take(visible) {
        let rect = Rect::new(inner.x, inner.y + (i - ui.scroll) as u16, inner.width, 1);
        let live = !inbox::needs_resume(r.agent);
        let title = ui
            .details
            .get(&r.agent.session_id)
            .and_then(|p| p.value.as_ref())
            .and_then(|d| d.title.clone())
            .or_else(|| state.task_label(r.agent))
            .unwrap_or_else(|| state.display_name(r.agent));
        // repo shown once per group
        let repo = if prev_repo == Some(&r.repo) { String::new() } else { r.repo.clone() };
        prev_repo = Some(&r.repo);
        let mut line = Line::from(vec![
            Span::raw(if i == ui.inbox_sel { "▶" } else { " " }).bold(),
            Span::styled(
                if live { "● " } else { "○ " },
                Style::new().fg(if live { Color::Green } else { Color::DarkGray }),
            ),
            Span::styled(format!("{:<7}", r.tier.label()), Style::new().fg(tier_color(r.tier))),
            Span::raw(format!("{:>4} ", short_age(r.idle_secs))).dark_gray(),
            Span::raw(format!("{:<14} ", truncate(&repo, 14))).bold(),
            Span::raw(title),
        ]);
        if i == ui.inbox_sel {
            line = line.bold();
        }
        f.render_widget(Paragraph::new(line), rect);
        ui.hitmap.push((rect, r.agent.session_id.clone()));
    }
    if rows.len() > visible {
        draw_more(f, inner, ui.scroll + visible, rows.len());
    }

    let Some(r) = rows.get(ui.inbox_sel) else { return };
    let detail_block = block(" WHERE YOU LEFT OFF ".into());
    let d_inner = detail_block.inner(detail_area);
    f.render_widget(detail_block, detail_area);
    let lines = detail_lines(state, ui, r, now);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), d_inner);
}

fn detail_lines(state: &State, ui: &UiState, r: &inbox::Row, now: DateTime<Utc>) -> Vec<Line<'static>> {
    let a = r.agent;
    let stats = state.stats.get(&a.session_id);
    let detail = ui.details.get(&a.session_id).and_then(|p| p.value.as_ref());
    let label = |s: &str| Span::raw(format!("{s:<10}")).dark_gray();
    let mut out = Vec::new();

    let title = detail.and_then(|d| d.title.clone()).or_else(|| state.task_label(a));
    out.push(Line::from(title.unwrap_or_else(|| state.display_name(a))).bold());
    let ago = fmt_ago(now - chrono::Duration::seconds(r.idle_secs), now);
    let status = if inbox::needs_resume(a) {
        Line::from(vec![
            label("Status"),
            Span::raw("closed").dark_gray(),
            Span::raw(format!(" · last active {ago} ago · ")),
            Span::raw("⏎ resume · f fork · g card · x clean").bold(),
        ])
    } else {
        let pane = a.mux.label().map(|p| format!(" in {p}")).unwrap_or_default();
        Line::from(vec![
            label("Status"),
            Span::styled(format!("{}{pane}", a.status.label()), Style::new().fg(status_color(&a.status))),
            Span::raw(format!(" · quiet {ago} · ")),
            Span::raw("⏎ focus · f fork · g card").bold(),
        ])
    };
    out.push(status);
    if let Some(cwd) = &r.cwd {
        out.push(Line::from(vec![label("Where"), Span::raw(cwd.clone())]));
    }
    let git = match r.cwd.as_ref().and_then(|c| ui.git.get(c)) {
        None => Span::raw("checking…").dark_gray(),
        Some(Probe { value: None, .. }) => Span::raw("not a git checkout (or gone)").dark_gray(),
        Some(Probe { value: Some(g), .. }) => {
            let mut parts = vec![g.branch.clone().unwrap_or_else(|| "detached".into())];
            parts.push(match (g.changed, &g.shortstat) {
                (0, _) => "clean".into(),
                (n, Some(s)) => format!("{n} changed ({s})"),
                (n, None) => format!("{n} changed"),
            });
            match g.ahead {
                Some(0) => {}
                Some(n) => parts.push(format!("{n} unpushed")),
                None => parts.push("no upstream".into()),
            }
            let style =
                if g.changed > 0 || g.ahead.is_some_and(|n| n > 0) { Style::new().yellow() } else { Style::new() };
            Span::styled(parts.join(" · "), style)
        }
    };
    out.push(Line::from(vec![label("Git"), git]));
    let branch = r
        .cwd
        .as_ref()
        .and_then(|c| ui.git.get(c))
        .and_then(|p| p.value.as_ref())
        .and_then(|g| g.branch.as_deref())
        .or(stats.and_then(|s| s.git_branch.as_deref()));
    if let Some(pr) = pr_for(ui, r.cwd.as_deref(), branch) {
        out.push(Line::from(vec![label("PR"), Span::styled(pr.badge(), pr_style(pr))]));
    }

    if ui.card_pending.contains(&a.session_id) {
        out.push(Line::from(""));
        out.push(Line::from(format!("{} summarizing with haiku…", SPINNER[(ui.tick as usize) % SPINNER.len()])).cyan());
    }
    if let Some(c) = detail.and_then(|d| d.card.as_ref()) {
        let age = DateTime::from_timestamp(c.at, 0).map(|t| format!(" · {} ago", fmt_ago(t, now))).unwrap_or_default();
        out.push(Line::from(""));
        out.push(Line::from(Span::raw(format!("Card (haiku{age})")).bold().magenta()));
        out.push(Line::from(c.goal.clone()));
        for i in &c.completed {
            out.push(Line::from(format!("  ✓ {i}")).dark_gray());
        }
        for i in &c.open_items {
            out.push(Line::from(format!("  ☐ {i}")));
        }
        if !c.blocker.trim().is_empty() {
            out.push(Line::from(format!("  ⚠ {}", c.blocker)).yellow());
        }
    }
    let mut section = |name: &str, text: Option<String>, max: usize| {
        if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
            out.push(Line::from(""));
            out.push(Line::from(Span::raw(name.to_string()).bold().cyan()));
            for l in truncate(t.trim(), max).lines().take(12) {
                out.push(Line::from(l.to_string()));
            }
        }
    };
    section("Goal (first ask)", detail.and_then(|d| d.first_prompt.clone()), 300);
    section("Last ask", detail.filter(|d| d.last_prompt != d.first_prompt).and_then(|d| d.last_prompt.clone()), 300);
    section("Last reply", a.last_assistant.clone(), 900);
    section(
        "Recap",
        detail.and_then(|d| d.away_summary.clone()).or_else(|| stats.and_then(|s| s.away_summary.clone())),
        600,
    );
    if let Some(d) = detail
        && d.plan.is_some()
    {
        out.push(Line::from(""));
        let name = d.plan_title.clone().unwrap_or_else(|| "plan".into());
        let counts = if d.todos_open.is_empty() && d.todos_done == 0 {
            String::new()
        } else {
            format!(" — {} open / {} done", d.todos_open.len(), d.todos_done)
        };
        out.push(Line::from(Span::raw(format!("Plan: {name}{counts}")).bold().cyan()));
        for t in d.todos_open.iter().take(8) {
            out.push(Line::from(format!("  ☐ {t}")));
        }
    }
    if detail.is_none() {
        out.push(Line::from(""));
        out.push(Line::from("reading transcript…").dark_gray());
    }
    out
}

/// " 3/7 rows " on the body's bottom border when the view scrolls.
fn draw_more(f: &mut Frame, area: Rect, shown: usize, total: usize) {
    let more = format!(" {}/{total} rows ", shown.min(total));
    let r = Rect::new(
        area.x + area.width.saturating_sub(more.len() as u16 + 1),
        area.y + area.height,
        more.len() as u16,
        1,
    );
    if r.y < f.area().height {
        f.render_widget(Paragraph::new(more).dark_gray(), r);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_card(
    f: &mut Frame,
    rect: Rect,
    index: usize,
    agent: &Agent,
    stats: Option<&SessionStats>,
    state: &State,
    ui: &UiState,
    now: DateTime<Utc>,
) {
    let stale = state.stale_for(agent, now);
    let color = if stale.is_some() { Color::DarkGray } else { status_color(&agent.status) };
    let offline = agent.status == Status::Offline;
    let selected = index == ui.selected;
    let blink_off = matches!(agent.status, Status::Blocked(_)) && (ui.tick / 5) % 2 == 1;

    let dot = if blink_off { "○" } else { "●" };
    let mark = if ui.marked.contains(&agent.session_id) { "◆ " } else { "" };
    let key = if index < 9 { format!("{mark}{} ", index + 1) } else { mark.to_string() };
    let pane = agent.mux.label().map(|p| format!("[{p}] ")).unwrap_or_default();
    let branch = stats.and_then(|s| s.git_branch.as_deref()).map(|b| format!(" ({b})")).unwrap_or_default();
    let title_text =
        truncate(&format!("{key}{pane}{}{branch}", state.display_name(agent)), rect.width.saturating_sub(6) as usize);
    let title = Line::from(vec![
        Span::raw(" "),
        Span::styled(dot, Style::new().fg(color)),
        Span::raw(format!(" {title_text} ")),
    ]);

    let mut border = Style::new().fg(if offline { Color::DarkGray } else { color });
    if selected {
        border = border.add_modifier(Modifier::BOLD);
    }
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_type(if selected { BorderType::Thick } else { BorderType::Rounded })
        .border_style(border)
        .title(title);
    let cwd = agent.cwd.as_deref().or(stats.and_then(|s| s.cwd.as_deref()));
    if let Some(pr) = pr_for(ui, cwd, stats.and_then(|s| s.git_branch.as_deref())) {
        block = block.title_bottom(Line::from(Span::styled(format!(" {} ", pr.badge()), pr_style(pr))).right_aligned());
    }
    if let Some(c) = ui.conflicts.get(&agent.session_id) {
        block = block.title_bottom(Line::from(Span::styled(format!(" ⚠ {c} "), Style::new().fg(Color::Red).bold())));
    }
    let inner_w = block.inner(rect).width as usize;

    let label = |s: &str| Span::raw(format!("{s:<8}: ")).dark_gray();
    let mut status_text = agent.status.label();
    if let Some(quiet) = stale {
        status_text = format!("{status_text} · quiet {}", fmt_ago(now - chrono::Duration::seconds(quiet), now));
    } else if matches!(agent.status, Status::Thinking | Status::Tool(..) | Status::Compacting) {
        status_text = format!("{} {status_text}", SPINNER[ui.tick as usize % SPINNER.len()]);
    }
    if agent.subagents > 0 {
        status_text = format!("{status_text} ⤷{}", agent.subagents);
    }
    if agent.looping() {
        status_text = format!("{status_text} · loop ×{}", agent.repeats);
    }
    if state.pending.contains_key(&agent.session_id) {
        status_text = format!("{status_text} · [a] answer");
    }
    if let Status::Waiting(_) = agent.status
        && let Some(t) = agent.bg_tasks.first()
    {
        status_text = format!("{status_text}: {}", t.label());
    }
    let since = format!(" · {}", fmt_ago(agent.status_since, now));
    let status_w = inner_w.saturating_sub(10 + since.chars().count());
    let mut status_style = Style::new().fg(color);
    if matches!(agent.status, Status::Blocked(_)) {
        status_style = status_style.bold();
    }

    let model = model_badges(agent, stats);
    let (ctx_line, cost_line) = match stats {
        Some(s) => {
            let limit = state.context_limit_for(s);
            let frac = s.context as f64 / limit as f64;
            let mut ctx = Line::from(vec![
                label("Context"),
                Span::styled(bar(frac, 10), Style::new().fg(level_color(frac))),
                Span::raw(format!(" {:.0}% ({})", frac * 100.0, fmt_tokens(s.context))),
            ]);
            if frac >= crate::state::CONTEXT_WARN {
                ctx.push_span(Span::styled(" · /compact or fork", Style::new().fg(Color::Yellow)));
            }
            let mut cost = vec![
                label("Cost"),
                Span::raw(format!("${:.2}", s.cost)).bold(),
                Span::raw(format!("  •  Turns: {}", s.turns)),
            ];
            let in_flight =
                matches!(agent.status, Status::Thinking | Status::Tool(..) | Status::Compacting | Status::Blocked(_));
            match (in_flight, agent.turn_started, s.last_activity) {
                (true, Some(t), _) => cost.push(Span::raw(format!("  •  turn {}", fmt_ago(t, now))).dark_gray()),
                (_, _, Some(t)) => cost.push(Span::raw(format!("  •  {} ago", fmt_ago(t, now))).dark_gray()),
                _ => {}
            }
            (ctx, Line::from(cost))
        }
        None => (
            Line::from(vec![label("Context"), Span::raw("—").dark_gray()]),
            Line::from(vec![label("Cost"), Span::raw("—").dark_gray()]),
        ),
    };

    let task = state.task_label(agent).unwrap_or_else(|| "—".into());
    let lines = vec![
        Line::from(vec![label("Task"), Span::raw(truncate(&task, inner_w.saturating_sub(10)))]),
        Line::from(vec![
            label("Status"),
            Span::styled(truncate(&status_text, status_w), status_style),
            Span::raw(since).dark_gray(),
        ]),
        Line::from(vec![label("Model"), Span::raw(truncate(&model, inner_w.saturating_sub(10)))]),
        ctx_line,
        cost_line,
        Line::from(vec![
            label("Procs"),
            Span::raw(truncate(&proc_badge(ui, agent).unwrap_or_else(|| "—".into()), inner_w.saturating_sub(10)))
                .dark_gray(),
        ]),
    ];
    let mut p = Paragraph::new(lines).block(block);
    if offline {
        p = p.dark_gray();
    }
    f.render_widget(p, rect);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(fmt_tokens(950), "950");
        assert_eq!(fmt_tokens(136_400), "136k");
        assert_eq!(fmt_tokens(1_400_000), "1.4M");
        assert_eq!(bar(0.68, 10), "[███████░░░]");
        assert_eq!(bar(1.7, 4), "[████]");
        assert_eq!(fmt_bytes(512), "512B");
        assert_eq!(fmt_bytes(412 * 1024 * 1024), "412M");
        assert_eq!(fmt_bytes(18_200_000_000), "17.0G");
    }

    #[test]
    fn system_panel_renders_and_hides_when_short() {
        let state = State::new(pricing::PriceTable::load(), false, None);
        let mut ui = UiState { show_sys: true, ..Default::default() };
        ui.push_sys(Snapshot { cpu: 34.0, cores: 10, mem_used: 18 << 30, mem_total: 32 << 30, ..Default::default() });
        let screen = |w, h, ui: &mut UiState| {
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            t.draw(|f| draw(f, &state, ui)).unwrap();
            format!("{:?}", t.backend().buffer())
        };
        let tall = screen(140, 30, &mut ui);
        assert!(tall.contains("SYSTEM") && tall.contains("34% (10c)") && tall.contains("18.0G/32.0G"), "{tall}");
        assert!(!screen(140, 12, &mut ui).contains("SYSTEM"));
        screen(20, 5, &mut ui); // no panic when tiny

        ui.show_help = true;
        ui.no_color = true;
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        t.draw(|f| draw(f, &state, &mut ui)).unwrap();
        let buf = t.backend().buffer();
        assert!(format!("{buf:?}").contains("KEYS"));
        assert!(buf.content.iter().all(|c| c.fg == Color::Reset && c.bg == Color::Reset));
    }

    #[test]
    fn footer_fits_width() {
        for w in [10u16, 40, 80, 200] {
            let line = footer_help(w);
            assert!(line.width() <= w as usize || line.spans.len() == 1, "{w}: {line}");
            assert!(line.to_string().ends_with("[?] help"));
        }
        assert!(footer_help(300).to_string().contains("[q] quit"));
        assert!(!footer_help(40).to_string().contains("[q] quit"));
    }

    #[test]
    fn peek_shows_newest_lines_and_reply_box() {
        let text: String = (1..=100).map(|i| format!("line {i}\n")).collect();
        let peek = Peek { name: "app".into(), pane: "w1:p2".into(), at: None, pending: false, text: Some(Ok(text)) };
        let reply = Reply { name: "app".into(), pane: "w1:p2".into(), text: "yes, go".into(), broadcast: false };
        let mut ui = UiState { peek: Some(peek), reply: Some(reply), ..Default::default() };
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 30)).unwrap();
        t.draw(|f| draw(f, &State::new(Default::default(), false, None), &mut ui)).unwrap();
        let screen = format!("{:?}", t.backend().buffer());
        assert!(screen.contains("PEEK app · w1:p2") && screen.contains("line 100"), "{screen}");
        assert!(!screen.contains("line 50 "), "{screen}");
        assert!(screen.contains("REPLY to app") && screen.contains("yes, go▏"), "{screen}");
    }

    #[test]
    fn broadcast_reaches_only_marked_resting_herdr_agents() {
        let mut state = State::new(pricing::PriceTable::default(), false, None);
        let ev = |sid: &str, name: &str, pane: Option<&str>| {
            serde_json::from_value::<crate::hooks::HookEvent>(serde_json::json!({
                "session_id": sid, "hook_event_name": name, "cwd": format!("/src/{sid}"),
                "multiplexer": {"herdr_pane": pane},
            }))
            .unwrap()
        };
        state.apply_hook(ev("idle", "Stop", Some("w1:p1")));
        state.apply_hook(ev("busy", "UserPromptSubmit", Some("w1:p2")));
        state.apply_hook(ev("other", "Stop", Some("w1:p3")));
        let marked = ["idle", "busy"].map(String::from).into();
        let (send, skip) = broadcast_targets(&state, &marked);
        assert_eq!(send, vec![("idle".to_string(), "w1:p1".to_string())]);
        assert_eq!(skip, vec!["busy (thinking…)".to_string()]);
    }

    #[test]
    fn inbox_lists_quiet_sessions_with_detail() {
        let mut state = State::new(pricing::PriceTable::default(), false, None);
        let hook = |sid: &str, name: &str, hours_ago: i64, extra: serde_json::Value| {
            let ts = (Utc::now() - chrono::Duration::hours(hours_ago)).timestamp_millis() as f64 / 1000.0;
            let mut v = serde_json::json!({"session_id": sid, "hook_event_name": name, "timestamp": ts,
                "cwd": "/nonexistent/app/.claude/worktrees/fix-auth"});
            v.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            serde_json::from_value(v).unwrap()
        };
        state.apply_hook(hook(
            "old",
            "Stop",
            50,
            serde_json::json!({"last_assistant_message": "Tests pass; PR next."}),
        ));
        state.apply_hook(hook("old", "SessionEnd", 50, serde_json::json!({})));
        state.apply_hook(hook("fresh", "Stop", 0, serde_json::json!({})));

        let mut ui = UiState { inbox: true, ..Default::default() };
        ui.details.insert(
            "old".into(),
            Probe {
                at: Instant::now(),
                value: Some(Detail {
                    title: Some("Fix auth guard".into()),
                    todos_open: vec!["add test".into()],
                    plan: Some("/p.md".into()),
                    ..Default::default()
                }),
            },
        );
        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 30)).unwrap();
        t.draw(|f| draw(f, &state, &mut ui)).unwrap();
        let screen = format!("{:?}", t.backend().buffer());
        assert!(screen.contains("INBOX (1)"), "{screen}");
        assert!(screen.contains("stale") && screen.contains("Fix auth guard") && screen.contains("app"), "{screen}");
        assert!(
            screen.contains("Tests pass; PR next.") && screen.contains("☐ add test") && screen.contains("resume"),
            "{screen}"
        );
        // the closed, day-old session no longer clutters the cards view
        assert_eq!(state.ordered_agents(false).len(), 1);

        // `/` filter: matches the title case-insensitively, else hides the row
        let now = Utc::now();
        ui.filter = Some("AUTH GUARD".into());
        assert_eq!(shown_rows(&state, &ui, now).len(), 1);
        ui.filter = Some("nope".into());
        assert!(shown_rows(&state, &ui, now).is_empty() && shown_agents(&state, &ui).is_empty());
        ui.filter = None;

        let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(30, 8)).unwrap();
        t.draw(|f| draw(f, &state, &mut ui)).unwrap(); // tiny: no panic
    }

    #[test]
    fn header_shows_plan_limits_or_the_estimate() {
        use crate::limits::Window;
        let now = Utc::now();
        let t = now.timestamp();
        let state = State::new(crate::pricing::PriceTable::default(), false, None);
        let header = |limits: Limits| {
            let mut ui = UiState { limits, ..Default::default() };
            let mut t = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 3)).unwrap();
            t.draw(|f| draw_header(f, f.area(), &state, &mut ui, now)).unwrap();
            t.backend().buffer().content().iter().map(|c| c.symbol()).collect::<String>()
        };
        let w = |used_percentage, left: i64| Some(Window { used_percentage, resets_at: t + left, seen_at: t });

        let s = header(Limits { five_hour: w(42.4, 3 * 3600 + 720), seven_day: w(61.0, 52 * 3600) });
        assert!(s.contains("5h: 42% (3h 12m left)") && s.contains("7d: 61% (2d 04h left)"), "{s}");
        // expired: no stale percentage
        let s = header(Limits { five_hour: w(97.0, -5), seven_day: None });
        assert!(s.contains("5h: reset") && !s.contains("97%") && !s.contains("7d"), "{s}");
        assert!(header(Limits::default()).contains("5h window: idle"));
    }

    #[test]
    fn approve_overlay_closes_when_the_request_was_replaced() {
        let ev = |name: &str, cmd: &str| {
            serde_json::from_value::<crate::hooks::HookEvent>(serde_json::json!({"session_id": "s",
                "hook_event_name": name, "tool_name": "Bash", "tool_input": {"command": cmd}}))
            .unwrap()
        };
        let mut st = State::new(Default::default(), false, None);
        let (tx, _rx) = std::sync::mpsc::channel();
        st.hold(ev("PermissionRequest", "ls"), tx.clone());
        let ask = st.agents["s"].ask.clone().unwrap();
        let a = Approve {
            sid: "s".into(),
            name: "app".into(),
            tool: ask.tool,
            lines: input_lines(ask.input.as_ref()),
            truncated: ask.truncated,
        };
        assert!(a.is_current(&st));
        st.hold(ev("PermissionRequest", "rm -rf build"), tx);
        assert!(!a.is_current(&st));
    }
}
