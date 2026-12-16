//! Event loop: merges hook events, transcript updates and terminal input.

use std::io;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use crossterm::execute;
use ratatui::DefaultTerminal;
use ratatui::layout::Position;

use crate::github::Pr;
use crate::hooks::HookEvent;
use crate::inbox::{self, Card, Detail, GitInfo, Probe, Req};
use crate::mux::{self, Router};
use crate::pricing::PriceTable;
use crate::prompt::{self, Prompt, Step};
use crate::state::State;
use crate::transcripts::{self, Line};
use crate::ui::{self, Approve, Confirm, Peek, Reply, UiState};
use crate::{paths, sessions, socket, sysmon};

pub enum Msg {
    Hook(Box<HookEvent>),
    /// A `PermissionRequest` whose reporter waits for a decision line.
    Permission(Box<HookEvent>, Sender<String>),
    Transcript(Vec<Line>),
    Sys(Box<sysmon::Snapshot>),
    /// Inbox worker: git state of a working directory.
    Git(String, Option<GitInfo>),
    /// Inbox worker: transcript digest of a session.
    Detail(String, Box<Detail>),
    /// `claude -p` finished an LLM card (or failed).
    Card(String, Result<Box<Card>, String>),
    /// Recent output of a herdr pane, keyed by pane id.
    Peek(String, Result<String, String>),
    /// PRs by head branch for a repo root; `None` when `gh` failed.
    Prs(String, Option<std::collections::HashMap<String, Pr>>),
}

/// PR state per repo is refreshed this often.
const PR_REFRESH: Duration = Duration::from_secs(300);

/// The peek overlay re-reads the pane this often.
const PEEK_REFRESH: Duration = Duration::from_secs(2);

/// Git probes per inbox row are refreshed this often.
const GIT_REFRESH: Duration = Duration::from_secs(60);
/// Transcript digest of the selected live session is refreshed this often
/// (a closed session's transcript doesn't change).
const DETAIL_REFRESH: Duration = Duration::from_secs(30);

pub struct Options {
    pub discover: bool,
    pub context_limit: Option<u64>,
    pub lookback: Duration,
    /// How far back spooled hook state is replayed on startup.
    pub retention: Duration,
    pub attention_first: bool,
    pub router: Router,
    pub notify: crate::notify::Mode,
}

const TICK: Duration = Duration::from_millis(100);
/// How often to probe `~/.claude/sessions` for dead processes (5 s).
const LIVENESS_EVERY_TICKS: u64 = 50;

pub fn run(opts: Options) -> Result<()> {
    // set up all inputs before touching the terminal so errors print cleanly
    let listener = socket::bind(&paths::socket_path())?;
    let (tx, rx) = mpsc::channel();
    socket::spawn(listener, tx.clone());
    transcripts::spawn(paths::projects_dir(), opts.lookback, tx.clone());
    let inbox_tx = inbox::spawn(tx.clone());
    sysmon::spawn(paths::sessions_dir(), tx.clone());

    let mut state = State::new(PriceTable::load(), opts.discover, opts.context_limit);
    for ev in socket::read_spool(&paths::spool_dir(), opts.retention) {
        state.apply_hook(ev);
    }
    if let Some(live) = sessions::live_sessions(&paths::sessions_dir()) {
        state.retire_missing(&live, chrono::Utc::now());
    }
    reap_dead(&mut state);

    let mut ui = UiState {
        attention_first: opts.attention_first,
        show_sys: true,
        no_color: std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()),
        notifier: crate::notify::Notifier::new(opts.notify, &opts.router),
        limits: crate::limits::load(&paths::limits_path()),
        ..Default::default()
    };

    // raw mode + alternate screen + a panic hook that restores both
    let mut terminal = ratatui::try_init()?;
    execute!(io::stdout(), EnableMouseCapture)?;
    let ratatui_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let _ = execute!(io::stdout(), DisableMouseCapture);
        ratatui_hook(info);
    }));

    let result = event_loop(&mut terminal, &mut state, &mut ui, (&tx, &rx), &opts.router, &inbox_tx);

    let _ = execute!(io::stdout(), DisableMouseCapture);
    ratatui::restore();
    let _ = std::fs::remove_file(paths::socket_path());
    result
}

/// Agents whose Claude Code process is gone go OFFLINE.
pub(crate) fn reap_dead(state: &mut State) {
    let now = chrono::Utc::now();
    for sid in sessions::dead_sessions(&paths::sessions_dir()) {
        state.mark_offline(&sid, now);
    }
}

