//! End to end: `cc-report` → `cc-central watch` → notification → click, with
//! stub tools in PATH and everything else in a temp dir.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Env {
    dir: PathBuf,
    watch: Option<Child>,
}

impl Drop for Env {
    fn drop(&mut self) {
        if let Some(c) = &mut self.watch {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Env {
    fn new(name: &str) -> Self {
        // short: socket paths are limited to about 100 bytes
        let dir = PathBuf::from(format!("/tmp/ccw-{name}-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        Self { dir, watch: None }
    }

    /// A tool that appends its arguments as one `|`-separated line to `<name>.log`.
    fn stub(&self, name: &str, exit: i32) {
        let p = self.dir.join("bin").join(name);
        let log = self.log_path(name);
        let script = format!("#!/bin/sh\n(IFS='|'; printf '%s\\n' \"$*\") >> {}\nexit {exit}\n", log.display());
        std::fs::write(&p, script).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn log_path(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.log"))
    }

    fn log(&self, name: &str) -> Vec<String> {
        std::fs::read_to_string(self.log_path(name)).unwrap_or_default().lines().map(str::to_string).collect()
    }

    fn cmd(&self, exe: impl AsRef<Path>) -> Command {
        let mut c = Command::new(exe.as_ref());
        c.env_clear()
            .env("HOME", &self.dir)
            .env("PATH", format!("{}:/usr/bin:/bin", self.dir.join("bin").display()))
            .env("CLAUDE_CENTRAL_SOCK", self.sock())
            .env("CLAUDE_CENTRAL_SPOOL", self.dir.join("spool"))
            .env("CLAUDE_CONFIG_DIR", self.dir.join("claude"));
        c
    }

    fn sock(&self) -> PathBuf {
        self.dir.join("s")
    }

    fn start_watch(&mut self) {
        let mut c = self.cmd(env!("CARGO_BIN_EXE_cc-central")).arg("watch").stderr(Stdio::piped()).spawn().unwrap();
        let mut line = String::new();
        BufReader::new(c.stderr.take().unwrap()).read_line(&mut line).unwrap();
        assert!(line.starts_with("watching"), "{line}");
        self.watch = Some(c);
    }

    /// Run the hook with a permission request of `sid`; returns its stdout.
    fn ask(&self, sid: &str, cwd: &str) -> String {
        let mut c = self
            .cmd(env!("CARGO_BIN_EXE_cc-report"))
            .env("HC_TERMINAL_ID", "t7")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let ev = serde_json::json!({
            "hook_event_name": "PermissionRequest", "session_id": sid, "cwd": cwd,
            "tool_name": "Bash", "tool_input": {"command": "ls"},
        });
        c.stdin.take().unwrap().write_all(ev.to_string().as_bytes()).unwrap();
        String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap()
    }
}

fn wait_for(what: &str, ok: impl Fn() -> bool) {
    let start = Instant::now();
    while !ok() {
        assert!(start.elapsed() < Duration::from_secs(20), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn notifies_once_and_click_focuses_the_pane() {
    let mut env = Env::new("a");
    for tool in ["terminal-notifier", "osascript", "herdr-app", "open"] {
        env.stub(tool, 0);
    }
    env.start_watch();
    let notes = |env: &Env| env.log("terminal-notifier");

    // no TUI: the hook must not wait on watch for an answer
    let start = Instant::now();
    assert_eq!(env.ask("s-1", "/x/[api] $(id)"), "");
    assert!(start.elapsed() < Duration::from_secs(5));
    wait_for("the first notification", || notes(&env).len() == 1);
    let note = notes(&env).remove(0);
    assert!(note.starts_with(r"-title|\[api] $(id)|-message|\BLOCKED"), "{note}");

    // click it: terminal-notifier strips the backslash and runs `sh -c`, with launchd's environment
    let (_, click) = note.split_once(r"-execute|\").unwrap();
    let path = format!("{}:/usr/bin:/bin", env.dir.join("bin").display());
    let mut sh = Command::new("/bin/sh");
    sh.args(["-c", click]).env_clear().env("HOME", &env.dir).env("PATH", path);
    assert!(sh.status().unwrap().success());
    assert_eq!(env.log("herdr-app"), ["do|pane.focus|--terminal|t7"]);
    if cfg!(target_os = "macos") {
        assert_eq!(env.log("open"), ["-b|dev.herdr.app"]);
    }

    // a TUI takes over: it answers the request and watch stays quiet
    let listener = UnixListener::bind(env.sock()).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stopped = stop.clone();
    let tui = std::thread::spawn(move || {
        for s in listener.incoming() {
            if stopped.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            let s = s.unwrap();
            let mut line = String::new();
            BufReader::new(&s).read_line(&mut line).unwrap();
            if line.contains("PermissionRequest") {
                (&s).write_all(b"{\"behavior\":\"allow\"}\n").unwrap();
            }
        }
    });
    assert!(env.ask("s-2", "/x/two").contains(r#""behavior":"allow""#));
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(notes(&env).len(), 1, "both announced it");

    // the TUI dies without cleaning up its socket; what it announced stays announced
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(std::os::unix::net::UnixStream::connect(env.sock()));
    tui.join().unwrap();
    assert!(env.sock().exists());
    std::thread::sleep(Duration::from_secs(5));
    env.ask("s-3", "/x/three");
    wait_for("the second notification", || notes(&env).len() == 2);
    assert!(notes(&env)[1].starts_with(r"-title|\three|"));
    assert!(env.log("osascript").is_empty());
}

#[test]
fn falls_back_to_osascript() {
    let mut env = Env::new("b");
    env.stub("terminal-notifier", 1);
    env.stub("osascript", 0);
    env.start_watch();
    env.ask("s-1", "/x/api");
    wait_for("the osascript notification", || env.log("osascript").len() == 1);
    assert!(env.log("osascript")[0].contains("|api|BLOCKED"));
}
