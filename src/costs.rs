//! Cost history per task, branch, repo and day (`cc-central costs`).
//!
//! One JSON file (`costs.json` in [`paths::data_dir`]) holds every API
//! response seen in the transcripts once, keyed by a hash of
//! `message.id:requestId`, grouped under session, model, branch, repo and task.
//! Day totals and cost are derived when asked, with the current price table.
//! Merging is idempotent, so a transcript can be read any number of times and
//! in any order; the byte offsets only save work. Entries outlive their
//! transcript, which Claude Code deletes after `cleanupPeriodDays`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail};
use chrono::{Days, Local, NaiveDate, TimeZone};
use serde::{Deserialize, Serialize};

use crate::pricing::{PriceTable, Usage};
use crate::transcripts::{self, Kind, Line};
use crate::{github, inbox, paths, tasks, ui};

const VERSION: u32 = 1;

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Ledger {
    version: u32,
    /// Bytes already read per transcript.
    files: BTreeMap<String, u64>,
    sessions: BTreeMap<String, Session>,
    rows: Vec<Row>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Session {
    /// Creation time (ms) of its oldest transcript. A fork copies earlier
    /// responses under its own session id, so the older session owns them.
    born: i64,
    /// Task id in the session title.
    task: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
struct Meta {
    session: String,
    model: String,
    branch: Option<String>,
    repo: String,
    /// Task id in the branch, else in the working directory.
    task: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Row {
    #[serde(flatten)]
    meta: Meta,
    /// Response hash → unix time, input, output, cache write 5m, cache write 1h, cache read.
    msgs: BTreeMap<String, [u64; 6]>,
}

/// FNV-1a: stable across Rust releases, unlike `DefaultHasher`.
fn hash(key: &str) -> String {
    let h = key.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3));
    format!("{h:016x}")
}

fn usage(m: &[u64; 6]) -> Usage {
    Usage { input: m[1], output: m[2], cache_write_5m: m[3], cache_write_1h: m[4], cache_read: m[5] }
}

/// Main checkout of the repo containing `cwd`, following linked worktrees.
/// A directory that is gone or not in a repo stands for itself.
fn repo_of(cwd: &str) -> String {
    let root = inbox::repo_root(cwd);
    for dir in Path::new(root).ancestors() {
        let git = dir.join(".git");
        if git.is_dir() {
            return dir.display().to_string();
        }
        if let Ok(text) = std::fs::read_to_string(&git) {
            let target = dir.join(text.trim().strip_prefix("gitdir:").unwrap_or("").trim());
            let main = target.to_str().and_then(|t| t.split_once("/.git/worktrees/")).map(|(main, _)| main);
            let main = main.map(|m| Path::new(m).canonicalize().unwrap_or_else(|_| m.into()));
            return main.unwrap_or_else(|| dir.into()).display().to_string();
        }
    }
    root.to_string()
}

/// A transcript line with its de-duplication key.
type Keyed = (Line, Option<String>);

/// Usage and title lines appended to `path` after `offset`, and the new offset.
fn read_from(path: &Path, offset: u64) -> std::io::Result<(Vec<Keyed>, u64)> {
    let mut f = File::open(path)?;
    let mut pos = if f.metadata()?.len() < offset { 0 } else { offset };
    f.seek(SeekFrom::Start(pos))?;
    let mut r = BufReader::with_capacity(1 << 20, f);
    let (mut out, mut buf) = (Vec::new(), Vec::new());
    loop {
        buf.clear();
        // a line without its newline is still being written: next time
        if r.read_until(b'\n', &mut buf)? == 0 || buf.last() != Some(&b'\n') {
            return Ok((out, pos));
        }
        pos += buf.len() as u64;
        // most bytes are tool output; only parse lines that can matter
        if let Ok(raw) = std::str::from_utf8(&buf)
            && (raw.contains("\"usage\"") || raw.contains("\"ai-title\""))
            && let Some(parsed) = transcripts::parse_line(raw, path)
        {
            out.push(parsed);
        }
    }
}

impl Ledger {
    fn load(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self { version: VERSION, ..Default::default() });
            }
            Err(e) => return Err(e).with_context(|| path.display().to_string()),
        };
        // never overwrite a history we can't read
        let l: Self = serde_json::from_str(&text)
            .with_context(|| format!("{} is damaged; move it away to rebuild from the transcripts", path.display()))?;
        if l.version != VERSION {
            bail!("{} has version {}, this cc-central reads {VERSION}", path.display(), l.version);
        }
        Ok(l)
    }

    /// Caller holds the lock.
    fn save(&self, path: &Path) -> Result<()> {
        let tmp = path.with_extension("json.tmp");
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&tmp)?;
        f.write_all(&serde_json::to_vec(self)?)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path).with_context(|| path.display().to_string())
    }

    /// Read what was appended to the transcripts under `root`. Returns whether
    /// anything changed.
    fn scan(&mut self, root: &Path) -> bool {
        let mut found = Vec::new();
        transcripts::walk(root, &mut found);
        let mut lines = Vec::new();
        let mut files = BTreeMap::new();
        for (path, mtime) in found {
            let name = path.display().to_string();
            let old = self.files.get(&name).copied();
            let Ok(md) = std::fs::metadata(&path) else { continue };
            if old == Some(md.len()) {
                files.insert(name, md.len());
                continue;
            }
            let Ok((new, offset)) = read_from(&path, old.unwrap_or(0)) else {
                files.extend(old.map(|o| (name, o)));
                continue;
            };
            files.insert(name, offset);
            let born = md.created().unwrap_or(mtime);
            let born = born.duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64);
            // all births first: they decide who owns copied responses below
            for (l, _) in &new {
                let s = self.sessions.entry(l.session_id.clone()).or_insert(Session { born, task: None });
                s.born = s.born.min(born);
            }
            lines.extend(new);
        }
        let changed = files != self.files;
        self.files = files;
        self.merge(lines);
        changed
    }

    fn merge(&mut self, lines: Vec<Keyed>) {
        let mut rows: HashMap<Meta, usize> = self.rows.iter().enumerate().map(|(i, r)| (r.meta.clone(), i)).collect();
        let mut owner: HashMap<String, usize> =
            self.rows.iter().enumerate().flat_map(|(i, r)| r.msgs.keys().map(move |k| (k.clone(), i))).collect();
        let mut repos: HashMap<String, String> = HashMap::new();
        for (line, key) in lines {
            let (model, u) = match line.kind {
                Kind::Title(t) => {
                    if let (Some(id), Some(s)) = (tasks::id_in(&t), self.sessions.get_mut(&line.session_id)) {
                        s.task = Some(id);
                    }
                    continue;
                }
                Kind::Assistant { model, usage } => (model, usage),
                _ => continue,
            };
            let Some(key) = key.map(|k| hash(&k)) else { continue };
            let mut msg = [
                line.ts.timestamp().max(0) as u64,
                u.input,
                u.output,
                u.cache_write_5m,
                u.cache_write_1h,
                u.cache_read,
            ];
            let old = owner.get(&key).copied();
            if let Some(i) = old {
                let rank = |sid: &str| (self.sessions.get(sid).map_or(i64::MAX, |s| s.born), sid.to_string());
                let keep = rank(&self.rows[i].meta.session) <= rank(&line.session_id);
                let Some(have) = self.rows[i].msgs.get_mut(&key) else { continue };
                // a response is logged once per content block; early lines can carry a partial output count
                for (a, b) in msg.iter_mut().zip(have.iter()).skip(1) {
                    *a = (*a).max(*b);
                }
                msg[0] = msg[0].min(have[0]);
                if keep {
                    *have = msg;
                    continue;
                }
                self.rows[i].msgs.remove(&key);
            }
            let cwd = line.cwd.unwrap_or_default();
            let meta = Meta {
                task: line.git_branch.as_deref().and_then(tasks::id_in).or_else(|| tasks::id_in(&cwd)),
                repo: repos.entry(cwd).or_insert_with_key(|c| repo_of(c)).clone(),
                session: line.session_id,
                model,
                branch: line.git_branch,
            };
            let i = *rows.entry(meta.clone()).or_insert_with(|| {
                self.rows.push(Row { meta, msgs: BTreeMap::new() });
                self.rows.len() - 1
            });
            self.rows[i].msgs.insert(key.clone(), msg);
            owner.insert(key, i);
        }
        self.rows.retain(|r| !r.msgs.is_empty());
    }

    /// Task per session for usage whose branch and directory name none (say,
    /// planning on `main` before the branch exists): the one task the session
    /// has elsewhere, else the one in its title.
    fn session_tasks(&self) -> HashMap<&str, &str> {
        let mut ids: HashMap<&str, BTreeSet<&str>> = HashMap::new();
        for r in &self.rows {
            ids.entry(&r.meta.session).or_default().extend(r.meta.task.as_deref());
        }
        ids.into_iter()
            .filter_map(|(sid, ids)| {
                let only = ids.first().filter(|_| ids.len() == 1).copied();
                Some((sid, only.or_else(|| self.sessions.get(sid)?.task.as_deref())?))
            })
            .collect()
    }

    /// Totals since local day `since` (all time without), most expensive
    /// first; days newest first.
    pub fn report(&self, prices: &PriceTable, by: By, since: Option<NaiveDate>) -> Vec<Total> {
        let session_tasks = self.session_tasks();
        let mut groups: BTreeMap<(Option<String>, Option<String>), Total> = BTreeMap::new();
        for r in &self.rows {
            let m = &r.meta;
            for msg in r.msgs.values() {
                let Some(day) = Local.timestamp_opt(msg[0] as i64, 0).single().map(|t| t.date_naive()) else {
                    continue;
                };
                if since.is_some_and(|s| day < s) {
                    continue;
                }
                let key = match by {
                    By::Task => {
                        (m.task.clone().or_else(|| session_tasks.get(&m.session[..]).map(|t| t.to_string())), None)
                    }
                    By::Branch => (m.branch.clone(), Some(m.repo.clone())),
                    By::Repo => (Some(m.repo.clone()), None),
                    By::Day => (Some(day.to_string()), None),
                };
                let t = groups.entry(key).or_default();
                let u = usage(msg);
                t.cost += prices.cost(&m.model, &u);
                if prices.rates(&m.model, &u).is_none() {
                    t.unpriced.insert(m.model.clone());
                }
                t.usage.input += u.input;
                t.usage.output += u.output;
                t.usage.cache_write_5m += u.cache_write_5m;
                t.usage.cache_write_1h += u.cache_write_1h;
                t.usage.cache_read += u.cache_read;
                t.sessions.insert(m.session.clone());
                t.last_day = t.last_day.max(Some(day));
            }
        }
        let mut out: Vec<Total> = groups.into_iter().map(|((key, repo), t)| Total { key, repo, ..t }).collect();
        match by {
            By::Day => out.reverse(),
            _ => out.sort_by(|a, b| b.cost.total_cmp(&a.cost)),
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum By {
    Task,
    Branch,
    Repo,
    Day,
}

#[derive(Debug, Clone, Default)]
pub struct Total {
    /// Task id, branch, repo path or day; `None` for usage without one.
    pub key: Option<String>,
    /// Only for [`By::Branch`].
    pub repo: Option<String>,
    pub usage: Usage,
    /// USD at API list prices.
    pub cost: f64,
    pub sessions: HashSet<String>,
    pub last_day: Option<NaiveDate>,
    /// Models without a known price, counted as $0.
    pub unpriced: BTreeSet<String>,
}

/// Bring the history up to date and return it. Reads every transcript the
/// first time (seconds), so never call it on the UI thread.
pub fn refresh() -> Result<Ledger> {
    refresh_in(&paths::projects_dir(), &paths::data_dir())
}

fn refresh_in(projects: &Path, data: &Path) -> Result<Ledger> {
    std::fs::create_dir_all(data).with_context(|| data.display().to_string())?;
    // one process at a time from load to save; released when `lock` closes
    let lock = OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(data.join("costs.lock"))?;
    while unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.kind() != std::io::ErrorKind::Interrupted {
            return Err(e).context("locking costs.lock");
        }
    }
    let path = data.join("costs.json");
    let mut l = Ledger::load(&path)?;
    if l.scan(projects) {
        l.save(&path)?;
    }
    Ok(l)
}

/// `cc-central costs`.
pub fn cli(days: u32, by: By, json: bool) -> Result<()> {
    if !paths::data_dir().join("costs.json").exists() {
        eprintln!("reading all transcripts once…");
    }
    let since = Local::now().date_naive().checked_sub_days(Days::new(u64::from(days) - 1));
    let totals = refresh()?.report(&PriceTable::load(), by, since);
    let prs = if by == By::Branch { pull_requests(&totals) } else { HashMap::new() };
    // a PR once opened from main is not what main's usage was for
    let pr = |t: &Total| {
        let branch = t.key.as_ref().filter(|b| !matches!(b.as_str(), "main" | "master"))?;
        prs.get(t.repo.as_ref()?)?.get(branch).copied()
    };
    let out = if json { render_json(&totals, days, by, pr)? } else { render_table(&totals, days, by, pr) };
    match std::io::stdout().write_all(out.as_bytes()) {
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()), // `| head`
        r => Ok(r?),
    }
}

