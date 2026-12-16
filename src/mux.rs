//! Multiplexer router: bring an agent's pane to the front.
//!
//! Preference order: Herdr → Zellij → tmux → WezTerm → kitty, based on which
//! pane id the hook reporter captured.
//!
//! Herdr comes in two flavours, told apart by the id in `herdr_pane`: the
//! Herdr app (herdr-core terminals `t7` / `machine/t7`, driven with `hc` and
//! `herdr-app`) and the older herdr TUI (panes `w1:p2`, driven with `herdr`).

use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::state::Agent;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ZellijMode {
    /// `zellij action go-to-tab-name <name>` — works without plugins when every
    /// agent runs in a tab named after its repo/worktree.
    Tab,
    /// `zellij pipe --name focus_agent -- {"pane_id":N}` — needs a Zellij plugin
    /// that calls `focus_terminal_pane` (e.g. zj-radar style).
    Pipe,
}

#[derive(Debug, Clone)]
pub struct Router {
    pub zellij_mode: ZellijMode,
    /// herdr TUI JSON socket; when unset the `herdr` CLI is used.
    pub herdr_socket: Option<String>,
}

impl Router {
    /// Focus the agent's pane. Returns a human readable description.
    pub fn focus(&self, agent: &Agent) -> Result<String> {
        let m = &agent.mux;
        if let Some(pane) = &m.herdr_pane {
            return self.herdr(pane).map(|_| format!("herdr → {pane}"));
        }
        if let Some(pane) = &m.zellij_pane {
            let session = m.zellij_session.as_deref();
            return match self.zellij_mode {
                ZellijMode::Pipe => {
                    let payload = format!(r#"{{"pane_id": {pane}}}"#);
                    run(zellij(session).args(["pipe", "--name", "focus_agent", "--", &payload]))
                        .map(|_| format!("zellij pipe → pane {pane}"))
                }
                ZellijMode::Tab => {
                    let tab = agent.name();
                    run(zellij(session).args(["action", "go-to-tab-name", &tab]))
                        .map(|_| format!("zellij → tab \"{tab}\""))
                }
            };
        }
        if let Some(pane) = &m.tmux_pane {
            let tmux = || {
                let mut c = Command::new("tmux");
                // $TMUX = "<socket>,<pid>,<session>" of the agent's server
                if let Some(sock) = m.tmux_socket.as_deref().and_then(|s| s.split(',').next()) {
                    c.args(["-S", sock]);
                }
                c
            };
            run(tmux().args(["switch-client", "-t", pane])).ok(); // only works from inside a client
            run(tmux().args(["select-window", "-t", pane]))?;
            run(tmux().args(["select-pane", "-t", pane]))?;
            return Ok(format!("tmux → {pane}"));
        }
        if let Some(pane) = &m.wezterm_pane {
            return run(Command::new("wezterm").args(["cli", "activate-pane", "--pane-id", pane]))
                .map(|_| format!("wezterm → pane {pane}"));
        }
        if let Some(win) = &m.kitty_window {
            return run(Command::new("kitty").args(["@", "focus-window", "--match", &format!("id:{win}")]))
                .map(|_| format!("kitty → window {win}"));
        }
        bail!("no multiplexer pane known for {} — is cc-report installed as hook?", agent.name())
    }

    fn herdr(&self, pane: &str) -> Result<()> {
        if !is_tui(pane) {
            return run(Command::new("herdr-app").args(["do", "pane.focus", "--terminal", pane]));
        }
        if let Some(sock) = &self.herdr_socket {
            let mut s = UnixStream::connect(sock).with_context(|| format!("connecting to herdr socket {sock}"))?;
            s.set_read_timeout(Some(Duration::from_millis(500)))?;
            let req = serde_json::json!({
                "id": "cc-central-focus",
                "method": "pane.focus",
                "params": { "pane_id": pane },
            });
            s.write_all(format!("{req}\n").as_bytes())?;
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let resp = String::from_utf8_lossy(&buf[..n]);
            if resp.contains("\"error\"") {
                bail!("herdr: {}", resp.trim());
            }
            return Ok(());
        }
        run(Command::new("herdr").args(["agent", "focus", pane]))
    }
}

/// Session ids are UUIDs; anything else must not reach a shell string or a path.
pub fn is_session_id(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// macOS: bring the window showing the agent's pane in front of other apps.
/// Which terminal hosts a tmux, Zellij or herdr TUI pane isn't known.
pub fn raise_app(agent: &Agent) {
    let m = &agent.mux;
    let bundle = match &m.herdr_pane {
        Some(p) if is_tui(p) => return,
        Some(_) => "dev.herdr.app",
        None if m.zellij_pane.is_some() || m.tmux_pane.is_some() => return,
        None if m.wezterm_pane.is_some() => "com.github.wez.wezterm",
        None if m.kitty_window.is_some() => "net.kovidgoyal.kitty",
        None => return,
    };
    if cfg!(target_os = "macos") {
        let _ = run(Command::new("open").args(["-b", bundle]));
    }
}

/// herdr TUI pane ids are `w1:p2`; Herdr app terminals are `t7` or `machine/t7`.
fn is_tui(pane: &str) -> bool {
    pane.contains(':')
}

/// Resume a closed session in herdr (see [`open`]). Returns a human readable
/// description.
pub fn herdr_resume(cwd: &str, session_id: &str, label: &str) -> Result<String> {
    if !is_session_id(session_id) {
        bail!("unexpected session id {session_id:?}");
    }
    open(cwd, label, &["claude", "--resume", session_id], None, &format!("claude --resume {session_id}"))
        .map(|m| format!("resumed in {m}"))
}

/// Start a fresh session in herdr with `prompt` as its first message (an argv
/// entry in the app, an environment variable in the TUI, so no shell quoting).
pub fn herdr_fork(cwd: &str, label: &str, prompt: &str) -> Result<String> {
    open(cwd, label, &["claude", prompt], Some(&format!("CC_FORK_PROMPT={prompt}")), r#"claude "$CC_FORK_PROMPT""#)
        .map(|m| format!("forked in {m}"))
}

/// Open `argv` at `cwd` in the Herdr app when it is running, else via the herdr
/// TUI (`env` + shell `command`).
fn open(cwd: &str, label: &str, argv: &[&str], env: Option<&str>, command: &str) -> Result<String> {
    if !std::path::Path::new(cwd).is_dir() {
        bail!("{cwd} no longer exists (worktree removed?)");
    }
    match herdr_app_json(&["ls"]) {
        Ok(ls) => hc_open(&ls, cwd, argv),
        Err(_) => herdr_open(cwd, label, env, command),
    }
}

/// Herdr app: start `argv` as a kept herdr-core terminal labelled into the tab
/// of a terminal in the same repo (exact cwd preferred), else into a new space;
/// Herdr adopts labelled terminals as panes. No parent, so it outlives
/// claude-central.
fn hc_open(ls: &serde_json::Value, cwd: &str, argv: &[&str]) -> Result<String> {
    let mut tabs = Vec::new(); // ("<space> <tab>", terminal cwd)
    for sp in ls["spaces"].as_array().into_iter().flatten().filter(|s| s["machine"].is_null()) {
        for tab in sp["tabs"].as_array().into_iter().flatten() {
            let id = format!("{} {}", sp["id"].as_str().unwrap_or(""), tab["id"].as_str().unwrap_or(""));
            for t in tab["terminals"].as_array().into_iter().flatten() {
                let Some(addr) = t["terminal"].as_str() else { continue };
                let Ok(g) = hc_json(&["get", addr, "--json"]) else { continue };
                let c = g["foreground"]["cwd"].as_str().or(g["cwd"].as_str()).unwrap_or("");
                tabs.push((id.clone(), c.to_string()));
            }
        }
    }
    let (space, tab, how) = match pick_pane(&tabs, cwd).as_deref().and_then(|st| st.split_once(' ')) {
        Some((s, t)) => (s.to_string(), t.to_string(), "split"),
        None => {
            let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
            (format!("sp-cc-{n}"), format!("tb-cc-{n}"), "new space")
        }
    };
    let (space, tab) = (format!("herdr.space={space}"), format!("herdr.tab={tab}"));
    let mut args = vec!["run", "--json", "--bg", "--keep", "--no-parent", "--cwd", cwd];
    args.extend(["--label", &space, "--label", &tab, "--"]);
    args.extend(argv);
    let out = hc_json(&args)?;
    let addr = out["address"].as_str().context("hc run did not return a terminal address")?;
    // Herdr adopts the terminal asynchronously; focusing it is a nicety
    std::thread::sleep(Duration::from_millis(300));
    let _ = run(Command::new("herdr-app").args(["do", "pane.focus", "--terminal", addr]));
    Ok(format!("{addr} ({how})"))
}

/// herdr TUI: split a pane already open in the same repo (exact cwd
/// preferred), else open a new workspace at `cwd`, then run `command` there.
fn herdr_open(cwd: &str, label: &str, env: Option<&str>, command: &str) -> Result<String> {
    let panes = herdr_json(&["pane", "list"])?;
    let panes: Vec<(String, String)> = panes["result"]["panes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| {
            let c = p["foreground_cwd"].as_str().or(p["cwd"].as_str()).unwrap_or("");
            Some((p["pane_id"].as_str()?.to_string(), c.to_string()))
        })
        .collect();
    let env: Vec<&str> = env.map(|e| vec!["--env", e]).unwrap_or_default();
    let (pane, how) = match pick_pane(&panes, cwd) {
        Some(p) => {
            let mut args = vec!["pane", "split", &p, "--direction", "right", "--cwd", cwd, "--focus"];
            args.extend(&env);
            let out = herdr_json(&args)?;
            (out["result"]["pane"]["pane_id"].as_str().map(str::to_string), format!("split of {p}"))
        }
        None => {
            let mut args = vec!["workspace", "create", "--cwd", cwd, "--label", label, "--focus"];
            args.extend(&env);
            let out = herdr_json(&args)?;
            (out["result"]["root_pane"]["pane_id"].as_str().map(str::to_string), "new workspace".to_string())
        }
    };
    let pane = pane.context("herdr did not return the new pane id")?;
    run(herdr_cmd().args(["pane", "run", &pane, command]))?;
    Ok(format!("{pane} ({how})"))
}

/// Pane to split for `cwd` from `(id, cwd)` pairs: same directory first, else
/// anywhere in the same repo.
fn pick_pane(panes: &[(String, String)], cwd: &str) -> Option<String> {
    let root = crate::inbox::repo_root(cwd);
    let in_repo = |c: &str| c == root || c.starts_with(&format!("{root}/"));
    panes.iter().find(|(_, c)| c == cwd).or_else(|| panes.iter().find(|(_, c)| in_repo(c))).map(|(id, _)| id.clone())
}

/// Recent terminal output of an agent's herdr pane.
pub fn herdr_read(pane: &str, lines: usize) -> Result<String> {
    if !is_tui(pane) {
        return cli_text("hc", &mut Command::new("hc"), &["read", pane, "--lines", &lines.to_string()]);
    }
    herdr_text(&["agent", "read", pane, "--source", "recent", "--lines", &lines.to_string()])
}

/// Type `text` into an agent's herdr pane and submit it. Both flavours refuse
/// an agent blocked on a dialog, so the text can't answer it.
pub fn herdr_prompt(pane: &str, text: &str) -> Result<()> {
    if !is_tui(pane) {
        return cli_text("hc", &mut Command::new("hc"), &["send", pane, text]).map(drop);
    }
    herdr_text(&["agent", "prompt", pane, text]).map(drop)
}

fn herdr_text(args: &[&str]) -> Result<String> {
    cli_text("herdr", &mut herdr_cmd(), args)
}

/// stdout of a `herdr` / `hc` / `herdr-app` call; failures carry the tool's
/// JSON error message or its first stderr line.
fn cli_text(name: &str, cmd: &mut Command, args: &[&str]) -> Result<String> {
    let out = cmd
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("`{name}` not found in PATH"))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let v: serde_json::Value =
        if stdout.starts_with('{') { serde_json::from_str(&stdout).unwrap_or_default() } else { Default::default() };
    if !out.status.success() || v.get("error").is_some() {
        let msg = v["error"]["message"].as_str().or(v["error"].as_str()).map(str::to_string);
        let err =
            msg.unwrap_or_else(|| String::from_utf8_lossy(&out.stderr).lines().next().unwrap_or("failed").to_string());
        bail!("{name} {}: {err}", args.first().unwrap_or(&""));
    }
    Ok(stdout)
}

/// `--herdr-socket`, set once at startup; the CLI reads it from `HERDR_SOCKET_PATH`.
pub static HERDR_SOCKET: std::sync::OnceLock<String> = std::sync::OnceLock::new();

fn herdr_cmd() -> Command {
    let mut c = Command::new("herdr");
    if let Some(sock) = HERDR_SOCKET.get() {
        c.env("HERDR_SOCKET_PATH", sock);
    }
    c
}

fn herdr_json(args: &[&str]) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&herdr_text(args)?).unwrap_or_default())
}