fn event_loop(
    terminal: &mut DefaultTerminal,
    state: &mut State,
    ui: &mut UiState,
    (tx, rx): (&Sender<Msg>, &Receiver<Msg>),
    router: &Router,
    inbox_tx: &Sender<Req>,
) -> Result<()> {
    let mut last_tick = Instant::now();
    loop {
        terminal.draw(|f| ui::draw(f, state, ui))?;

        let timeout = TICK.saturating_sub(last_tick.elapsed());
        if event::poll(timeout)? {
            match event::read()? {
                Event::Key(k) if k.kind == KeyEventKind::Press => {
                    if overlay_key(k, state, ui) {
                        continue;
                    }
                    if ui.inbox
                        && !ui.show_help
                        && let Some(keep) = inbox_key(k, state, ui, router, tx)
                    {
                        if !keep {
                            return Ok(());
                        }
                        request_probes(state, ui, inbox_tx);
                        continue;
                    }
                    if !on_key(k, state, ui, router) {
                        return Ok(());
                    }
                    if ui.inbox {
                        request_probes(state, ui, inbox_tx);
                    }
                }
                Event::Mouse(m) if ui.prompt.is_some() => {
                    let rows = match m.kind {
                        MouseEventKind::ScrollDown => 3,
                        MouseEventKind::ScrollUp => -3,
                        _ => 0,
                    };
                    ui.prompt.iter_mut().for_each(|p| p.scroll_by(rows));
                }
                Event::Mouse(m) => match m.kind {
                    MouseEventKind::Down(MouseButton::Left) => {
                        let hit = ui
                            .hitmap
                            .iter()
                            .find(|(r, _)| r.contains(Position::new(m.column, m.row)))
                            .map(|(_, id)| id.clone());
                        if ui.inbox {
                            let rows = ui::shown_rows(state, ui, chrono::Utc::now());
                            if let Some(i) = hit.and_then(|id| rows.iter().position(|r| r.agent.session_id == id)) {
                                ui.inbox_sel = i;
                                ui.inbox_sel_id = Some(rows[i].agent.session_id.clone());
                            }
                        } else if let Some(id) = hit {
                            if let Some(i) = ui::shown_agents(state, ui).iter().position(|a| a.session_id == id) {
                                select(state, ui, i);
                            }
                            focus(&id, state, ui, router);
                        }
                    }
                    // the view keeps the selection on screen, so the wheel moves the selection
                    MouseEventKind::ScrollDown => {
                        let next = ui.selected + ui.columns.max(1);
                        if next < ui::shown_agents(state, ui).len() {
                            select(state, ui, next);
                        }
                    }
                    MouseEventKind::ScrollUp => select(state, ui, ui.selected.saturating_sub(ui.columns.max(1))),
                    _ => {}
                },
                _ => {}
            }
        }

        while let Ok(msg) = rx.try_recv() {
            match msg {
                Msg::Hook(ev) => state.apply_hook(*ev),
                Msg::Permission(ev, reply) => state.hold(*ev, reply),
                Msg::Transcript(lines) => state.apply_lines(lines),
                Msg::Sys(snap) => ui.push_sys(*snap),
                Msg::Git(cwd, value) => {
                    ui.git_pending.remove(&cwd);
                    ui.git.insert(cwd, Probe { at: Instant::now(), value });
                }
                Msg::Detail(sid, d) => {
                    ui.details.insert(sid, Probe { at: Instant::now(), value: Some(*d) });
                }
                Msg::Prs(root, prs) => {
                    ui.prs.insert(root, Probe { at: Instant::now(), value: prs });
                }
                Msg::Peek(pane, text) => {
                    if let Some(p) = ui.peek.as_mut().filter(|p| p.pane == pane) {
                        p.text = Some(text);
                        p.pending = false;
                    }
                }
                Msg::Card(sid, res) => {
                    ui.card_pending.remove(&sid);
                    match res {
                        Ok(card) => {
                            flash(ui, format!("card ready (${:.3})", card.cost_usd), false);
                            if let Some(d) = ui.details.get_mut(&sid).and_then(|p| p.value.as_mut()) {
                                d.card = Some(*card);
                            }
                        }
                        Err(e) => flash(ui, format!("card failed: {e}"), true),
                    }
                }
            }
        }

        if let Some(a) = ui.approve.take_if(|a| !a.is_current(state)) {
            flash(ui, format!("{}: answered or cancelled in its pane", a.name), false);
        }
        if let Some(p) = ui.prompt.take_if(|p| !p.is_current(state)) {
            flash(ui, format!("{}: answered or cancelled in its pane", p.name), false);
        }

        if let Some(p) = ui.peek.as_mut()
            && !p.pending
            && p.at.is_none_or(|t| t.elapsed() >= PEEK_REFRESH)
        {
            p.at = Some(Instant::now());
            p.pending = true;
            let _ = inbox_tx.send(Req::Peek(p.pane.clone()));
        }

        if last_tick.elapsed() >= TICK {
            ui.tick += 1;
            last_tick = Instant::now();
            if ui.tick.is_multiple_of(LIVENESS_EVERY_TICKS) {
                reap_dead(state);
            }
            if ui.inbox && ui.tick.is_multiple_of(10) {
                request_probes(state, ui, inbox_tx);
            }
            if ui.tick.is_multiple_of(10) {
                request_prs(state, ui, inbox_tx);
                let now = chrono::Utc::now();
                ui.conflicts = state.conflict_labels(now);
                ui.notifier.check(state, &ui.conflicts, now);
                ui.limits = crate::limits::load(&paths::limits_path());
                ui.notifier.check_limits(&ui.limits, now);
            }
        }
    }
}

