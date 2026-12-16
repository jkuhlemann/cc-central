//! Unix socket listener receiving newline-delimited hook events from
//! `cc-report`, plus replay of the spool directory on startup.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, bail};

use crate::app::Msg;
use crate::hooks::HookEvent;

/// Bind the socket, refusing to steal it from a running instance.
pub fn bind(path: &Path) -> Result<UnixListener> {
    if path.exists() {
        if UnixStream::connect(path).is_ok() {
            bail!(
                "another Command Central is already listening on {} (set CLAUDE_CENTRAL_SOCK to run a second one)",
                path.display()
            );
        }
        std::fs::remove_file(path).with_context(|| format!("removing stale socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("binding {}", path.display()))?;
    // only the owning user may report events
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    Ok(listener)
}

pub fn spawn(listener: UnixListener, tx: Sender<Msg>) {
    std::thread::Builder::new()
        .name("socket".into())
        .spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let tx = tx.clone();
                // one short-lived connection per hook invocation
                std::thread::spawn(move || handle(stream, tx));
            }
        })
        .expect("spawn socket thread");
}

fn handle(stream: UnixStream, tx: Sender<Msg>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let Ok(read) = stream.try_clone() else { return };
    for line in BufReader::new(read).lines() {
        let Ok(line) = line else { break };
        let Ok(ev) = serde_json::from_str::<HookEvent>(&line) else { continue };
        if ev.hook_event_name == "PermissionRequest" {
            // cc-report waits on this connection for a decision line; it
            // gets EOF when the dashboard drops the request instead
            let (reply_tx, reply_rx) = std::sync::mpsc::channel();
            if tx.send(Msg::Permission(Box::new(ev), reply_tx)).is_ok()
                && let Ok(decision) = reply_rx.recv()
            {
                let _ = (&stream).write_all(format!("{decision}\n").as_bytes());
            }
            return;
        }
        if tx.send(Msg::Hook(Box::new(ev))).is_err() {
            break;
        }
    }
}

/// Latest event of every session that reported within `max_age`.
pub fn read_spool(dir: &Path, max_age: Duration) -> Vec<HookEvent> {
    let cutoff = SystemTime::now() - max_age;
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let fresh = e.metadata().and_then(|m| m.modified()).is_ok_and(|m| m >= cutoff);
        if !fresh {
            let _ = std::fs::remove_file(&p);
            continue;
        }
        if let Some(ev) = std::fs::read_to_string(&p).ok().and_then(|s| serde_json::from_str(s.trim()).ok()) {
            out.push(ev);
        }
    }
    out.sort_by(|a: &HookEvent, b| a.timestamp.partial_cmp(&b.timestamp).unwrap_or(std::cmp::Ordering::Equal));
    out
}

pub fn spool_file(dir: &Path, session_id: &str) -> PathBuf {
    dir.join(format!("{session_id}.json"))
}