fn hc_json(args: &[&str]) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&cli_text("hc", &mut Command::new("hc"), args)?)?)
}

fn herdr_app_json(args: &[&str]) -> Result<serde_json::Value> {
    Ok(serde_json::from_str(&cli_text("herdr-app", &mut Command::new("herdr-app"), args)?)?)
}

/// Put `text` on the macOS clipboard.
pub fn copy(text: &str) -> Result<()> {
    let mut child = Command::new("pbcopy").stdin(Stdio::piped()).spawn().context("`pbcopy` not found")?;
    child.stdin.take().context("pbcopy stdin")?.write_all(text.as_bytes())?;
    child.wait()?;
    Ok(())
}

fn zellij(session: Option<&str>) -> Command {
    let mut c = Command::new("zellij");
    if let Some(s) = session {
        c.args(["--session", s]);
    }
    c
}

fn run(cmd: &mut Command) -> Result<()> {
    let prog = cmd.get_program().to_string_lossy().into_owned();
    let out = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .with_context(|| format!("`{prog}` not found in PATH"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{prog}: {}", err.lines().next().unwrap_or("failed").trim());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_exact_cwd_then_same_repo() {
        let panes: Vec<(String, String)> =
            [("w1:p1", "/d/apple"), ("w2:p1", "/d/app/.claude/worktrees/a"), ("w2:p2", "/d/app/.claude/worktrees/b")]
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .into();
        assert_eq!(pick_pane(&panes, "/d/app/.claude/worktrees/b").as_deref(), Some("w2:p2"));
        assert_eq!(pick_pane(&panes, "/d/app/.claude/worktrees/c").as_deref(), Some("w2:p1"));
        assert_eq!(pick_pane(&panes, "/d/none"), None);
    }

    #[test]
    fn tells_herdr_tui_panes_from_app_terminals() {
        assert!(is_tui("w1:p2"));
        assert!(!is_tui("t7") && !is_tui("vps/t7b"));
    }
}
