//! Inbox: sessions that went quiet (live but idle, or closed), with the
//! context needed to pick them up again — computed lazily on a worker thread.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::Instant;

use chrono::{DateTime, Utc};

use crate::app::Msg;
use crate::hooks::{Status, truncate};
use crate::paths;
use crate::state::{Agent, State};
use crate::transcripts::{Kind, parse_line};

const HOUR: i64 = 3600;
/// Sessions quiet for less than this stay off the inbox.
pub const MIN_IDLE_SECS: i64 = 2 * HOUR;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// 2–24 h
    Warm,
    /// 1–3 d, or older with a clean worktree
    Stale,
    /// > 3 d with uncommitted changes
    Zombie,
}

impl Tier {
    pub fn label(self) -> &'static str {
        match self {
            Tier::Warm => "warm",
            Tier::Stale => "stale",
            Tier::Zombie => "zombie",
        }
    }
}

pub fn tier(idle_secs: i64, dirty: bool) -> Option<Tier> {
    match idle_secs {
        s if s < MIN_IDLE_SECS => None,
        s if s < 24 * HOUR => Some(Tier::Warm),
        s if s > 72 * HOUR && dirty => Some(Tier::Zombie),
        _ => Some(Tier::Stale),
    }
}

/// Main checkout for a path inside `<repo>/.claude/worktrees/<name>`, else the path itself.
pub fn repo_root(cwd: &str) -> &str {
    cwd.split_once("/.claude/worktrees/").map_or(cwd, |(root, _)| root)
}

fn repo_name(cwd: &str) -> String {
    repo_root(cwd).trim_end_matches('/').rsplit('/').next().unwrap_or(cwd).to_string()
}

pub struct Row<'a> {
    pub agent: &'a Agent,
    pub cwd: Option<String>,
    pub repo: String,
    pub idle_secs: i64,
    pub tier: Tier,
}

/// Inbox rows: every known session quiet for at least 2 h, grouped by repo,
/// most recently active first within a repo.
pub fn rows<'a>(state: &'a State, git: &HashMap<String, Probe<GitInfo>>, now: DateTime<Utc>) -> Vec<Row<'a>> {
    let mut out: Vec<Row> = state
        .agents
        .values()
        .filter_map(|a| {
            let stats = state.stats.get(&a.session_id);
            let last = stats.and_then(|s| s.last_activity).max(Some(a.last_event))?;
            let idle_secs = (now - last).num_seconds();
            let cwd = a.cwd.clone().or_else(|| stats.and_then(|s| s.cwd.clone()));
            let dirty =
                cwd.as_ref().and_then(|c| git.get(c)).and_then(|p| p.value.as_ref()).is_some_and(|g| g.changed > 0);
            // sessions cleared with `c` left the main view: keep them here at once
            let tier = tier(if a.dismissed { idle_secs.max(MIN_IDLE_SECS) } else { idle_secs }, dirty)?;
            let repo = cwd.as_deref().map(repo_name).unwrap_or_else(|| "?".into());
            Some(Row { agent: a, cwd, repo, idle_secs, tier })
        })
        .collect();
    out.sort_by(|a, b| (&a.repo, a.idle_secs, &a.agent.session_id).cmp(&(&b.repo, b.idle_secs, &b.agent.session_id)));
    out
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GitInfo {
    pub branch: Option<String>,
    /// Entries in `git status` (modified, staged, untracked).
    pub changed: usize,
    /// Commits ahead of upstream; `None` without an upstream.
    pub ahead: Option<usize>,
    /// `3 files changed, 42 insertions(+), 8 deletions(-)` against HEAD.
    pub shortstat: Option<String>,
}

/// Parse `git status --porcelain=v2 --branch`.
pub fn parse_status(out: &str) -> GitInfo {
    let mut g = GitInfo::default();
    for line in out.lines() {
        if let Some(h) = line.strip_prefix("# branch.head ") {
            g.branch = (h != "(detached)").then(|| h.to_string());
        } else if let Some(ab) = line.strip_prefix("# branch.ab +") {
            g.ahead = ab.split_whitespace().next().and_then(|n| n.parse().ok());
        } else if !line.starts_with('#') && !line.is_empty() {
            g.changed += 1;
        }
    }
    g
}

