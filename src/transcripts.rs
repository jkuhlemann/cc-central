//! Incremental parser for the Claude Code JSONL transcripts in
//! `~/.claude/projects/<encoded-path>/<session-id>.jsonl` (plus subagent
//! transcripts in nested directories).
//!
//! A background thread watches the tree with `notify`, re-reads only the bytes
//! appended since the last read, and ships parsed lines to the UI thread.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant, SystemTime};

use chrono::{DateTime, Utc};
use notify::{RecursiveMode, Watcher};
use serde_json::Value;

use crate::app::Msg;
use crate::hooks::truncate;
use crate::pricing::Usage;

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    /// An API response with token usage.
    Assistant { model: String, usage: Usage },
    /// A prompt typed by the human (not a tool result / meta message): its
    /// first line, truncated.
    UserPrompt(String),
    /// Claude Code's generated session title (`ai-title` line).
    Title(String),
    /// Claude Code injected a `<task-notification>` (background shell or agent
    /// finished) and woke the model — no hook fires for this.
    Wake,
    /// The human pressed Esc — Claude Code fires no Stop hook for this.
    Interrupted,
    /// Claude Code's recap written while the human was away (`system` line,
    /// subtype `away_summary`). Not activity.
    AwaySummary(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub session_id: String,
    pub ts: DateTime<Utc>,
    pub cwd: Option<String>,
    pub git_branch: Option<String>,
    /// Subagent (Task tool) traffic: counts toward cost, not toward the
    /// parent's context window or turn count.
    pub sidechain: bool,
    pub transcript_path: PathBuf,
    pub kind: Kind,
}

fn u(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

fn s(v: &Value, k: &str) -> Option<String> {
    v.get(k).and_then(Value::as_str).map(str::to_string)
}

/// Parse one JSONL line. Returns the line plus its de-duplication key
/// (`message.id:requestId`) for assistant entries — Claude Code writes one
/// line per content block, all carrying the same usage.
pub fn parse_line(raw: &str, path: &Path) -> Option<(Line, Option<String>)> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let ty = v.get("type")?.as_str()?;
    let session_id = s(&v, "sessionId")?;
    if ty == "ai-title" {
        // no timestamp/cwd on these lines; MIN_UTC keeps them out of activity tracking
        let line = Line {
            session_id,
            ts: DateTime::<Utc>::MIN_UTC,
            cwd: None,
            git_branch: None,
            sidechain: false,
            transcript_path: path.to_path_buf(),
            kind: Kind::Title(s(&v, "aiTitle")?),
        };
        return Some((line, None));
    }
    let ts = DateTime::parse_from_rfc3339(v.get("timestamp")?.as_str()?).ok()?.with_timezone(&Utc);
    if ty == "system" {
        if v.get("subtype").and_then(Value::as_str) != Some("away_summary") {
            return None;
        }
        let text = s(&v, "content")?;
        let text = text.trim().trim_end_matches("(disable recaps in /config)").trim().to_string();
        let line = Line {
            session_id,
            ts,
            cwd: s(&v, "cwd"),
            git_branch: None,
            sidechain: v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false),
            transcript_path: path.to_path_buf(),
            kind: Kind::AwaySummary(text),
        };
        return Some((line, None));
    }
    let msg = v.get("message")?;
    let (kind, key) = match ty {
        "assistant" => {
            let model = s(msg, "model").unwrap_or_default();
            if model == "<synthetic>" {
                return None;
            }
            let usage = msg.get("usage")?;
            let cc_total = u(usage, "cache_creation_input_tokens");
            let (cw5, cw1) = match usage.get("cache_creation") {
                Some(cc) if cc.is_object() => {
                    let w1 = u(cc, "ephemeral_1h_input_tokens");
                    (cc_total.saturating_sub(w1), w1)
                }
                _ => (cc_total, 0),
            };
            let usage = Usage {
                input: u(usage, "input_tokens"),
                output: u(usage, "output_tokens"),
                cache_write_5m: cw5,
                cache_write_1h: cw1,
                cache_read: u(usage, "cache_read_input_tokens"),
            };
            let key = s(msg, "id").map(|id| format!("{id}:{}", s(&v, "requestId").unwrap_or_default()));
            (Kind::Assistant { model, usage }, key)
        }
        "user" => {
            if v.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
                || v.get("isCompactSummary").and_then(Value::as_bool).unwrap_or(false)
            {
                return None;
            }
            let content = msg.get("content")?;
            let text = match content {
                Value::String(t) => Some(t.as_str()),
                Value::Array(blocks) => {
                    let ty = |b: &Value| b.get("type").and_then(Value::as_str).map(str::to_string);
                    if blocks.iter().any(|b| ty(b).as_deref() == Some("tool_result")) {
                        None
                    } else {
                        blocks
                            .iter()
                            .find(|b| ty(b).as_deref() == Some("text"))
                            .and_then(|b| b.get("text").and_then(Value::as_str))
                    }
                }
                _ => None,
            }?;
            if text.starts_with("[Request interrupted by user") {
                (Kind::Interrupted, None)
            } else if text.starts_with("<task-notification") {
                (Kind::Wake, None)
            } else if text.starts_with("<command-") || text.starts_with("<local-command") {
                return None;
            } else {
                (Kind::UserPrompt(truncate(text.lines().next().unwrap_or("").trim(), 80)), None)
            }
        }
        _ => return None,
    };
    Some((
        Line {
            session_id,
            ts,
            cwd: s(&v, "cwd"),
            git_branch: s(&v, "gitBranch").filter(|b| !b.is_empty() && b != "HEAD"),
            sidechain: v.get("isSidechain").and_then(Value::as_bool).unwrap_or(false),
            transcript_path: path.to_path_buf(),
            kind,
        },
        key,
    ))
}

