#!/usr/bin/env bash
# Minimal shell alternative to the compiled `cc-report` (needs jq + an
# OpenBSD-style netcat with -U). Reads Claude Code's hook JSON from stdin,
# enriches it with multiplexer pane ids and forwards it to Command Central.
#
# Prefer the Rust binary: it has no dependencies, also writes the spool used to
# restore agents after a TUI restart, and strips large tool payloads.
jq -c \
  --arg herdr_pane "${HERDR_PANE_ID:-${HC_TERMINAL_ID:-}}" \
  --arg zj_pane "${ZELLIJ_PANE_ID:-}" \
  --arg zj_session "${ZELLIJ_SESSION_NAME:-}" \
  --arg tmux_pane "${TMUX_PANE:-}" \
  --arg tmux_socket "${TMUX:-}" \
  --arg wezterm_pane "${WEZTERM_PANE:-}" \
  --arg kitty_window "${KITTY_WINDOW_ID:-}" \
  'def nz: if . == "" then null else . end;
   del(.tool_response) + {
    multiplexer: {
      herdr_pane: ($herdr_pane | nz),
      zellij_pane: ($zj_pane | nz),
      zellij_session: ($zj_session | nz),
      tmux_pane: ($tmux_pane | nz),
      tmux_socket: ($tmux_socket | nz),
      wezterm_pane: ($wezterm_pane | nz),
      kitty_window: ($kitty_window | nz)
    },
    timestamp: now
  }' | nc -U -w 1 "${CLAUDE_CENTRAL_SOCK:-/tmp/claude-central.sock}" 2>/dev/null || true

# Always exit 0 so we never accidentally block Claude Code's execution
exit 0
