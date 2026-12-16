#!/usr/bin/env bash
# A made-up session for screenshots and for trying the dashboard without any
# real agents. Everything lives in $DEMO (default /tmp/cc-central-demo): its
# own socket, spool, transcripts and limits, so real sessions are not touched.
#
#   scripts/demo.sh run    # start the dashboard on the demo data (terminal 1)
#   scripts/demo.sh feed   # send the agents to it (terminal 2)
#   scripts/demo.sh clean  # end the waiting permission request, delete $DEMO
set -euo pipefail

DEMO="${DEMO:-/tmp/cc-central-demo}"
BIN="${BIN:-$(cd "$(dirname "$0")/.." >/dev/null && pwd)/target/release}"
export CLAUDE_CENTRAL_SOCK="$DEMO/cc.sock"
export CLAUDE_CENTRAL_SPOOL="$DEMO/spool"
export CLAUDE_CENTRAL_LIMITS="$DEMO/limits.json"
export CLAUDE_CENTRAL_DATA="$DEMO/data"
export CLAUDE_CONFIG_DIR="$DEMO/claude"
PROJECTS="$CLAUDE_CONFIG_DIR/projects/demo"

now() { date -u +%Y-%m-%dT%H:%M:%S.000Z; }

# report <pane> <json>: one hook event, as Claude Code in that herdr pane would send it
report() {
  env -u HC_TERMINAL_ID -u TMUX -u TMUX_PANE -u ZELLIJ_PANE_ID -u ZELLIJ_SESSION_NAME \
    -u WEZTERM_PANE -u KITTY_WINDOW_ID HERDR_PANE_ID="$1" "$BIN/cc-report" <<<"$2"
}

# transcript <session> <cwd> <branch> <model> <title> <input> <output> <cache_read> <turns>
transcript() {
  local f="$PROJECTS/$1.jsonl" i
  printf '{"type":"ai-title","sessionId":"%s","aiTitle":"%s"}\n' "$1" "$5" >"$f"
  for ((i = 1; i <= $9; i++)); do
    printf '{"type":"user","sessionId":"%s","timestamp":"%s","cwd":"%s","gitBranch":"%s","message":{"role":"user","content":"next step %s"}}\n' \
      "$1" "$(now)" "$2" "$3" "$i" >>"$f"
    printf '{"type":"assistant","sessionId":"%s","timestamp":"%s","cwd":"%s","gitBranch":"%s","requestId":"r-%s","message":{"id":"m-%s","model":"%s","usage":{"input_tokens":%s,"output_tokens":%s,"cache_creation_input_tokens":2000,"cache_read_input_tokens":%s}}}\n' \
      "$1" "$(now)" "$2" "$3" "$1$i" "$1$i" "$4" "$6" "$7" "$8" >>"$f"
  done
}

case "${1:-}" in
run)
  mkdir -p "$PROJECTS" "$CLAUDE_CENTRAL_SPOOL" "$CLAUDE_CENTRAL_DATA"
  exec "$BIN/cc-central" --notify off
  ;;
feed)
  mkdir -p "$PROJECTS"
  # plan limits, as the status line command would pass them on
  printf '{"rate_limits":{"five_hour":{"used_percentage":42,"resets_at":%s},"seven_day":{"used_percentage":61,"resets_at":%s}}}' \
    "$(($(date +%s) + 11520))" "$(($(date +%s) + 187200))" | "$BIN/cc-report" limits

  transcript fft /src/audio-edge feat/fft claude-sonnet-5-5 "FFT windowing for edge inference" 1200 9000 680000 18
  transcript e2e /src/webapp-e2e fix/flaky-checkout claude-opus-5-5 "Flaky checkout e2e test" 900 6000 310000 7
  transcript docs /src/docs main claude-haiku-5-5 "Rewrite the install guide" 400 2500 21000 4
  transcript api /src/shop-api feat/rate-limit claude-sonnet-5-5 "Rate limiting for the public API" 1500 12000 870000 31

  transcript infra /src/infra chore/terraform-upgrade claude-fable-5-1 "Upgrade the Terraform providers" 800 4000 240000 9
  transcript ios /src/ios-app feat/offline-sync claude-sonnet-5-5 "Offline sync for drafts" 700 5000 150000 12

  ev() { printf '{"session_id":"%s","hook_event_name":"%s","cwd":"%s","transcript_path":"%s/%s.jsonl"%s}' "$1" "$2" "$3" "$PROJECTS" "$1" "${4:-}"; }

  report w1:p5 "$(ev e2e UserPromptSubmit /src/webapp-e2e ',"permission_mode":"plan","effort":{"level":"high"}')"
  report w1:p5 "$(ev e2e SubagentStart /src/webapp-e2e ',"agent_id":"a1","agent_type":"Explore"')"
  report w1:p5 "$(ev e2e SubagentStart /src/webapp-e2e ',"agent_id":"a2","agent_type":"Explore"')"
  report w1:p5 "$(ev e2e PreToolUse /src/webapp-e2e ',"permission_mode":"plan","tool_name":"Agent","tool_input":{"description":"Find the flaky selector"}')"

  report w2:p1 "$(ev docs UserPromptSubmit /src/docs)"
  report w2:p1 "$(ev docs Stop /src/docs ',"last_assistant_message":"The install guide now covers macOS and Linux."')"

  report w2:p3 "$(ev api UserPromptSubmit /src/shop-api ',"permission_mode":"acceptEdits","effort":{"level":"medium"}')"
  report w2:p3 "$(ev api PreToolUse /src/shop-api ',"permission_mode":"acceptEdits","tool_name":"Edit","tool_input":{"file_path":"/src/shop-api/src/limiter.rs"}')"

  report w3:p1 "$(ev infra UserPromptSubmit /src/infra ',"effort":{"level":"xhigh"}')"

  report w3:p2 "$(ev ios UserPromptSubmit /src/ios-app)"
  report w3:p2 "$(ev ios SessionEnd /src/ios-app)"

  report w1:p2 "$(ev fft UserPromptSubmit /src/audio-edge ',"permission_mode":"acceptEdits","effort":{"level":"high"}')"
  # a permission request waits for the answer (press `a` in the dashboard), so it runs in the background
  report w1:p2 "$(ev fft PermissionRequest /src/audio-edge ',"permission_mode":"acceptEdits","tool_name":"Bash","tool_input":{"command":"pytest -q tests/test_window.py","description":"Run the windowing tests"}')" &
  echo $! >"$DEMO/blocked.pid"
  echo "fed 6 agents; one is waiting for a permission (press a)"
  ;;
clean)
  [ -f "$DEMO/blocked.pid" ] && kill "$(cat "$DEMO/blocked.pid")" 2>/dev/null || true
  rm -rf "$DEMO"
  ;;
*)
  sed -n '2,9p' "$0"
  exit 1
  ;;
esac