/// Tracks read offsets for every transcript and de-duplicates entries.
#[derive(Default)]
pub struct Reader {
    offsets: HashMap<PathBuf, u64>,
    seen: HashSet<String>,
}

impl Reader {
    /// Skip all but the last `keep` bytes of a file not read before. The line
    /// this cuts through doesn't parse and is dropped.
    pub fn start_at_tail(&mut self, path: &Path, keep: u64) {
        if !self.offsets.contains_key(path)
            && let Ok(m) = std::fs::metadata(path)
        {
            self.offsets.insert(path.to_path_buf(), m.len().saturating_sub(keep));
        }
    }

    /// Read everything appended to `path` since the last call.
    pub fn read_new(&mut self, path: &Path) -> Vec<Line> {
        let mut out = Vec::new();
        let Ok(mut f) = File::open(path) else {
            return out;
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        let off = self.offsets.entry(path.to_path_buf()).or_insert(0);
        if len < *off {
            *off = 0; // truncated / rewritten
        }
        if len == *off || f.seek(SeekFrom::Start(*off)).is_err() {
            return out;
        }
        let mut buf = Vec::with_capacity((len - *off) as usize);
        if f.read_to_end(&mut buf).is_err() {
            return out;
        }
        // only consume complete lines; a partially written line is retried
        let Some(last_nl) = buf.iter().rposition(|&b| b == b'\n') else {
            return out;
        };
        *off += last_nl as u64 + 1;
        for raw in buf[..last_nl].split(|&b| b == b'\n') {
            let Ok(raw) = std::str::from_utf8(raw) else { continue };
            if raw.trim().is_empty() {
                continue;
            }
            if let Some((line, key)) = parse_line(raw, path) {
                if let Some(k) = key
                    && !self.seen.insert(k)
                {
                    continue;
                }
                out.push(line);
            }
        }
        out
    }
}

fn is_transcript(p: &Path) -> bool {
    p.extension().is_some_and(|e| e == "jsonl")
}

pub(crate) fn walk(dir: &Path, out: &mut Vec<(PathBuf, SystemTime)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(md) = e.metadata() else { continue };
        if md.is_dir() {
            walk(&p, out);
        } else if is_transcript(&p) {
            out.push((p, md.modified().unwrap_or(SystemTime::UNIX_EPOCH)));
        }
    }
}

