use std::path::PathBuf;
use std::time::Duration;

use anyhow::Result;
use clap::{Parser, Subcommand};

use claude_central::mux::{Router, ZellijMode};
use claude_central::{app, costs, install, limits, mods, paths, pricing, sessions, socket, state, transcripts, watch};

/// Claude Command Central — live dashboard for every running Claude Code agent.
#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,

    /// Also show sessions that only appear in transcripts (active in the last 30 min).
    #[arg(long)]
    discover: bool,

    /// Force the context window size used for the fill bars (e.g. 200000).
    #[arg(long)]
    context_limit: Option<u64>,

    /// Parse transcripts modified within this many hours on startup.
    #[arg(long, default_value_t = 48)]
    lookback_hours: u64,

    /// Replay spooled hook state for sessions active within this many days.
    #[arg(long, default_value_t = 14)]
    retention_days: u64,

    /// Sort cards by urgency (blocked → done → working) instead of first seen.
    #[arg(long)]
    attention_first: bool,

    /// How to focus Zellij panes.
    #[arg(long, value_enum, default_value_t = ZellijMode::Tab)]
    zellij_mode: ZellijMode,

    /// Talk to Herdr via its JSON socket instead of the `herdr` CLI.
    #[arg(long, env = "HERDR_SOCKET_PATH")]
    herdr_socket: Option<String>,

    /// How to announce agents that need you (blocked, long turn done, error,
    /// stuck, looping, context nearly full).
    #[arg(long, value_enum, default_value_t = claude_central::notify::Mode::Desktop)]
    notify: claude_central::notify::Mode,
}