fn due<T>(p: Option<&Probe<T>>, every: Duration) -> bool {
    p.is_none_or(|p| p.at.elapsed() >= every)
}

/// Ask the inbox worker for git state of every row and the selected row's
/// transcript digest, unless a recent answer (or request) exists.
fn request_probes(state: &State, ui: &mut UiState, tx: &Sender<Req>) {
    let now = Instant::now();
    let rows = ui::shown_rows(state, ui, chrono::Utc::now());
    let cwds: Vec<String> = rows.iter().filter_map(|r| r.cwd.clone()).collect();
    let selected = rows.get(ui.inbox_sel).and_then(|r| {
        let path = transcript_of(state, r.agent)?;
        let every = if inbox::needs_resume(r.agent) { Duration::MAX } else { DETAIL_REFRESH };
        Some((r.agent.session_id.clone(), path, every))
    });
    drop(rows);
    for cwd in cwds {
        // pending in its own set: a `None` probe means "not a git checkout", not "asked"
        if due(ui.git.get(&cwd), GIT_REFRESH) && ui.git_pending.insert(cwd.clone()) {
            let _ = tx.send(Req::Git(cwd));
        }
    }
    if let Some((sid, path, every)) = selected
        && due(ui.details.get(&sid), every)
    {
        ui.details.entry(sid.clone()).or_insert(Probe { at: now, value: None }).at = now;
        let _ = tx.send(Req::Detail(sid, path));
    }
}

/// Ask for PRs of every repo an agent works in, every [`PR_REFRESH`].
fn request_prs(state: &State, ui: &mut UiState, tx: &Sender<Req>) {
    let now = Instant::now();
    for a in state.agents.values() {
        let Some(cwd) = a.cwd.as_deref().or(state.stats.get(&a.session_id).and_then(|s| s.cwd.as_deref())) else {
            continue;
        };
        let root = inbox::repo_root(cwd).to_string();
        if due(ui.prs.get(&root), PR_REFRESH) {
            ui.prs.entry(root.clone()).or_insert(Probe { at: now, value: None }).at = now;
            let _ = tx.send(Req::Prs(root));
        }
    }
}