/// Spawn the watcher thread. Files modified within `lookback` are parsed on
/// startup; older files are parsed in full the first time they change.
pub fn spawn(root: PathBuf, lookback: Duration, tx: Sender<Msg>) {
    std::thread::Builder::new()
        .name("transcripts".into())
        .spawn(move || run(root, lookback, tx))
        .expect("spawn transcript thread");
}

fn run(root: PathBuf, lookback: Duration, tx: Sender<Msg>) {
    let mut reader = Reader::default();
    let mut mtimes: HashMap<PathBuf, SystemTime> = HashMap::new();
    let cutoff = SystemTime::now() - lookback;

    // wait for ~/.claude/projects to exist (fresh installs)
    while !root.is_dir() {
        std::thread::sleep(Duration::from_secs(5));
    }

    let mut files = Vec::new();
    walk(&root, &mut files);
    files.sort_by_key(|(_, m)| *m);
    let mut batch = Vec::new();
    for (p, m) in files {
        mtimes.insert(p.clone(), m);
        if m >= cutoff {
            batch.extend(reader.read_new(&p));
        }
    }
    if tx.send(Msg::Transcript(batch)).is_err() {
        return;
    }

    let (ntx, nrx) = mpsc::channel();
    let mut watcher = notify::recommended_watcher(ntx).ok();
    if let Some(w) = watcher.as_mut() {
        let _ = w.watch(&root, RecursiveMode::Recursive);
    }

    // notify does the heavy lifting; a slow mtime rescan covers filesystems
    // where inotify events get lost.
    let mut last_rescan = Instant::now();
    loop {
        let mut changed: HashSet<PathBuf> = HashSet::new();
        match nrx.recv_timeout(Duration::from_millis(500)) {
            Ok(Ok(ev)) => changed.extend(ev.paths.into_iter().filter(|p| is_transcript(p))),
            Ok(Err(_)) | Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                // watcher died: fall back to polling
                watcher = None;
                std::thread::sleep(Duration::from_millis(500));
            }
        }
        while let Ok(Ok(ev)) = nrx.try_recv() {
            changed.extend(ev.paths.into_iter().filter(|p| is_transcript(p)));
        }
        let rescan_every = Duration::from_secs(if watcher.is_some() { 15 } else { 2 });
        if last_rescan.elapsed() >= rescan_every {
            last_rescan = Instant::now();
            let mut files = Vec::new();
            walk(&root, &mut files);
            for (p, m) in files {
                if mtimes.get(&p) != Some(&m) {
                    changed.insert(p);
                }
            }
        }
        if changed.is_empty() {
            continue;
        }
        let mut batch = Vec::new();
        for p in changed {
            if let Ok(m) = std::fs::metadata(&p).and_then(|m| m.modified()) {
                mtimes.insert(p.clone(), m);
            }
            batch.extend(reader.read_new(&p));
        }
        if !batch.is_empty() && tx.send(Msg::Transcript(batch)).is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const ASSISTANT: &str = r#"{"type":"assistant","sessionId":"s1","timestamp":"2026-10-27T10:00:00.000Z","cwd":"/src/app","gitBranch":"main","requestId":"r1","message":{"id":"m1","model":"claude-sonnet-4-6","usage":{"input_tokens":1420,"output_tokens":850,"cache_creation_input_tokens":12400,"cache_read_input_tokens":45000,"cache_creation":{"ephemeral_5m_input_tokens":12000,"ephemeral_1h_input_tokens":400}}}}"#;

    #[test]
    fn parses_assistant_usage() {
        let (line, key) = parse_line(ASSISTANT, Path::new("/x.jsonl")).unwrap();
        assert_eq!(key.as_deref(), Some("m1:r1"));
        assert_eq!(line.git_branch.as_deref(), Some("main"));
        match line.kind {
            Kind::Assistant { model, usage } => {
                assert_eq!(model, "claude-sonnet-4-6");
                assert_eq!(usage.cache_write_5m, 12000);
                assert_eq!(usage.cache_write_1h, 400);
                assert_eq!(usage.prompt_tokens(), 1420 + 12400 + 45000);
            }
            _ => panic!(),
        }
    }

    #[test]
    fn away_summary_line() {
        let raw = r#"{"type":"system","subtype":"away_summary","content":"Tests pass. Next: open the PR. (disable recaps in /config)","timestamp":"2026-11-03T08:49:00.945Z","sessionId":"s1","cwd":"/x"}"#;
        let (line, key) = parse_line(raw, Path::new("/t.jsonl")).unwrap();
        assert_eq!(line.kind, Kind::AwaySummary("Tests pass. Next: open the PR.".into()));
        assert!(key.is_none());
        let other = r#"{"type":"system","subtype":"compact_boundary","content":"x","timestamp":"2026-11-03T08:49:00.945Z","sessionId":"s1"}"#;
        assert!(parse_line(other, Path::new("/t.jsonl")).is_none());
    }

    #[test]
    fn user_prompt_vs_tool_result() {
        let p = Path::new("/x.jsonl");
        let prompt = r#"{"type":"user","sessionId":"s1","timestamp":"2026-10-27T10:00:00Z","message":{"role":"user","content":"fix the tests"}}"#;
        let result = r#"{"type":"user","sessionId":"s1","timestamp":"2026-10-27T10:00:00Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","content":"ok"}]}}"#;
        let meta = r#"{"type":"user","isMeta":true,"sessionId":"s1","timestamp":"2026-10-27T10:00:00Z","message":{"role":"user","content":"Caveat"}}"#;
        assert_eq!(parse_line(prompt, p).unwrap().0.kind, Kind::UserPrompt("fix the tests".into()));
        assert!(parse_line(result, p).is_none());
        assert!(parse_line(meta, p).is_none());
        let interrupt = r#"{"type":"user","sessionId":"s1","timestamp":"2026-10-27T10:00:00Z","message":{"role":"user","content":[{"type":"text","text":"[Request interrupted by user for tool use]"}]}}"#;
        assert_eq!(parse_line(interrupt, p).unwrap().0.kind, Kind::Interrupted);
        let title = r#"{"type":"ai-title","aiTitle":"Improving claude-central","sessionId":"s1"}"#;
        let (line, key) = parse_line(title, p).unwrap();
        assert_eq!(line.kind, Kind::Title("Improving claude-central".into()));
        assert!(key.is_none());
        assert_eq!(line.ts, DateTime::<Utc>::MIN_UTC, "title lines must not count as activity");
        let wake = r#"{"type":"user","sessionId":"s1","timestamp":"2026-10-27T10:00:00Z","message":{"role":"user","content":"<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>\n</task-notification>"}}"#;
        assert_eq!(parse_line(wake, p).unwrap().0.kind, Kind::Wake, "must not count as a user turn");
    }

    #[test]
    fn incremental_read_dedupes_and_waits_for_full_lines() {
        let dir = std::env::temp_dir().join(format!("ccc-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s1.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, "{ASSISTANT}").unwrap();
        writeln!(f, "{ASSISTANT}").unwrap(); // same message id → deduped
        write!(f, "{{\"type\":\"assistant\"").unwrap(); // partial line
        f.flush().unwrap();

        let mut r = Reader::default();
        assert_eq!(r.read_new(&path).len(), 1);
        assert_eq!(r.read_new(&path).len(), 0);
        let second = ASSISTANT.replace("\"m1\"", "\"m2\"");
        writeln!(f, ",\"x\":1}}").unwrap(); // completes the garbage line (ignored)
        writeln!(f, "{second}").unwrap();
        f.flush().unwrap();
        assert_eq!(r.read_new(&path).len(), 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