#[derive(Subcommand)]
enum Cmd {
    /// Register cc-report for all lifecycle hooks in ~/.claude/settings.json.
    InstallHooks {
        /// Hook command (default: cc-report next to this binary, else ~/.local/bin/cc-report).
        #[arg(long)]
        command: Option<String>,
        /// Print the resulting settings instead of writing them.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove the cc-report hooks again.
    UninstallHooks {
        #[arg(long)]
        command: Option<String>,
    },
    /// Install the Herdr app mods and themes into ~/.config/herdr-app. Files
    /// that differ are replaced and backed up; layouts are never touched.
    InstallMods {
        /// Herdr app home to install into (default: $HERDR_APP_HOME, else ~/.config/herdr-app).
        #[arg(long)]
        dest: Option<PathBuf>,
        /// Show what would change, with a diff of differing files, and write nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Print a one-shot JSON snapshot (agents + metrics) and exit. Handy for
    /// status bars and scripting.
    Snapshot,
    /// Raise the dashboard's alerts without the dashboard. Quiet while it runs.
    Watch,
    /// Run `watch` at every login (macOS LaunchAgent) and start it now.
    /// Run it again after an update. Global options before the subcommand are kept.
    InstallWatch {
        /// Print the LaunchAgent instead of installing it.
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop `watch` and remove its LaunchAgent.
    UninstallWatch {
        #[arg(long)]
        dry_run: bool,
    },
    /// Bring a session's pane to the front (what a clicked notification runs).
    Focus { session_id: String },
    /// API-equivalent cost per task, branch, repo or day, from a history kept
    /// beyond the transcripts' lifetime.
    Costs {
        /// Local days to sum, today included.
        #[arg(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..))]
        days: u32,
        #[arg(long, value_enum, default_value_t = costs::By::Task)]
        by: costs::By,
        #[arg(long)]
        json: bool,
    },
}

fn default_hook_command() -> String {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.canonicalize().ok())
        .map(|exe| exe.with_file_name("cc-report"))
        .filter(|p| p.is_file())
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| "~/.local/bin/cc-report".into())
}

fn extend_path() {
    let home = std::env::home_dir().unwrap_or_default();
    // SAFETY: called first thing in `main`, before any thread exists
    unsafe { std::env::set_var("PATH", watch::full_path(std::env::var_os("PATH"), &home)) };
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    if let Some(sock) = &cli.herdr_socket {
        let _ = claude_central::mux::HERDR_SOCKET.set(sock.clone());
    }
    match cli.cmd {
        None => app::run(app::Options {
            discover: cli.discover,
            context_limit: cli.context_limit,
            lookback: Duration::from_secs(cli.lookback_hours * 3600),
            retention: Duration::from_secs(cli.retention_days * 86400),
            attention_first: cli.attention_first,
            router: Router { zellij_mode: cli.zellij_mode, herdr_socket: cli.herdr_socket },
            notify: cli.notify,
        }),
        Some(Cmd::InstallHooks { command, dry_run }) => {
            let command = command.unwrap_or_else(default_hook_command);
            let path = paths::settings_path();
            let mut settings = install::load(&path)?;
            let changed = install::add_hooks(&mut settings, &command)?;
            let retention = install::ensure_retention(&mut settings)?;
            if dry_run {
                println!("{}", serde_json::to_string_pretty(&settings)?);
                return Ok(());
            }
            if changed == 0 && !retention {
                println!("hooks already installed in {}", path.display());
                return Ok(());
            }
            let backup = install::save(&path, &settings)?;
            println!("registered `{command}` for {changed} hook event(s) in {}", path.display());
            if retention {
                println!(
                    "set cleanupPeriodDays = {} (Claude Code deletes transcripts after 30 days by default)",
                    install::RETENTION_DAYS
                );
            }
            if let Some(b) = backup {
                println!("backup: {}", b.display());
            }
            println!("restart running Claude Code sessions (or run /hooks) to pick them up");
            Ok(())
        }
        Some(Cmd::UninstallHooks { command }) => {
            let command = command.unwrap_or_else(default_hook_command);
            let path = paths::settings_path();
            let mut settings = install::load(&path)?;
            let removed = install::remove_hooks(&mut settings, &command);
            if removed > 0 {
                install::save(&path, &settings)?;
            }
            println!("removed {removed} hook(s) from {}", path.display());
            Ok(())
        }
        Some(Cmd::InstallMods { dest, dry_run }) => mods::run(&dest.unwrap_or_else(paths::herdr_app_dir), dry_run),
        Some(Cmd::Watch) => {
            extend_path();
            watch::run(cli.context_limit, &Router { zellij_mode: cli.zellij_mode, herdr_socket: cli.herdr_socket })
        }
        Some(Cmd::InstallWatch { dry_run }) => {
            let mut flags = Vec::new();
            if let Some(n) = cli.context_limit {
                flags.extend(["--context-limit".into(), n.to_string()]);
            }
            if cli.zellij_mode == ZellijMode::Pipe {
                flags.extend(["--zellij-mode".into(), "pipe".into()]);
            }
            watch::install(flags, dry_run)
        }
        Some(Cmd::UninstallWatch { dry_run }) => watch::uninstall(dry_run),
        Some(Cmd::Focus { session_id }) => {
            extend_path();
            let router = Router { zellij_mode: cli.zellij_mode, herdr_socket: cli.herdr_socket };
            println!("{}", watch::focus(&session_id, &router)?);
            Ok(())
        }
        Some(Cmd::Costs { days, by, json }) => costs::cli(days, by, json),
        Some(Cmd::Snapshot) => snapshot(cli.discover, cli.context_limit, cli.lookback_hours, cli.retention_days),
    }
}

fn snapshot(discover: bool, context_limit: Option<u64>, lookback_hours: u64, retention_days: u64) -> Result<()> {
    let mut st = state::State::new(pricing::PriceTable::load(), discover, context_limit);
    for ev in socket::read_spool(&paths::spool_dir(), Duration::from_secs(retention_days * 86400)) {
        st.apply_hook(ev);
    }
    if let Some(live) = sessions::live_sessions(&paths::sessions_dir()) {
        st.retire_missing(&live, chrono::Utc::now());
    }
    let cutoff = std::time::SystemTime::now() - Duration::from_secs(lookback_hours * 3600);
    let mut reader = transcripts::Reader::default();
    let mut files = Vec::new();
    collect(&paths::projects_dir(), &mut files);
    for p in files {
        if std::fs::metadata(&p).and_then(|m| m.modified()).is_ok_and(|m| m >= cutoff) {
            let lines = reader.read_new(&p);
            st.apply_lines(lines);
        }
    }
    let now = chrono::Utc::now();
    for sid in sessions::dead_sessions(&paths::sessions_dir()) {
        st.mark_offline(&sid, now);
    }
    let sum = st.summary(now);
    let agents: Vec<_> = st
        .ordered_agents(true)
        .into_iter()
        .map(|a| {
            let s = st.stats.get(&a.session_id);
            serde_json::json!({
                "session_id": a.session_id,
                "name": st.display_name(a),
                "title": st.task_label(a),
                "status": a.status.label(),
                "pane": a.mux.label(),
                "cwd": a.cwd,
                "model": s.and_then(|s| s.model.clone()).or_else(|| a.model.clone()),
                "subagents": a.subagents,
                "effort": a.effort,
                "permission_mode": a.permission_mode,
                "context_tokens": s.map(|s| s.context),
                "context_limit": s.map(|s| st.context_limit_for(s)),
                "cost_usd": s.map(|s| (s.cost * 100.0).round() / 100.0),
                "turns": s.map(|s| s.turns),
                "turn_started": a.turn_started.map(|t| t.to_rfc3339()),
                "last_assistant": a.last_assistant,
                "away_summary": s.and_then(|s| s.away_summary.clone()),
            })
        })
        .collect();
    let out = serde_json::json!({
        "today_cost_usd": (sum.today_cost * 100.0).round() / 100.0,
        "today_tokens": sum.today_tokens,
        "cache_hit_rate": sum.cache_hit_rate,
        "block": sum.block.map(|b| serde_json::json!({
            "start": b.start.to_rfc3339(), "end": b.end.to_rfc3339(),
            "active": b.active, "cost_usd": (b.cost * 100.0).round() / 100.0, "tokens": b.tokens,
        })),
        "burn_rate_usd_per_hour": sum.burn_rate,
        "limits": limits::load(&paths::limits_path()).to_json(now.timestamp()),
        "agents": agents,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

fn collect(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect(&p, out);
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            out.push(p);
        }
    }
}