/// Peek, reply and confirm overlays take keys first. Returns whether the key was used.
fn overlay_key(k: KeyEvent, state: &mut State, ui: &mut UiState) -> bool {
    if ui.filtering {
        let f = ui.filter.get_or_insert_default();
        match k.code {
            KeyCode::Esc => {
                ui.filter = None;
                ui.filtering = false;
            }
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                ui.filter = None;
                ui.filtering = false;
            }
            KeyCode::Enter => {
                ui.filtering = false;
                if f.is_empty() {
                    ui.filter = None;
                }
            }
            KeyCode::Backspace => {
                f.pop();
            }
            KeyCode::Char(c) => f.push(c),
            _ => {}
        }
        clamp_selection(state, ui);
        return true;
    }
    if let Some(a) = ui.approve.take() {
        let answer = match k.code {
            KeyCode::Char('y') if a.can_allow(crossterm::terminal::size().map_or(0, |(_, h)| h)) => Some(true),
            KeyCode::Char('n') => Some(false),
            _ => None,
        };
        if let Some(allow) = answer {
            if state.decide(&a.sid, allow) {
                flash(ui, format!("{}: {}", a.name, if allow { "allowed" } else { "denied" }), false);
            } else {
                flash(ui, format!("{}: already answered", a.name), true);
            }
        }
        return true;
    }
    if let Some(p) = ui.prompt.as_mut() {
        match p.key(k) {
            Step::Stay => {}
            Step::Close => ui.prompt = None,
            Step::Send(decision, done) => {
                let p = ui.prompt.take().expect("checked above");
                if state.answer(&p.sid, &decision) {
                    flash(ui, format!("{}: {done}", p.name), false);
                } else {
                    flash(ui, format!("{}: already answered", p.name), true);
                }
            }
        }
        return true;
    }
    if let Some(c) = ui.confirm.take() {
        if k.code == KeyCode::Char('y') {
            let removed = match &c.worktree {
                Some(wt) => inbox::remove_worktree(wt).map(|()| format!("removed {wt}")),
                None => Ok("forgot session".into()),
            };
            match removed {
                Ok(m) => {
                    inbox::forget_files(&c.sid);
                    state.forget(&c.sid);
                    flash(ui, format!("{}: {m}", c.name), false);
                }
                Err(e) => flash(ui, format!("{}: {e}", c.name), true),
            }
        } else {
            flash(ui, "clean-up cancelled".into(), false);
        }
        return true;
    }
    if let Some(r) = ui.reply.as_mut() {
        match k.code {
            KeyCode::Esc => ui.reply = None,
            KeyCode::Backspace => {
                r.text.pop();
            }
            KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => ui.reply = None,
            KeyCode::Char(c) => r.text.push(c),
            KeyCode::Enter => {
                let r = ui.reply.take().expect("checked above");
                if r.text.trim().is_empty() {
                    return true;
                }
                if r.broadcast {
                    broadcast(state, ui, &r.text);
                    return true;
                }
                match mux::herdr_prompt(&r.pane, &r.text) {
                    Ok(()) => {
                        flash(ui, format!("sent to {}", r.name), false);
                        // show the agent picking it up
                        if let Some(p) = ui.peek.as_mut() {
                            p.at = None;
                        }
                    }
                    Err(e) => flash(ui, format!("{e:#}"), true),
                }
            }
            _ => {}
        }
        return true;
    }
    if k.code == KeyCode::Char('/') && !ui.show_help {
        ui.peek = None;
        ui.filtering = true;
        return true;
    }
    let Some(p) = &ui.peek else { return false };
    match k.code {
        KeyCode::Char('p') => {
            ui.reply = Some(Reply { name: p.name.clone(), pane: p.pane.clone(), text: String::new(), broadcast: false })
        }
        KeyCode::Char(' ') | KeyCode::Esc => ui.peek = None,
        // anything else closes the peek and does its usual thing
        _ => {
            ui.peek = None;
            return false;
        }
    }
    true
}

/// The highlighted agent of the current view.
fn selected_agent<'a>(state: &'a State, ui: &UiState) -> Option<&'a crate::state::Agent> {
    if ui.inbox {
        ui::shown_rows(state, ui, chrono::Utc::now()).get(ui.inbox_sel).map(|r| r.agent)
    } else {
        ui::shown_agents(state, ui).get(ui.selected).copied()
    }
}

/// herdr pane of a running agent, or why there is none.
fn live_pane(a: &crate::state::Agent) -> Result<String, &'static str> {
    if inbox::needs_resume(a) {
        return Err("session is closed — Enter resumes it");
    }
    a.mux.herdr_pane.clone().ok_or("not running in a herdr pane")
}

fn transcript_of(state: &State, a: &crate::state::Agent) -> Option<std::path::PathBuf> {
    a.transcript_path.clone().or_else(|| state.stats.get(&a.session_id).and_then(|s| s.transcript_path.clone()))
}

