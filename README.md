# Claude Command Central

[![CI](https://github.com/jkuhlemann/cc-central/actions/workflows/ci.yml/badge.svg)](https://github.com/jkuhlemann/cc-central/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

One terminal dashboard for every Claude Code agent you have running. Each agent
gets a card with what it is working on, its live status, model, context fill and
cost. Click a card and its pane comes to the front. Answer permission requests,
questions and plans without leaving the dashboard.

Works with [Herdr](https://herdr.dev), Zellij, tmux, WezTerm and kitty. Herdr
gets the most: peek at a pane, send prompts, resume and fork sessions, plus
[two mods and four themes](#herdr-mods-and-themes) for the Herdr app.

```
╭ CLAUDE COMMAND CENTRAL ──────────────────────────────────────────────────────────────╮
│ Today: $4.82 (1.4M tok)  │  Cache hit: 91.4%  │  5h: 42% (3h 12m left)  │  7d: 61% (2d 04h left)  │  $0.65/h│
╰──────────────────────────────────────────────────────────────────────────────────────╯
╭ ACTIVE AGENTS (4) ───────────────────────────────────────────────────────────────────╮
│┏ ● 1 [w1:p2] audio-edge (feat/fft) ━━━━━━━━━┓╭ ● 2 [w1:p5] webapp-e2e ──────────────╮│
│┃Task    : FFT windowing for edge inference  ┃│Task    : Flaky checkout e2e test      ││
│┃Status  : BLOCKED (Bash: pytest -q) · 12s   ┃│Status  : ⠹ Running `Agent` ⤷2 · 3s   ││
│┃Model   : sonnet-5-5 · high · acceptEdits   ┃│Model   : opus-5-5 · plan              ││
│┃Context : [███████░░░] 68% (136k)           ┃│Context : [███░░░░░░░] 31% (62k)       ││
│┃Cost    : $1.14  •  Turns: 18  •  turn 4m   ┃│Cost    : $0.45  •  Turns: 7  •  turn 9m││
│┃Procs   : 96% · 320M · 4 procs              ┃│Procs   : 2% · 557M · 7 procs          ││
│┗━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━┛╰───────────────────────────────────────╯│
╰──────────────────────────────────────────────────────────────────────────────────────╯
╭ SYSTEM ──────────────────────────────────────────────────────────────────────────────╮
│CPU [██████░░]  80% (8c)  │  RAM [██████░░] 12.5G/16.0G  │  Swap 1.7G/3.0G  │  Disk 24.0G free│
│Claude 9 live · 168% CPU · 3.1G RSS · 46 procs  │  Net ↓8K/s ↑7K/s  │  Load 12.8 8.0 6.2   │
╰──────────────────────────────────────────────────────────────────────────────────────╯
 [click/1-9] focus pane  [←↑↓→/hjkl ⏎] select  [v] view  [s] sort  [m] monitor  [r] reset stats  [c] clear offline  [q] quit  [?] help
```

## What it does

- **Live status per agent**: thinking, running a tool, blocked, done, offline.
  It comes from Claude Code hooks, never from scraping terminal output.
- **Click to focus**: a click or `1`–`9` brings the agent's pane to the front.
- **Answer from the dashboard**: allow or deny a permission request, answer an
  `AskUserQuestion`, approve or reject a plan.
- **Cost and limits**: tokens, API-equivalent cost, cache hit rate and context
  fill per agent; real 5-hour and 7-day plan usage in the header.
- **Inbox**: sessions quiet for 2h or more, with where you left off and their
  git state, ready to resume or fork.
- **Alerts**: a notification when an agent is blocked, loops, fills its
  context, or two agents edit the same file.
- **Pull requests**: PR state, CI and review of each session's branch.
- **Cost history**: `cc-central costs` sums cost per task id, branch, repo or day.

## Install

Prebuilt binaries for macOS (arm64, x86_64) and Linux (x86_64) are attached to
every [release](../../releases). Unpack the tarball, then:

```bash
install -m755 cc-central cc-report ~/.local/bin/
cc-central install-hooks      # registers the hooks in ~/.claude/settings.json, keeps a backup
cc-central
```

From source you need a stable Rust toolchain (1.88 or later):

```bash
git clone https://github.com/jkuhlemann/cc-central && cd cc-central
./scripts/install.sh          # builds, copies both binaries to ~/.local/bin, registers the hooks
cc-central
```

Claude Code sessions load hooks when they start, so restart the ones already
running. `cc-central uninstall-hooks` removes the hooks again.

Notifications, the login agent (`install-watch`) and the default paths in this
README are for macOS. The dashboard itself runs on Linux too.

## Keys

| Key | What it does |
|---|---|
| click, `1`–`9` | Focus the agent's pane |
| arrows, `hjkl`, `Enter` | Move the selection; Enter focuses it |
| `a` | Blocked agent: allow or deny a permission, answer a question, approve a plan |
| `i` | Inbox: sessions quiet for 2h or more; Enter focuses or resumes |
| `/` | Filter cards or inbox by name, folder, branch, title or prompt |
| `Space`, `p` | Herdr agent: peek at recent output, send a one-line prompt |
| `b`, `P` | Mark idle Herdr agents, then send one prompt to all of them |
| `g`, `f` | Inbox: summary card from Claude Haiku, fork with a handoff prompt |
| `x` | Inbox, closed session: remove its worktree if clean and pushed or merged |
| `v`, `s`, `m` | Cards or one row per agent; sort order; show or hide the system panel |
| `r`, `c` | Recount stats from new lines; drop offline agents |
| `?`, `q` | All key bindings; quit (also Ctrl-C) |

Set `NO_COLOR` for monochrome output.

## Features in detail

### Answering agents

A BLOCKED agent waiting on a permission dialog shows `[a] answer`. `a` opens
the request with its full input (the command, the file and its content), `y`
allows it once, `n` denies it. `cc-report` holds the `PermissionRequest` hook
open for up to about 10 minutes and prints Claude Code's decision. The dialog in
the agent's pane works at the same time, and whichever answers first wins. Input
that doesn't fit on screen, or was cut (over 8 KB per field), can only be denied
here.

`a` also answers the two other things agents wait for:

- **Questions** (`AskUserQuestion`): all questions with their options and
  descriptions. `↑↓` move, `Space` ticks (multi-select), `Enter` chooses and goes
  on, `←→` switch between questions; the last row takes a typed answer. Several
  questions end on a review page, and nothing is sent while one is unanswered.
  `n` declines, with an optional reason.
- **Plans** (`ExitPlanMode`): the whole plan, scrollable. `y` approves once you
  have scrolled to the end; `n` rejects it with typed feedback. After approval
  the agent returns to the permission mode it had before plan mode; to pick
  another one (auto, manual), approve in the pane. Plans may be up to 256 KB;
  a longer one can only be rejected here.

### Inbox

`i` lists every session quiet for 2h or more, live or closed, grouped by repo
and tiered warm (under 1 day), stale (1–3 days) and zombie (over 3 days with
uncommitted changes). The right side shows where you left off without spending
tokens: first and last ask, Claude's last reply, its away recap, git state
(changes, unpushed commits) and open checklist items of the session's plan file.

- `Enter` focuses a live session's pane, or resumes a closed one with
  `claude --resume` in a Herdr split next to a pane already open in that repo
  (a new workspace otherwise). Without Herdr the resume command is copied to
  the clipboard.
- `g` asks Claude Haiku for a card on the selected session (goal, done, left,
  blocker, next prompt) through `claude -p` with the transcript's chat text.
  That costs about $0.001 and is cached in `~/Library/Caches/claude-central/cards/`.
- `f` forks: a fresh `claude` session in a Herdr split at the same directory,
  started with a handoff prompt (the card if there is one, else goal, last ask,
  last reply, recap, git state and open plan items). Without Herdr the prompt is
  copied instead.
- `x` on a closed session cleans up. For a session in a
  `.claude/worktrees/<name>` worktree it removes the worktree (`git worktree
  remove`, never forced) after checking it is clean and its commits are pushed
  or part of a merged PR with the same head commit, and refuses while another
  session still runs there. Then it forgets the session (spool and card files).
  The branch is kept.

Closed sessions leave the cards view after a day (`c` hides them sooner) but
stay in the inbox for `--retention-days` (14).

### Peek, reply and broadcast (Herdr)

On a running agent in a Herdr pane, `Space` peeks at its last 40 lines of
terminal output (refreshed every 2 s), and `p` sends it a one-line prompt via
`hc send` (Herdr app) or `herdr agent prompt` (Herdr TUI). Herdr rejects prompts
to an agent waiting on a permission dialog; answer it with `a` or focus it with
Enter instead.

`b` marks Herdr agents (`◆`) and `P` sends one prompt to all of them, for
example "commit and push". Only agents between turns get it; busy, blocked or
closed ones are skipped and named in the footer. Marks clear after sending.

### Pull requests

With the `gh` CLI logged in, cards and the inbox show the PR of each session's
branch (`#412 open · CI ✓ · approved`, `#398 merged`), refreshed every 5 minutes
per repo.

### Alerts

Agents that need you raise a macOS notification: BLOCKED, ERROR, a turn of a
minute or more finished, quiet for too long while working, the same tool call
three times in a row (the card shows `loop ×3`), or context 85% full (the card
suggests `/compact` or a fork). Each fires once when it starts.

Two live agents that can overwrite each other's work get a red
`⚠ shares worktree with …` (same git worktree) or `⚠ also edits auth.rs: …`
(both wrote the same file in the last 30 minutes) on their cards, and a
notification. Agents in separate `.claude/worktrees/` never match.

`--notify bell` rings the terminal bell instead, `--notify off` silences it.

With [terminal-notifier](https://github.com/julienXX/terminal-notifier)
installed (`brew install terminal-notifier`, optional), clicking a notification
runs `cc-central focus <session-id>`, which brings the agent's pane to the front
and, for the Herdr app, WezTerm and kitty, the window too. Without it
notifications come from `osascript` and a click does nothing useful.

**Alerts without the dashboard.** `cc-central install-watch` installs a
LaunchAgent that runs `cc-central watch` at every login (`--dry-run` prints it,
`uninstall-watch` removes it; global options such as `--zellij-mode pipe` go
before the subcommand and are kept). Run it again after updating the binaries.
`watch` gets hook events from `cc-report` on its own socket
(`/tmp/claude-central.sock.watch`), so it never touches permission requests, and
it stays quiet while a dashboard is open. It logs to
`~/Library/Logs/claude-central-watch.log`.

## Multiplexer focus

`cc-report` records whichever pane ids are set in the agent's environment. Focus
uses the first one it finds:

| Multiplexer | Captured | Focus command |
|---|---|---|
| **Herdr app** | `$HC_TERMINAL_ID` | `herdr-app do pane.focus --terminal <id>`; peek `hc read`, prompt `hc send`, resume/fork `hc run` labelled into the matching space/tab. Used whenever the app is running. |
| **Herdr TUI** | `$HERDR_PANE_ID` | `herdr agent focus <id>`. With `--herdr-socket PATH` (or `$HERDR_SOCKET_PATH`, which Herdr sets in every pane) it sends `{"method":"pane.focus",…}` straight to Herdr's socket and skips the fork. |
| **Zellij** | `$ZELLIJ_PANE_ID`, `$ZELLIJ_SESSION_NAME` | `--zellij-mode tab` (default): `zellij action go-to-tab-name <repo-name>`. This needs one agent per tab, with tabs named after the repo or worktree dir. `--zellij-mode pipe`: `zellij pipe --name focus_agent -- '{"pane_id":N}'`. This needs a Zellij plugin that calls `focus_terminal_pane` (see zj-radar). |
| **tmux** | `$TMUX_PANE`, `$TMUX` | `tmux select-window` + `select-pane` (+ `switch-client`) |
| **WezTerm** | `$WEZTERM_PANE` | `wezterm cli activate-pane --pane-id` |
| **kitty** | `$KITTY_WINDOW_ID` | `kitty @ focus-window --match id:N` (needs `allow_remote_control`) |

## Herdr mods and themes

Two mods and four themes for the Herdr app live in [`herdr/`](herdr). Both mods
work on their own, without the dashboard.

| Mod | What it adds |
|---|---|
| [`pane-pr`](herdr/pane-pr) | A pane header with a **PR** button on Claude Code panes, the PR's number and CI state once there is one, and **Merge** and **Clean up** buttons when they apply |
| [`attention-badge`](herdr/attention-badge) | The number of agents that need you on Herdr's Dock icon |

Install them with the dashboard's binary:

```bash
cc-central install-mods --dry-run   # what would change, with a diff of files that differ
cc-central install-mods
```

This copies the mods and themes into `~/.config/herdr-app/mods/` and `themes/`
(`$HERDR_APP_HOME` or `--dest DIR` picks another home). They are built into the
binary, so no checkout is needed; run it again after an update. An installed
file that differs is named and replaced, and your version stays next to it as
`<file>.bak-<time>`: carry local edits such as a changed `PR_PROMPT` over from
there. Mods that are symlinks, and any other files in those folders, are left
alone.

Or ask your agent in Herdr to add one from its folder in this repo. Each has a
`RECIPE.md` that describes it.

Layouts are never edited. Shipped layouts can't take new blocks, so make a
personal one first (`herdr-app do layout.clone --name main --as main-cc`) and
add to `~/.config/herdr-app/layouts/main-cc.json`:

- **pane-pr**, as the pane header: `"header": {"content": {"mod": "pane-pr"}, ...}`
- **attention-badge**, as a block in any column:
  `{"id": "attention-badge", "type": "block", "content": {"mod": "attention-badge"}, "size": {"px": 1}}`

**pane-pr** is a clone of the shipped `pane` mod. One click on **PR** types
"Commit any remaining work, push the branch and open a PR." into that pane
(`hc send`). Once the branch has a PR (`gh pr view <branch>` in the pane's
folder, on branch change and every 45 s; not for `main`, `master`, `develop` or
`dev`), the button becomes the PR's number and state: CI running, CI failed,
conflict, CI ✓, merged or closed. Click it to open the PR on GitHub. With CI
passed and no conflict, **Merge** asks the agent to merge it with a merge
commit. Once the PR is merged and the pane sits in a linked git worktree that
no other pane is in, **Clean up** asks the agent to remove the worktree and
delete the local branch, or to stop if anything would be lost. The prompts are
the constants `PR_PROMPT`, `MERGE_PROMPT` and `CLEANUP_PROMPT` in `main.js`.

**Themes**: the four Catppuccin flavors (latte, frappe, macchiato, mocha). Pick
one in Settings or run `herdr-app do app.theme --name catppuccin-mocha`. Panel
colors are derived from the terminal palette.

## How it works

```
Claude Code ──stdin JSON──► cc-report ──► /tmp/claude-central.sock ─┐
 ($HERDR_PANE_ID, $ZELLIJ_PANE_ID,  └──► ~/.cache/claude-central/   │
  $TMUX_PANE, …)                         sessions/<id>.json (spool) ├─► cc-central (ratatui)
~/.claude/projects/*.jsonl ─────────── notify / incremental read ───┘        │ click
                                                                              ▼
                                           herdr pane focus · zellij action · tmux select-pane …
```

It reads five local sources and polls one service over the network, GitHub,
through the `gh` CLI. Terminal output is read only while you peek at a pane
(`Space`), never to work out an agent's status.

| Source | What it provides |
|---|---|
| **Claude Code hooks** → `cc-report` → Unix socket | Real-time status (thinking, tool, blocked, done…), permission mode, effort, subagent count and the multiplexer pane id of each agent |
| **`~/.claude/projects/**/*.jsonl`** transcripts (watched with `notify`) | Tokens, cost, context fill, turns, model, git branch, session title and latest prompt |
| **`~/.claude/sessions/<pid>.json`** | Which session belongs to which process; a dead process turns the card OFFLINE even when no `SessionEnd` hook ever arrived |
| **Status line JSON** → `cc-report limits` → `limits.json` (optional, [setup](#plan-limits)) | Real 5-hour and 7-day plan usage |
| **Multiplexer IPC** (Herdr, Zellij, tmux, WezTerm, kitty) | Click-to-focus; with Herdr also peek, prompts and starting sessions |
| **GitHub** via `gh` (network, every 5 min per repo an agent works in) | PR state, checks and review of each session's branch; nothing without a logged-in `gh` |

The only other network use is `g`, which runs `claude -p` when you press it.

### Hooks

`install-hooks` registers the same command for these events: `SessionStart`,
`UserPromptSubmit`, `PreToolUse`, `PostToolUse`, `PermissionRequest`,
`PermissionDenied`, `PostToolBatch`, `Notification`, `Elicitation`,
`ElicitationResult`, `Stop`, `SubagentStart`, `SubagentStop`, `PreCompact`,
`PostCompact`, `PostModelSwitch`, `CwdChanged` and `SessionEnd`. It is
idempotent and writes a backup of `settings.json`. To edit the file yourself,
add one entry per event (`PermissionRequest` needs a timeout of 600):

```json
{
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "~/.local/bin/cc-report", "timeout": 5 }] }],
    "PreToolUse":   [{ "hooks": [{ "type": "command", "command": "~/.local/bin/cc-report", "timeout": 5 }] }]
  }
}
```

`cc-report` has no dependencies. It trims large tool payloads, writes the spool
that lets a restarted dashboard recover agents that are already running, and
always exits 0 without printing anything unless it answers a permission
request, so it cannot interfere with Claude Code. `scripts/cc-report.sh` is the
original jq + `nc -U` version, kept for reference.

### Status mapping

| Hook event | Card | Colour |
|---|---|---|
| `SessionStart` | IDLE (ready) | grey |
| `UserPromptSubmit`, `PostToolUse`, `PostToolBatch`, `PermissionDenied`, `ElicitationResult`, `PostCompact` (auto) | Thinking… (spinner) | cyan |
| `PreToolUse` | Running `Bash` (pytest -q), plus a short detail per tool | yellow |
| `PermissionRequest` | BLOCKED (Bash: pytest -q), BLOCKED (question: …), BLOCKED (plan to approve: …) (blinking) | red |
| `Notification` (permission prompt), `Elicitation` | BLOCKED (message / `<server> asks`) | red |
| Assistant output in the transcript while BLOCKED | Thinking… (the human denied with a message and the model carried on) | cyan |
| `Stop`, `Notification` (idle prompt), `PostCompact` (manual), Esc interrupt seen in transcript | DONE (turn complete) | green |
| `PreCompact` | Compacting context… | cyan |
| `SessionEnd`, or the session's process is gone | OFFLINE (dimmed; `c` clears) | dark grey |
| `SubagentStart` / `SubagentStop` | `⤷N` running subagents on the status line; no status change | |
| `PostModelSwitch`, `CwdChanged` | model / directory update only | |

Hooks that fire inside a subagent (payload has `agent_id`) never touch the
parent card's status or directory. The model line shows
`model · effort · permission mode` from the hook payload (`default` mode is
omitted). While a turn runs the cost line shows its duration.

## Metrics

All metrics except the [plan limits](#plan-limits) are computed from the
transcripts. Duplicate lines for the same message are counted once, keyed by
`message.id` + `requestId`.

- **Task** = Claude Code's generated session title (`ai-title` transcript line),
  else the first line of the latest prompt you typed.
- **Context fill** = `input + cache_creation + cache_read` of the agent's latest
  main-thread request. Subagent (sidechain) traffic counts toward cost but not
  toward context. The window is 1M for Claude 5.x models and 200k otherwise
  (switching to 1M if usage goes past 200k). Use `--context-limit N` to force a
  size.
- **Cache hit rate** (today) = `cache_read / (input + cache_creation + cache_read)`.
- **Cost** = token buckets × per-model rates (input, output, 5-minute and 1-hour
  cache writes, cache reads), with Haiku 5.5's long-prompt tier. On Pro/Max
  plans this is the API-equivalent cost, which works as a burn indicator. To
  change or add rates, create `~/.config/claude-central/pricing.json`:
  ```json
  { "opus-5-5": { "input": 4, "output": 20, "cache_write_5m": 5, "cache_write_1h": 8, "cache_read": 0.2 } }
  ```
- **5h window** (the estimate shown without [plan limits](#plan-limits)): blocks
  are built the way ccusage builds them. A block starts at the full hour of its
  first message and lasts 5 hours. The header shows the time left, the block's
  cost and the $/h burn rate.
- **System panel** (sampled every 2 s with `sysinfo`): host CPU across all
  cores, RAM, swap, free space on the volume holding `$HOME`, network throughput
  (loopback excluded) and load average. **Procs** on a card and the panel's
  **Claude** row add up each session's process tree: the Claude Code process
  from `~/.claude/sessions/<pid>.json` plus every descendant (MCP servers, Bash
  tool shells, builds). Their CPU is top-style, so 100% is one full core. On
  wide terminals a sparkline shows the last minute of host CPU. The panel hides
  below 18 rows.

### Plan limits

Claude Code gives the real 5-hour and 7-day usage of a Pro/Max plan only to the
[status line command](https://code.claude.com/docs/en/statusline). Let your
status line script pass it on, and the header shows percent used and time to
reset instead of the transcript estimate. In a Python script, after
`data = json.load(sys.stdin)` (needs `import json, os, subprocess`):

```python
if data.get("rate_limits"):
    try:  # hand the plan limits to claude-central; never wait for it
        p = subprocess.Popen((os.path.expanduser("~/.local/bin/cc-report"), "limits"), stdin=subprocess.PIPE,
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True)
        p.stdin.write(json.dumps({"rate_limits": data["rate_limits"]}).encode())
        p.stdin.close()
    except OSError:
        pass
```

The script doesn't wait for `cc-report`, and a missing binary is ignored.

- Sessions report what their own last response said, so idle ones repeat old
  numbers. Per window the later reset time wins, then the higher percentage.
- After the reset time the header shows `reset` until a session reports the new window.
- A 5h value nobody has reported for an hour (7d: a day) is dropped. For 5h the
  header then falls back to the estimate, labelled `5h window`.
- At 80% you get one notification per window (`--notify` applies). A window
  already above 80% when `cc-central` starts is not announced.
- `cc-central snapshot` has the same values under `limits`; `used_percentage` is
  `null` once `expired` is true, and an unknown window is `null`.
- Using two accounts at once mixes their values.

### Cost history

`cc-central costs [--days N] [--by task|branch|repo|day] [--json]` sums tokens
and cost over the last N local days (default 30, today included). Cost is
API-equivalent: tokens at API list prices, not what a subscription bills.
`--by branch` adds the PR number when `gh` knows one.

The history is one file, `costs.json` in `CLAUDE_CENTRAL_DATA`, updated from the
transcripts each time the command runs. The first run reads every transcript,
later ones only what was appended. It keeps its entries after Claude Code
deletes the transcripts, so deleting it loses that older part; whatever
transcripts still exist are read again.

- Each API response counts once. Responses a forked session copied stay with the
  session that made them; subagents count toward their session.
- Branch is the one checked out at each response.
- A task is a ticket id in the branch name, else in the working directory:
  letters, a dash and at least three digits, such as `PROJ-1234` in
  `fix/proj-1234-login`. Usage with neither, such as planning on `main`, goes
  to the only task the session has elsewhere, else to the id in its title.
- An id followed by `-S` and two digits (`PROJ-1234-S02`) is a subtask and is
  listed on its own.

## Commands and settings

```
cc-central                     # the dashboard
cc-central --discover          # also show sessions seen only in transcripts (last 30 min)
cc-central --attention-first   # sort blocked → done → working (toggle at runtime with `s`)
cc-central snapshot            # one-shot JSON of agents + metrics (status bars, scripts)
cc-central costs               # API-equivalent cost per task, last 30 days
cc-central install-hooks       # register the Claude Code hooks (uninstall-hooks removes them)
cc-central install-watch       # alerts without the dashboard (uninstall-watch removes it)
cc-central install-mods        # install the Herdr app mods and themes (--dry-run to preview)
```

| Environment variable | Default |
|---|---|
| `CLAUDE_CENTRAL_SOCK` | `/tmp/claude-central.sock` (created with mode 0600) |
| `CLAUDE_CENTRAL_SPOOL` | `~/.cache/claude-central/sessions` (macOS: `~/Library/Caches/claude-central/sessions`) |
| `CLAUDE_CENTRAL_LIMITS` | `limits.json` next to the spool directory |
| `CLAUDE_CONFIG_DIR` | `~/.claude` |
| `CLAUDE_CENTRAL_DATA` | `~/.local/share/claude-central` (macOS: `~/Library/Application Support/claude-central`) |
| `CLAUDE_CENTRAL_PRICING` | `~/.config/claude-central/pricing.json` |

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt
```

Code layout: `hooks.rs` (payload → status), `transcripts.rs` (incremental JSONL
reader + watcher), `state.rs` (aggregation, 5h blocks), `sessions.rs` (pid
liveness), `pricing.rs`, `costs.rs` (cost history), `tasks.rs` (ticket ids in
branch names), `mux.rs` (focus router), `socket.rs`, `limits.rs` (plan limits),
`watch.rs` (alerts without the dashboard), `prompt.rs` (questions and plans),
`mods.rs`, `ui.rs` (ratatui rendering + click hit-map), `app.rs` (event loop),
`install.rs`.

Tagging `vX.Y.Z` builds release tarballs for macOS (arm64, x86_64) and Linux
(x86_64) via `.github/workflows/release.yml`.

Prior art worth reading: [zj-radar](https://github.com/marktoda/zj-radar),
[claude-code-zellij-status](https://github.com/thoo/claude-code-zellij-status),
[ccusage](https://github.com/ryoppippi/ccusage).

This project is not affiliated with Anthropic or Herdr.

## License

[MIT](LICENSE)