fn git(cwd: &Path, args: &[&str]) -> Option<String> {
    let out =
        Command::new("git").arg("-C").arg(cwd).args(args).stdin(Stdio::null()).stderr(Stdio::null()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

/// `None`: directory gone or not a git repo.
pub fn git_info(cwd: &Path) -> Option<GitInfo> {
    let mut g = parse_status(&git(cwd, &["status", "--porcelain=v2", "--branch"])?);
    if g.changed > 0 {
        g.shortstat =
            git(cwd, &["diff", "--shortstat", "HEAD"]).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    }
    Some(g)
}

/// What the transcript says about where the session left off.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Detail {
    pub title: Option<String>,
    pub first_prompt: Option<String>,
    pub last_prompt: Option<String>,
    pub away_summary: Option<String>,
    /// Plan file the session wrote or read last.
    pub plan: Option<PathBuf>,
    pub plan_title: Option<String>,
    pub todos_open: Vec<String>,
    pub todos_done: usize,
    /// LLM summary made earlier with `g`.
    pub card: Option<Card>,
}

/// On-demand LLM summary of a session (`g`), cached on disk per session.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Card {
    pub goal: String,
    pub completed: Vec<String>,
    pub open_items: Vec<String>,
    pub blocker: String,
    pub next_prompt: String,
    /// Unix seconds when made.
    pub at: i64,
    pub cost_usd: f64,
}

const CARD_SCHEMA: &str = r#"{"type":"object","properties":{"goal":{"type":"string"},"completed":{"type":"array","items":{"type":"string"}},"open_items":{"type":"array","items":{"type":"string"}},"blocker":{"type":"string"},"next_prompt":{"type":"string"}},"required":["goal","completed","open_items","blocker","next_prompt"]}"#;

const CARD_PROMPT: &str = "Stdin holds a Claude Code session transcript (oldest first, possibly cut at the start) \
plus the working directory's git state. The user returns to it after days away. Fill in: goal (one sentence: what \
the session set out to do), completed (short items, done), open_items (short items, still left), blocker (what \
stopped progress; empty if nothing), next_prompt (a self-contained prompt to paste into a fresh Claude Code session \
in the same directory to finish the work: state the goal, what is done, what is left, key files). Be concrete and brief.";

fn card_path(sid: &str) -> PathBuf {
    paths::cards_dir().join(format!("{sid}.json"))
}

pub fn load_card(sid: &str) -> Option<Card> {
    serde_json::from_str(&std::fs::read_to_string(card_path(sid)).ok()?).ok()
}

/// User/assistant text of the main thread (no tool calls, results, meta),
/// newest kept when over `max_chars`.
pub fn chat_text(transcript: &Path, max_chars: usize) -> String {
    let Ok(f) = std::fs::File::open(transcript) else { return String::new() };
    let mut msgs: Vec<String> = Vec::new();
    for raw in BufReader::new(f).lines().map_while(Result::ok) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw) else { continue };
        let who = match v["type"].as_str() {
            Some("user") => "USER",
            Some("assistant") => "CLAUDE",
            _ => continue,
        };
        if v["isSidechain"].as_bool() == Some(true) || v["isMeta"].as_bool() == Some(true) {
            continue;
        }
        let content = &v["message"]["content"];
        let text = match content.as_str() {
            Some(s) => s.to_string(),
            None => content
                .as_array()
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
        };
        let text = text.trim();
        if !text.is_empty() && !text.starts_with("<system-reminder>") {
            msgs.push(format!("{who}: {}", truncate(text, 2000)));
        }
    }
    let mut out = Vec::new();
    let mut len = 0;
    for m in msgs.into_iter().rev() {
        len += m.len() + 2;
        if len > max_chars {
            break;
        }
        out.push(m);
    }
    out.reverse();
    out.join("\n\n")
}