/// Keys that behave differently in the inbox. `None`: fall through to the
/// normal handler; `Some(false)`: quit.
fn inbox_key(k: KeyEvent, state: &State, ui: &mut UiState, router: &Router, tx: &Sender<Msg>) -> Option<bool> {
    let rows = ui::shown_rows(state, ui, chrono::Utc::now());
    let n = rows.len();
    match k.code {
        KeyCode::Down | KeyCode::Char('j') | KeyCode::Tab => ui.inbox_sel = (ui.inbox_sel + 1).min(n.saturating_sub(1)),
        KeyCode::Up | KeyCode::Char('k') | KeyCode::BackTab => ui.inbox_sel = ui.inbox_sel.saturating_sub(1),
        KeyCode::PageDown => ui.inbox_sel = (ui.inbox_sel + ui.visible_rows.max(1)).min(n.saturating_sub(1)),
        KeyCode::PageUp => ui.inbox_sel = ui.inbox_sel.saturating_sub(ui.visible_rows.max(1)),
        KeyCode::Enter => {
            let row = rows.get(ui.inbox_sel)?;
            let (sid, name) = (row.agent.session_id.clone(), state.display_name(row.agent));
            if !inbox::needs_resume(row.agent) {
                drop(rows);
                focus(&sid, state, ui, router);
                return Some(true);
            }
            let Some(cwd) = row.cwd.clone() else {
                flash(ui, format!("{name}: no working directory known"), true);
                return Some(true);
            };
            drop(rows);
            match mux::herdr_resume(&cwd, &sid, &name) {
                Ok(m) => flash(ui, format!("{name}: {m}"), false),
                Err(e) => {
                    let cmd = format!("cd '{}' && claude --resume {sid}", cwd.replace('\'', r"'\''"));
                    let copied = if mux::copy(&cmd).is_ok() { " — resume command copied" } else { "" };
                    flash(ui, format!("{e:#}{copied}"), true);
                }
            }
        }
        KeyCode::Char('g') => {
            let row = rows.get(ui.inbox_sel)?;
            let sid = row.agent.session_id.clone();
            let Some(path) = transcript_of(state, row.agent) else {
                flash(ui, "no transcript known for this session".into(), true);
                return Some(true);
            };
            if !ui.card_pending.insert(sid.clone()) {
                return Some(true);
            }
            let git = row.cwd.as_ref().and_then(|c| ui.git.get(c)).and_then(|p| p.value.as_ref());
            let context = format!(
                "Directory: {}\nGit: {}",
                row.cwd.as_deref().unwrap_or("?"),
                git.map(inbox::git_line).unwrap_or_else(|| "unknown".into())
            );
            flash(ui, format!("summarizing {} with haiku…", state.display_name(row.agent)), false);
            let tx = tx.clone();
            std::thread::spawn(move || {
                let res = inbox::make_card(&sid, &path, &context).map(Box::new);
                let _ = tx.send(Msg::Card(sid, res));
            });
        }
        KeyCode::Char('x') => {
            let row = rows.get(ui.inbox_sel)?;
            let (sid, name) = (row.agent.session_id.clone(), state.display_name(row.agent));
            if !inbox::needs_resume(row.agent) {
                flash(ui, format!("{name} is still running — close it first"), true);
                return Some(true);
            }
            let wt = row.cwd.as_deref().and_then(inbox::worktree_path);
            if let Some(wt) = &wt
                && let Some(live) = state.agents.values().find(|a| {
                    !inbox::needs_resume(a)
                        && a.cwd.as_deref().is_some_and(|c| c == wt || c.starts_with(&format!("{wt}/")))
                })
            {
                flash(ui, format!("{} is still running in {wt}", state.display_name(live)), true);
                return Some(true);
            }
            let branch = row
                .cwd
                .as_ref()
                .and_then(|c| ui.git.get(c))
                .and_then(|p| p.value.as_ref())
                .and_then(|g| g.branch.clone())
                .or_else(|| state.stats.get(&sid).and_then(|s| s.git_branch.clone()));
            let pr = ui::pr_for(ui, row.cwd.as_deref(), branch.as_deref());
            match inbox::cleanup_target(row.cwd.as_deref(), pr) {
                Ok(worktree) => ui.confirm = Some(Confirm { sid, name, worktree }),
                Err(why) => flash(ui, format!("{name}: keeping worktree — {why}"), true),
            }
        }
        KeyCode::Char('f') => {
            let row = rows.get(ui.inbox_sel)?;
            let (sid, name) = (row.agent.session_id.clone(), state.display_name(row.agent));
            let Some(d) = ui.details.get(&sid).and_then(|p| p.value.as_ref()) else {
                flash(ui, "still reading the transcript — try again in a moment".into(), true);
                return Some(true);
            };
            let git = row.cwd.as_ref().and_then(|c| ui.git.get(c)).and_then(|p| p.value.as_ref());
            let prompt = inbox::handoff(&sid, d, row.agent.last_assistant.as_deref(), git);
            let Some(cwd) = row.cwd.clone() else {
                flash(ui, format!("{name}: no working directory known"), true);
                return Some(true);
            };
            drop(rows);
            match mux::herdr_fork(&cwd, &name, &prompt) {
                Ok(m) => flash(ui, format!("{name}: {m}"), false),
                Err(e) => {
                    let copied = if mux::copy(&prompt).is_ok() { " — handoff prompt copied" } else { "" };
                    flash(ui, format!("{e:#}{copied}"), true);
                }
            }
        }
        // these keys mean something else on the cards view
        KeyCode::Char('h' | 'l' | 'c' | '1'..='9') | KeyCode::Left | KeyCode::Right => {}
        _ => return None,
    }
    let rows = ui::shown_rows(state, ui, chrono::Utc::now());
    ui.inbox_sel_id = rows.get(ui.inbox_sel).map(|r| r.agent.session_id.clone());
    Some(true)
}