/// PR number per repo and branch, as far as `gh` knows.
fn pull_requests(totals: &[Total]) -> HashMap<String, HashMap<String, u64>> {
    let repos: BTreeSet<&String> = totals.iter().filter(|t| t.key.is_some()).filter_map(|t| t.repo.as_ref()).collect();
    std::thread::scope(|s| {
        let jobs: Vec<_> = repos
            .into_iter()
            .filter(|r| Path::new(r).is_dir())
            .map(|r| (r, s.spawn(move || github::numbers(Path::new(r)))))
            .collect();
        jobs.into_iter().filter_map(|(r, j)| Some((r.clone(), j.join().ok()??))).collect()
    })
}

fn by_name(by: By) -> &'static str {
    match by {
        By::Task => "task",
        By::Branch => "branch",
        By::Repo => "repo",
        By::Day => "day",
    }
}

fn render_json(totals: &[Total], days: u32, by: By, pr: impl Fn(&Total) -> Option<u64>) -> Result<String> {
    let cents = |c: f64| (c * 100.0).round() / 100.0;
    let rows: Vec<_> = totals
        .iter()
        .map(|t| {
            let mut v = serde_json::json!({
                by_name(by): t.key,
                "cost_usd": cents(t.cost),
                "tokens": {
                    "input": t.usage.input,
                    "output": t.usage.output,
                    "cache_write_5m": t.usage.cache_write_5m,
                    "cache_write_1h": t.usage.cache_write_1h,
                    "cache_read": t.usage.cache_read,
                },
                "sessions": t.sessions.len(),
                "last_day": t.last_day.map(|d| d.to_string()),
                "unpriced_models": t.unpriced,
            });
            if by == By::Branch {
                v["repo"] = t.repo.clone().into();
                v["pr"] = pr(t).into();
            }
            v
        })
        .collect();
    let out = serde_json::json!({
        "cost_basis": "API-equivalent (list prices, not an invoice)",
        "days": days,
        "by": by_name(by),
        "total_cost_usd": cents(totals.iter().map(|t| t.cost).sum()),
        "rows": rows,
    });
    Ok(serde_json::to_string_pretty(&out)? + "\n")
}