/// Ask Claude Haiku for a [`Card`] and cache it. Runs outside any project
/// (cwd = temp dir), without tools, settings (hooks) or a saved session, and
/// with `CLAUDE_CENTRAL_IGNORE` so `cc-report` stays quiet if hooks run anyway.
pub fn make_card(sid: &str, transcript: &Path, context: &str) -> Result<Card, String> {
    let input = format!("{context}\n\n--- transcript ---\n{}", chat_text(transcript, 60_000));
    let mut child = Command::new("claude")
        .args(["-p", "--model", "haiku", "--output-format", "json", "--no-session-persistence"])
        .args(["--setting-sources", "", "--tools", "", "--json-schema", CARD_SCHEMA, CARD_PROMPT])
        .current_dir(std::env::temp_dir())
        .env("CLAUDE_CENTRAL_IGNORE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("claude: {e}"))?;
    {
        use std::io::Write;
        let mut stdin = child.stdin.take().ok_or("claude stdin")?;
        stdin.write_all(input.as_bytes()).map_err(|e| format!("claude stdin: {e}"))?;
    }
    let out = child.wait_with_output().map_err(|e| format!("claude: {e}"))?;
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
    let mut card: Card = match v.get("structured_output") {
        Some(o) if out.status.success() => serde_json::from_value(o.clone()).map_err(|e| format!("card: {e}"))?,
        _ => {
            let err = v["result"].as_str().map(str::to_string);
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(err.unwrap_or_else(|| stderr.lines().next().unwrap_or("claude -p failed").to_string()));
        }
    };
    card.at = Utc::now().timestamp();
    card.cost_usd = v["total_cost_usd"].as_f64().unwrap_or(0.0);
    let _ = std::fs::create_dir_all(paths::cards_dir());
    let _ = std::fs::write(card_path(sid), serde_json::to_string_pretty(&card).unwrap_or_default());
    Ok(card)
}

/// One-line git state for prompts.
pub fn git_line(g: &GitInfo) -> String {
    let mut s = format!("branch {}", g.branch.as_deref().unwrap_or("detached"));
    match (g.changed, &g.shortstat) {
        (0, _) => s.push_str(", clean"),
        (n, Some(st)) => s.push_str(&format!(", {n} uncommitted ({st})")),
        (n, None) => s.push_str(&format!(", {n} uncommitted")),
    }
    if let Some(n @ 1..) = g.ahead {
        s.push_str(&format!(", {n} unpushed commits"));
    }
    s
}

/// Prompt for a fresh session that picks up `sid` (`f`): the LLM card when
/// there is one, else what the transcript and hooks say.
pub fn handoff(sid: &str, d: &Detail, last_reply: Option<&str>, git: Option<&GitInfo>) -> String {
    let mut p = String::from("Continue work from an earlier Claude Code session in this directory");
    if let Some(t) = &d.title {
        p.push_str(&format!(" (\"{t}\")"));
    }
    p.push_str(&format!(". Full history: `claude --resume {sid}`.\n"));
    let mut field = |name: &str, v: Option<&str>| {
        if let Some(v) = v.map(str::trim).filter(|v| !v.is_empty()) {
            p.push_str(&format!("\n{name}:\n{v}\n"));
        }
    };
    let list = |items: &[String]| items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n");
    if let Some(c) = &d.card {
        field("Goal", Some(&c.goal));
        field("Done", Some(&list(&c.completed)));
        field("Left", Some(&list(&c.open_items)));
        field("Blocker", Some(&c.blocker));
        field("Next", Some(&c.next_prompt));
    } else {
        field("Goal (first ask)", d.first_prompt.as_deref());
        field("Last ask", d.last_prompt.as_deref().filter(|l| Some(*l) != d.first_prompt.as_deref()));
        field("Where it stopped (last reply)", last_reply.map(|r| truncate(r, 1500)).as_deref());
        field("Recap", d.away_summary.as_deref());
        if let Some(plan) = &d.plan {
            field(&format!("Open plan items ({})", plan.display()), Some(&list(&d.todos_open)));
        }
    }
    field("Git", git.map(git_line).as_deref());
    p.push_str("\nCheck the current state (git status / diff) first, then continue.");
    p
}

/// `name.md` of the last `.claude/plans/<name>.md` mentioned in `raw`.
pub fn plan_name(raw: &str) -> Option<String> {
    const NEEDLE: &str = ".claude/plans/";
    let mut found = None;
    for (i, _) in raw.match_indices(NEEDLE) {
        let rest = &raw[i + NEEDLE.len()..];
        let name: String =
            rest.chars().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')).collect();
        if name.ends_with(".md") && name.len() > 3 {
            found = Some(name);
        }
    }
    found
}

/// Plan title (first `# ` heading) and checklist items.
pub fn parse_plan(text: &str) -> (Option<String>, Vec<String>, usize) {
    let title = text.lines().find_map(|l| l.strip_prefix("# ")).map(|t| t.trim().to_string());
    let mut open = Vec::new();
    let mut done = 0;
    for l in text.lines().map(str::trim_start) {
        if let Some(item) = l.strip_prefix("- [ ] ") {
            open.push(truncate(item.trim(), 100));
        } else if l.starts_with("- [x] ") || l.starts_with("- [X] ") {
            done += 1;
        }
    }
    (title, open, done)
}

// ponytail: reads the whole transcript (tens of MB for long sessions); fine on a
// worker thread with caching, seek from the end if it ever feels slow.
pub fn detail(transcript: &Path) -> Detail {
    let mut d = Detail::default();
    let Ok(f) = std::fs::File::open(transcript) else { return d };
    for raw in BufReader::new(f).lines().map_while(Result::ok) {
        if raw.contains(".claude/plans/")
            && let Some(name) = plan_name(&raw)
        {
            d.plan = Some(paths::claude_dir().join("plans").join(name));
        }
        let Some((line, _)) = parse_line(&raw, transcript) else { continue };
        if line.sidechain {
            continue;
        }
        match line.kind {
            Kind::Title(t) => d.title = Some(t),
            Kind::UserPrompt(p) => {
                d.first_prompt.get_or_insert_with(|| p.clone());
                d.last_prompt = Some(p);
            }
            Kind::AwaySummary(s) => d.away_summary = Some(s),
            _ => {}
        }
    }
    if let Some(text) = d.plan.as_ref().and_then(|p| std::fs::read_to_string(p).ok()) {
        (d.plan_title, d.todos_open, d.todos_done) = parse_plan(&text);
    }
    d
}

/// Transcript digest plus the cached card.
fn detail_with_card(sid: &str, transcript: &Path) -> Detail {
    Detail { card: load_card(sid), ..detail(transcript) }
}

/// A cached worker result; `at` is when it was requested.
pub struct Probe<T> {
    pub at: Instant,
    pub value: Option<T>,
}

pub enum Req {
    Git(String),
    Detail(String, PathBuf),
    /// Recent output of a herdr pane (`Space` peek).
    Peek(String),
    /// PRs of the repo at this directory.
    Prs(String),
}

/// Worker thread for git probes and transcript scans; results come back as `Msg`s.
pub fn spawn(tx: Sender<Msg>) -> Sender<Req> {
    let (req_tx, req_rx) = mpsc::channel::<Req>();
    std::thread::spawn(move || {
        for req in req_rx {
            let msg = match req {
                Req::Git(cwd) => {
                    let info = git_info(Path::new(&cwd));
                    Msg::Git(cwd, info)
                }
                Req::Detail(sid, path) => {
                    let d = detail_with_card(&sid, &path);
                    Msg::Detail(sid, Box::new(d))
                }
                Req::Peek(pane) => {
                    let text = crate::mux::herdr_read(&pane, 40).map_err(|e| format!("{e:#}"));
                    Msg::Peek(pane, text)
                }
                Req::Prs(root) => {
                    let prs = crate::github::fetch(Path::new(&root));
                    Msg::Prs(root, prs)
                }
            };
            if tx.send(msg).is_err() {
                return;
            }
        }
    });
    req_tx
}

/// `<repo>/.claude/worktrees/<name>` for any path inside it.
pub fn worktree_path(cwd: &str) -> Option<String> {
    // last match: a worktree nested in another resolves to the inner one
    let (root, rest) = cwd.rsplit_once("/.claude/worktrees/")?;
    let name = rest.split('/').next().filter(|n| !n.is_empty())?;
    Some(format!("{root}/.claude/worktrees/{name}"))
}

/// Whether a worktree may be removed without losing work: clean, and every
/// commit either pushed or part of a merged PR (same head commit).
pub fn removable(g: &GitInfo, pr: Option<&crate::github::Pr>, head: Option<&str>) -> Result<(), String> {
    if g.changed > 0 {
        return Err(format!("{} uncommitted change(s)", g.changed));
    }
    if g.ahead == Some(0) {
        return Ok(());
    }
    if pr.is_some_and(|p| p.merged() && head == Some(p.head_oid.as_str())) {
        return Ok(());
    }
    Err(match g.ahead {
        Some(n) => format!("{n} unpushed commit(s)"),
        None => "no upstream and no merged PR at HEAD".into(),
    })
}

/// What `x` would remove for a closed session: `Some(worktree)` after the
/// safety checks, `None` when there is no worktree to remove (only the
/// session entry goes).
pub fn cleanup_target(cwd: Option<&str>, pr: Option<&crate::github::Pr>) -> Result<Option<String>, String> {
    let Some(wt) = cwd.and_then(worktree_path) else { return Ok(None) };
    let path = Path::new(&wt);
    if !path.is_dir() {
        return Ok(None);
    }
    let real = std::fs::canonicalize(path).map_err(|e| format!("{wt}: {e}"))?;
    let list = git(path, &["worktree", "list", "--porcelain"]).ok_or("can't list worktrees")?;
    if let Some(inner) = nested_worktree(&list, &real) {
        return Err(format!("contains another worktree: {inner}"));
    }
    let g = git_info(path).ok_or("can't read git state")?;
    let head = git(path, &["rev-parse", "HEAD"]).map(|h| h.trim().to_string());
    let Err(why) = removable(&g, pr, head.as_deref()) else { return Ok(Some(wt)) };
    if g.changed > 0 {
        return Err(why);
    }
    // the cached list holds only the newest PRs: ask gh for this branch
    let merged = g.branch.as_deref().and_then(|b| crate::github::merged_for(path, b));
    removable(&g, merged.as_ref(), head.as_deref()).map_err(|_| why)?;
    Ok(Some(wt))
}

/// First worktree in `git worktree list --porcelain` output strictly below `dir`.
fn nested_worktree(porcelain: &str, dir: &Path) -> Option<String> {
    porcelain
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .find(|p| Path::new(p).starts_with(dir) && Path::new(p) != dir)
        .map(str::to_string)
}

/// `git worktree remove` (never forced: git refuses dirty trees too).
pub fn remove_worktree(wt: &str) -> Result<(), String> {
    let out = Command::new("git")
        .args(["-C", repo_root(wt), "worktree", "remove", wt])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("git worktree remove failed").to_string())
    }
}