/// Returns `false` to quit.
fn on_key(k: KeyEvent, state: &mut State, ui: &mut UiState, router: &Router) -> bool {
    let before = ui.selected;
    let keep = handle_key(k, state, ui, router);
    if ui.selected != before {
        select(state, ui, ui.selected);
    }
    keep
}

/// Send `text` to every marked agent that can take it, then clear the marks.
// ponytail: sequential herdr calls on the UI thread (~50 ms each), a worker if it ever feels slow
fn broadcast(state: &State, ui: &mut UiState, text: &str) {
    let (targets, mut skipped) = ui::broadcast_targets(state, &ui.marked);
    let mut sent = 0;
    for (name, pane) in &targets {
        match mux::herdr_prompt(pane, text) {
            Ok(()) => sent += 1,
            Err(e) => skipped.push(format!("{name} ({e:#})")),
        }
    }
    ui.marked.clear();
    let mut msg = format!("sent to {sent}/{}", sent + skipped.len());
    if !skipped.is_empty() {
        msg += &format!(" · skipped {}", skipped.join(", "));
    }
    flash(ui, msg, !skipped.is_empty());
}

/// Keep every view's selection inside its (filtered) list.
fn clamp_selection(state: &State, ui: &mut UiState) {
    let last = |n: usize| n.saturating_sub(1);
    let agents = last(ui::shown_agents(state, ui).len());
    let rows = last(ui::shown_rows(state, ui, chrono::Utc::now()).len());
    ui.selected = ui.selected.min(agents);
    ui.inbox_sel = ui.inbox_sel.min(rows);
    ui.scroll = 0;
    select(state, ui, ui.selected);
}

/// Select by index and remember the agent, so reordering doesn't move the highlight.
fn select(state: &State, ui: &mut UiState, i: usize) {
    ui.selected = i;
    ui.selected_id = ui::shown_agents(state, ui).get(i).map(|a| a.session_id.clone());
}