fn render_table(totals: &[Total], days: u32, by: By, pr: impl Fn(&Total) -> Option<u64>) -> String {
    let home = dirs::home_dir().unwrap_or_default();
    let short = |p: &str| match Path::new(p).strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) if !home.as_os_str().is_empty() => PathBuf::from("~").join(rest).display().to_string(),
        _ => p.to_string(),
    };
    let mut out = format!(
        "API-equivalent cost (list prices, not an invoice) by {}, last {days} day(s)\n\n{:>10} {:>8} {:>8}  {:<10}  {}\n",
        by_name(by),
        "COST",
        "TOKENS",
        "SESSIONS",
        "LAST",
        by_name(by).to_uppercase(),
    );
    let mut row = |cost: f64, u: &Usage, sessions: usize, last: String, name: String| {
        let cost = format!("${cost:.2}");
        let line = format!("{cost:>10} {:>8} {sessions:>8}  {last:<10}  {name}", ui::fmt_tokens(u.total()));
        out.push_str(line.trim_end());
        out.push('\n');
    };
    let mut sum = Total::default();
    for t in totals {
        let mut name = match &t.key {
            Some(k) if by == By::Repo => short(k),
            Some(k) => k.clone(),
            None => format!("(no {})", by_name(by)),
        };
        if let Some(n) = pr(t) {
            name.push_str(&format!(" #{n}"));
        }
        if let Some(r) = &t.repo {
            name.push_str(&format!("  {}", short(r)));
        }
        row(t.cost, &t.usage, t.sessions.len(), t.last_day.map_or(String::new(), |d| d.to_string()), name);
        sum.cost += t.cost;
        sum.usage.input += t.usage.total(); // only the total is printed
        sum.sessions.extend(t.sessions.iter().cloned());
        sum.unpriced.extend(t.unpriced.iter().cloned());
    }
    row(sum.cost, &sum.usage, sum.sessions.len(), String::new(), "total".into());
    if !sum.unpriced.is_empty() {
        let models: Vec<_> = sum.unpriced.into_iter().collect();
        out.push_str(&format!("\nno price known for {} (counted as $0)\n", models.join(", ")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tmp(PathBuf);
    impl Tmp {
        fn new(name: &str) -> Self {
            let d = std::env::temp_dir().join(format!("cc-costs-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&d);
            std::fs::create_dir_all(d.join("projects/p")).unwrap();
            Self(d)
        }
        fn write(&self, rel: &str, lines: &[String]) {
            let p = self.0.join("projects/p").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            let mut f = OpenOptions::new().append(true).create(true).open(p).unwrap();
            for l in lines {
                writeln!(f, "{l}").unwrap();
            }
        }
        fn refresh(&self) -> Ledger {
            refresh_in(&self.0.join("projects"), &self.0.join("data")).unwrap()
        }
    }
    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// One response: `out` million output tokens of Sonnet 5.5 ($10 each).
    fn resp(sid: &str, id: &str, branch: &str, day: u32, out: u64) -> String {
        serde_json::json!({
            "type": "assistant", "sessionId": sid, "requestId": format!("r-{id}"), "gitBranch": branch,
            "cwd": "/nonexistent/app", "timestamp": format!("2026-03-{day:02}T12:00:00Z"),
            "message": {"id": id, "model": "claude-sonnet-5-5", "usage": {"output_tokens": out * 1_000_000}},
        })
        .to_string()
    }

    fn totals(l: &Ledger, by: By) -> Vec<(Option<String>, f64)> {
        let r = l.report(&PriceTable::default(), by, None);
        r.into_iter().map(|t| (t.key, t.cost.round())).collect()
    }

    fn some(k: &str, cost: f64) -> (Option<String>, f64) {
        (Some(k.into()), cost)
    }

    #[test]
    fn counts_each_response_once_across_rereads_and_restarts() {
        let t = Tmp::new("once");
        // one line per content block; the first carries a partial output count
        t.write("s1.jsonl", &[resp("s1", "a", "main", 1, 1), resp("s1", "a", "main", 1, 2)]);
        assert_eq!(totals(&t.refresh(), By::Day), [some("2026-03-01", 20.0)]);
        assert_eq!(totals(&t.refresh(), By::Day), [some("2026-03-01", 20.0)]);
        // the same response completed after a refresh, then a new one
        t.write("s1.jsonl", &[resp("s1", "a", "main", 1, 3), resp("s1", "b", "main", 2, 1)]);
        let want = [some("2026-03-02", 10.0), some("2026-03-01", 30.0)];
        assert_eq!(totals(&t.refresh(), By::Day), want);
        // offsets lost: everything is read again
        let path = t.0.join("data/costs.json");
        let mut l = Ledger::load(&path).unwrap();
        l.files.clear();
        l.save(&path).unwrap();
        assert_eq!(totals(&t.refresh(), By::Day), want);
        // transcript deleted: history stays
        std::fs::remove_file(t.0.join("projects/p/s1.jsonl")).unwrap();
        assert_eq!(totals(&t.refresh(), By::Day), want);
        assert_eq!(totals(&t.refresh(), By::Day), want);
    }

    #[test]
    fn half_written_line_is_read_later() {
        let t = Tmp::new("half");
        let line = resp("s1", "a", "main", 1, 1);
        let p = t.0.join("projects/p/s1.jsonl");
        std::fs::write(&p, &line[..50]).unwrap();
        assert!(totals(&t.refresh(), By::Day).is_empty());
        std::fs::write(&p, line + "\n").unwrap();
        assert_eq!(totals(&t.refresh(), By::Day), [some("2026-03-01", 10.0)]);
    }

    #[test]
    fn forked_session_does_not_take_over_copied_responses() {
        let line = |sid: &str, id: &str, branch: &str| {
            transcripts::parse_line(&resp(sid, id, branch, 1, 1), Path::new("/t.jsonl")).unwrap()
        };
        let old = vec![line("old", "a", "b-001-x")];
        let fork = vec![line("fork", "a", "b-002-y"), line("fork", "b", "b-002-y")];
        for order in [[&old, &fork], [&fork, &old]] {
            let mut l = Ledger::default();
            l.sessions.insert("old".into(), Session { born: 1, task: None });
            l.sessions.insert("fork".into(), Session { born: 2, task: None });
            for lines in order {
                l.merge(lines.clone());
            }
            let mut got = totals(&l, By::Task);
            got.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(got, [some("B-001", 10.0), some("B-002", 10.0)]);
        }
    }

    #[test]
    fn subagents_count_toward_their_session() {
        let t = Tmp::new("sub");
        t.write("s1.jsonl", &[resp("s1", "a", "main", 1, 1)]);
        // parallel subagents can share copied context
        let shared = resp("s1", "b", "main", 1, 1);
        t.write("s1/subagents/agent-x.jsonl", std::slice::from_ref(&shared));
        t.write("s1/subagents/agent-y.jsonl", &[shared, resp("s1", "c", "main", 1, 1)]);
        let r = t.refresh().report(&PriceTable::default(), By::Repo, None);
        assert_eq!((r.len(), r[0].cost.round(), r[0].sessions.len()), (1, 30.0, 1));
        assert_eq!(r[0].key.as_deref(), Some("/nonexistent/app"));
    }

    #[test]
    fn branch_change_splits_cost_and_planning_follows_the_task() {
        let t = Tmp::new("branch");
        t.write("s1.jsonl", &[resp("s1", "a", "main", 1, 1), resp("s1", "b", "b-055-login", 1, 2)]);
        t.write(
            "s2.jsonl",
            &[
                resp("s2", "c", "main", 1, 4),
                r#"{"type":"ai-title","sessionId":"s2","aiTitle":"Fix M-452 alarm"}"#.into(),
            ],
        );
        // two tasks in one session, no title: work on main belongs to neither
        t.write(
            "s3.jsonl",
            &[resp("s3", "d", "main", 1, 5), resp("s3", "e", "b-100-x", 1, 6), resp("s3", "f", "b-200-x", 1, 7)],
        );
        let l = t.refresh();
        assert_eq!(
            totals(&l, By::Branch),
            [some("main", 100.0), some("b-200-x", 70.0), some("b-100-x", 60.0), some("b-055-login", 20.0)]
        );
        assert_eq!(
            totals(&l, By::Task),
            [some("B-200", 70.0), some("B-100", 60.0), (None, 50.0), some("M-452", 40.0), some("B-055", 30.0)]
        );
    }

    #[test]
    fn concurrent_refreshes_lose_nothing() {
        let t = Tmp::new("conc");
        std::thread::scope(|s| {
            for n in 0..8 {
                let t = &t;
                s.spawn(move || {
                    let sid = format!("s{n}");
                    for i in 0..5 {
                        t.write(&format!("{sid}.jsonl"), &[resp(&sid, &format!("{n}-{i}"), "main", 1, 1)]);
                        t.refresh();
                    }
                });
            }
        });
        let l = Ledger::load(&t.0.join("data/costs.json")).unwrap();
        assert_eq!(totals(&l, By::Day), [some("2026-03-01", 400.0)]);
    }

    #[test]
    fn damaged_history_is_reported_not_overwritten() {
        let t = Tmp::new("bad");
        let data = t.0.join("data");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("costs.json"), "{oops").unwrap();
        assert!(refresh_in(&t.0.join("projects"), &data).is_err());
        assert_eq!(std::fs::read_to_string(data.join("costs.json")).unwrap(), "{oops");
    }

    #[test]
    fn repo_of_subdirs_and_linked_worktrees() {
        let t = Tmp::new("repo");
        let root = t.0.canonicalize().unwrap();
        let dir = |p: &str| {
            std::fs::create_dir_all(root.join(p)).unwrap();
            root.join(p).display().to_string()
        };
        let app = dir("app");
        dir("app/.git/worktrees/wt");
        assert_eq!(repo_of(&dir("app/src")), app);
        assert_eq!(repo_of(&format!("{app}/.claude/worktrees/gone/src")), app);
        let wt = dir("wt");
        std::fs::write(root.join("wt/.git"), format!("gitdir: {app}/.git/worktrees/wt\n")).unwrap();
        assert_eq!(repo_of(&wt), app);
        assert_eq!(repo_of("/nonexistent/x"), "/nonexistent/x");
    }

    #[test]
    fn renders_and_filters_by_day() {
        let t = Tmp::new("render");
        t.write("s1.jsonl", &[resp("s1", "a", "b-055-x", 1, 1), resp("s1", "b", "b-055-s01-x", 9, 2)]);
        let l = t.refresh();
        let since = NaiveDate::from_ymd_opt(2026, 3, 5);
        let r = l.report(&PriceTable::default(), By::Branch, since);
        assert_eq!(r.len(), 1);
        let table = render_table(&r, 7, By::Branch, |_| Some(12));
        assert!(table.starts_with("API-equivalent") && table.contains("b-055-s01-x #12  /nonexistent/app"), "{table}");
        let v: serde_json::Value =
            serde_json::from_str(&render_json(&r, 7, By::Branch, |_| Some(12)).unwrap()).unwrap();
        assert_eq!((v["total_cost_usd"].as_f64(), v["rows"][0]["pr"].as_u64()), (Some(20.0), Some(12)));
        assert_eq!(v["rows"][0]["tokens"]["output"].as_u64(), Some(2_000_000));
    }
}