/// Drop the spooled hook state and LLM card of a session.
pub fn forget_files(sid: &str) {
    let _ = std::fs::remove_file(crate::socket::spool_file(&paths::spool_dir(), sid));
    let _ = std::fs::remove_file(card_path(sid));
}

/// Whether Enter should resume (process gone) rather than focus.
pub fn needs_resume(agent: &Agent) -> bool {
    agent.status == Status::Offline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tiers() {
        assert_eq!(tier(HOUR, true), None);
        assert_eq!(tier(3 * HOUR, true), Some(Tier::Warm));
        assert_eq!(tier(30 * HOUR, true), Some(Tier::Stale));
        assert_eq!(tier(80 * HOUR, false), Some(Tier::Stale));
        assert_eq!(tier(80 * HOUR, true), Some(Tier::Zombie));
    }

    #[test]
    fn repo_roots() {
        assert_eq!(repo_root("/d/app/.claude/worktrees/fix-x"), "/d/app");
        assert_eq!(repo_root("/d/app/sub"), "/d/app/sub");
        assert_eq!(repo_name("/d/app/.claude/worktrees/fix-x"), "app");
    }

    #[test]
    fn porcelain_v2() {
        let out = "# branch.oid abc\n# branch.head feat/x\n# branch.upstream origin/feat/x\n# branch.ab +2 -1\n1 .M N... 100644 100644 100644 a b src/a.rs\n? new.txt\n";
        let g = parse_status(out);
        assert_eq!((g.branch.as_deref(), g.changed, g.ahead), (Some("feat/x"), 2, Some(2)));
        let g = parse_status("# branch.oid abc\n# branch.head (detached)\n");
        assert_eq!((g.branch, g.changed, g.ahead), (None, 0, None));
    }

    #[test]
    fn chat_text_keeps_main_thread_text_newest_first_cut() {
        let dir = std::env::temp_dir().join(format!("ccc-chat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let lines = [
            r#"{"type":"user","message":{"content":"old ask"}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"done A"},{"type":"tool_use","name":"Bash"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"noise"}]}}"#,
            r#"{"type":"user","isMeta":true,"message":{"content":"meta"}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"user","message":{"content":"new ask"}}"#,
        ];
        std::fs::write(&path, lines.join("\n")).unwrap();
        assert_eq!(chat_text(&path, 10_000), "USER: old ask\n\nCLAUDE: done A\n\nUSER: new ask");
        assert_eq!(chat_text(&path, 32), "CLAUDE: done A\n\nUSER: new ask");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn handoff_prefers_card() {
        let mut d = Detail { first_prompt: Some("fix auth".into()), ..Default::default() };
        let git = GitInfo { branch: Some("feat/x".into()), changed: 2, ahead: Some(1), shortstat: None };
        let p = handoff("abc", &d, Some("tests pass"), Some(&git));
        assert!(p.contains("claude --resume abc") && p.contains("fix auth") && p.contains("tests pass"));
        assert!(p.contains("branch feat/x, 2 uncommitted, 1 unpushed commits"));
        d.card = Some(Card { goal: "G".into(), open_items: vec!["left".into()], ..Default::default() });
        let p = handoff("abc", &d, Some("tests pass"), None);
        assert!(p.contains("Goal:\nG") && p.contains("- left") && !p.contains("tests pass") && !p.contains("Blocker"));
    }

    #[test]
    fn cleanup_guard() {
        assert_eq!(worktree_path("/d/app/.claude/worktrees/fix/src").as_deref(), Some("/d/app/.claude/worktrees/fix"));
        assert_eq!(worktree_path("/d/app"), None);
        let clean = GitInfo { changed: 0, ahead: Some(0), ..Default::default() };
        assert!(removable(&clean, None, None).is_ok());
        let dirty = GitInfo { changed: 2, ..clean.clone() };
        assert_eq!(removable(&dirty, None, None).unwrap_err(), "2 uncommitted change(s)");
        let ahead = GitInfo { ahead: Some(3), ..clean.clone() };
        assert!(removable(&ahead, None, None).unwrap_err().contains("3 unpushed"));
        // upstream deleted after merge: fine when the merged PR has our HEAD
        let gone = GitInfo { ahead: None, ..clean };
        let pr = crate::github::Pr {
            number: 1,
            state: "MERGED".into(),
            draft: false,
            review: String::new(),
            ci: crate::github::Ci::None,
            head_oid: "abc".into(),
        };
        assert!(removable(&gone, Some(&pr), Some("abc")).is_ok());
        assert!(removable(&gone, Some(&pr), Some("def")).is_err());
        let open = crate::github::Pr { state: "OPEN".into(), ..pr };
        assert!(removable(&gone, Some(&open), Some("abc")).is_err());
    }

    #[test]
    fn nested_worktrees_resolve_inner_and_block_outer() {
        assert_eq!(
            worktree_path("/d/app/.claude/worktrees/a/.claude/worktrees/b/src").as_deref(),
            Some("/d/app/.claude/worktrees/a/.claude/worktrees/b")
        );
        let list = "worktree /d/app\nHEAD 1\n\nworktree /d/app/.claude/worktrees/a\n\nworktree /d/app/.claude/worktrees/a/.claude/worktrees/b\n\nworktree /d/app/.claude/worktrees/ab\n";
        assert_eq!(
            nested_worktree(list, Path::new("/d/app/.claude/worktrees/a")).as_deref(),
            Some("/d/app/.claude/worktrees/a/.claude/worktrees/b")
        );
        assert_eq!(nested_worktree(list, Path::new("/d/app/.claude/worktrees/ab")), None);
    }

    #[test]
    fn plan_refs_and_checklists() {
        let raw = r#"{"x":"wrote /Users/me/.claude/plans/old.md then /Users/me/.claude/plans/cuddly-wilkinson.md\n"}"#;
        assert_eq!(plan_name(raw).as_deref(), Some("cuddly-wilkinson.md"));
        assert_eq!(plan_name("no plan here"), None);
        let (title, open, done) = parse_plan("# Fix auth\n\n- [x] repro\n  - [ ] patch guard\n- [ ] add test\n");
        assert_eq!(title.as_deref(), Some("Fix auth"));
        assert_eq!(open, vec!["patch guard".to_string(), "add test".to_string()]);
        assert_eq!(done, 1);
    }
}