fn handle_key(k: KeyEvent, state: &mut State, ui: &mut UiState, router: &Router) -> bool {
    let n = ui::shown_agents(state, ui).len();
    let cols = ui.columns.max(1);
    if k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL) {
        return false;
    }
    // any key closes the help overlay
    if ui.show_help {
        ui.show_help = false;
        return true;
    }
    match k.code {
        // not Esc: too easy to hit by accident in a dashboard that stays open all day
        KeyCode::Char('q') => return false,
        KeyCode::Char('?') => ui.show_help = true,
        KeyCode::Char(d @ '1'..='9') => {
            let i = d as usize - '1' as usize;
            if let Some(id) = ui::shown_agents(state, ui).get(i).map(|a| a.session_id.clone()) {
                ui.selected = i;
                focus(&id, state, ui, router);
            }
        }
        KeyCode::Enter => {
            if let Some(id) = ui::shown_agents(state, ui).get(ui.selected).map(|a| a.session_id.clone()) {
                focus(&id, state, ui, router);
            }
        }
        KeyCode::Right | KeyCode::Char('l') | KeyCode::Tab => ui.selected = (ui.selected + 1).min(n.saturating_sub(1)),
        KeyCode::Left | KeyCode::Char('h') | KeyCode::BackTab => ui.selected = ui.selected.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => {
            if ui.selected + cols < n {
                ui.selected += cols;
            }
        }
        KeyCode::Up | KeyCode::Char('k') => ui.selected = ui.selected.saturating_sub(cols),
        KeyCode::PageDown => ui.selected = (ui.selected + cols * ui.visible_rows.max(1)).min(n.saturating_sub(1)),
        KeyCode::PageUp => ui.selected = ui.selected.saturating_sub(cols * ui.visible_rows.max(1)),
        KeyCode::Char('c') => {
            let gone = state.clear_offline();
            flash(ui, format!("cleared {} offline agent(s) — still in the inbox [i]", gone.len()), false);
        }
        KeyCode::Char('r') => {
            state.reset_stats();
            flash(ui, "stats reset — counting from new transcript lines".into(), false);
        }
        KeyCode::Char('v') => {
            ui.list_view = !ui.list_view;
            ui.scroll = 0;
            flash(ui, format!("view: {}", if ui.list_view { "list" } else { "cards" }), false);
        }
        KeyCode::Char('m') => ui.show_sys = !ui.show_sys,
        KeyCode::Char('b') => {
            let Some(a) = selected_agent(state, ui) else { return true };
            let (sid, name) = (a.session_id.clone(), state.display_name(a));
            if a.mux.herdr_pane.is_none() || a.status == crate::hooks::Status::Offline {
                flash(ui, format!("{name}: broadcast needs a live herdr pane"), true);
            } else if !ui.marked.remove(&sid) {
                ui.marked.insert(sid);
            }
        }
        KeyCode::Char('P') => {
            if ui.marked.is_empty() {
                flash(ui, "mark agents with b first".into(), true);
            } else {
                let name = format!("{} marked agents", ui.marked.len());
                ui.reply = Some(Reply { name, pane: String::new(), text: String::new(), broadcast: true });
            }
        }
        KeyCode::Char('a') => {
            let Some(a) = selected_agent(state, ui) else { return true };
            let name = state.display_name(a);
            match (&a.ask, state.pending.contains_key(&a.session_id)) {
                (Some(ask), true) if matches!(ask.tool.as_str(), prompt::QUESTION | prompt::PLAN) => {
                    match Prompt::new(a.session_id.clone(), name.clone(), ask) {
                        Some(p) => ui.prompt = Some(p),
                        None => flash(ui, format!("{name}: can't show this here — answer in its pane"), true),
                    }
                }
                (Some(ask), true) => {
                    ui.approve = Some(Approve {
                        sid: a.session_id.clone(),
                        name,
                        tool: ask.tool.clone(),
                        lines: ui::input_lines(ask.input.as_ref()),
                        truncated: ask.truncated,
                    })
                }
                (Some(_), false) => {
                    flash(ui, format!("{name}: request not held (cc-report too old?) — answer in its pane"), true)
                }
                (None, _) => flash(ui, format!("{name}: no permission request"), true),
            }
        }
        KeyCode::Char(c @ (' ' | 'p')) => {
            let Some(a) = selected_agent(state, ui) else { return true };
            let name = state.display_name(a);
            match live_pane(a) {
                Ok(pane) if c == ' ' => ui.peek = Some(Peek { name, pane, at: None, pending: false, text: None }),
                Ok(pane) => ui.reply = Some(Reply { name, pane, text: String::new(), broadcast: false }),
                Err(why) => flash(ui, format!("{name}: {why}"), true),
            }
        }
        KeyCode::Char('i') => {
            ui.inbox = !ui.inbox;
            flash(ui, format!("view: {}", if ui.inbox { "inbox (quiet ≥2h)" } else { "agents" }), false);
        }
        KeyCode::Char('s') => {
            ui.attention_first = !ui.attention_first;
            let mode = if ui.attention_first { "attention first" } else { "first seen" };
            flash(ui, format!("sort: {mode}"), false);
        }
        _ => {}
    }
    true
}

fn focus(id: &str, state: &State, ui: &mut UiState, router: &Router) {
    let Some(agent) = state.agents.get(id) else { return };
    match router.focus(agent) {
        Ok(what) => flash(ui, format!("focused {} ({what})", state.display_name(agent)), false),
        Err(e) => flash(ui, format!("{e:#}"), true),
    }
}

fn flash(ui: &mut UiState, msg: String, err: bool) {
    ui.flash = Some((msg, err, Instant::now()));
}
