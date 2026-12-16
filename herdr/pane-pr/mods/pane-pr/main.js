// A pane's header, for layouts that frame their panes:
//   { "tab": "active", "pane": { "header": { "content": { "mod": "pane-pr" } } } }
// Shows the program's icon (the app's program table), the agent's name or
// the terminal's title, the folder, and the agent's status; buttons split, zoom and close
// this pane. Props from the app: { pane, terminal }. Click: focus the pane.

import { View, div, svg, image } from "gpui-kit";
import { h_flex } from "gpui-base";
import { panes, props, run, theme, home, layout, hc, exec, notify, checking } from "herdr";

// Typed into a Claude Code pane by the PR button.
const PR_PROMPT = "Commit any remaining work, push the branch and open a PR.";
const MERGE_PROMPT = (n) => `Merge PR #${n} with a merge commit.`;
const CLEANUP_PROMPT = (n, branch) =>
  `PR #${n} is merged. Clean up this worktree: if nothing would be lost (uncommitted changes, ` +
  `commits not on the remote), remove it (ExitWorktree with action remove if this session entered it ` +
  `that way, else git worktree remove from the main checkout) and delete the local branch ${branch}. ` +
  `If anything would be lost, stop and tell me instead.`;

// The linked worktree a folder is in (its top folder), or null for a main checkout.
async function linkedWorktree(cwd) {
  const r = await exec("git", ["rev-parse", "--path-format=absolute", "--show-toplevel", "--git-dir", "--git-common-dir"], { cwd }).catch(() => null);
  if (r?.code !== 0) return null;
  const [top, dir, common] = r.stdout.trim().split("\n");
  return top && dir && common && dir !== common ? top : null;
}

// The branch's PR, polled with gh (null: no PR, or not a branch worth asking about).
const PR_POLL_MS = 45 * 1000;
const BASE_BRANCHES = new Set(["main", "master", "develop", "dev"]);
const PR_FIELDS = "number,state,url,mergeable,statusCheckRollup";

// "running" | "failed" | "passed" over GitHub's check runs and commit statuses.
function ciOf(checks) {
  const one = (c) => {
    const s = (c.conclusion || c.state || "").toUpperCase();
    if (["FAILURE", "ERROR", "CANCELLED", "TIMED_OUT", "ACTION_REQUIRED", "STARTUP_FAILURE"].includes(s)) return "failed";
    if ((c.status && c.status !== "COMPLETED") || s === "PENDING" || s === "EXPECTED") return "running";
    return "passed";
  };
  const all = (checks ?? []).map(one);
  return all.includes("failed") ? "failed" : all.includes("running") ? "running" : "passed";
}

// Match the first visible tab frame, including the active child of a stack.
function paneFrame(node) {
  if (!node || node.hidden) return null;
  if (node.content?.tab && node.content.pane) return node.content.pane;
  let children = node.children ?? [];
  if (node.type === "stack") {
    const visible = children.filter(child => !child.hidden);
    children = [visible.find(child => child.id === node.active) ?? visible[0]];
  }
  for (const child of children) {
    const frame = paneFrame(child);
    if (frame) return frame;
  }
  return null;
}

function icon(p, size, color) {
  if (!p?.icon) return null;
  return p.tint ? svg(p.icon).size(size).flex_none().text_color(color) : image(p.icon).w(size).h(size).flex_none();
}

function folder(cwd) {
  if (!cwd) return "";
  const h = home();
  return cwd === h ? "~" : cwd.startsWith(h + "/") ? "~" + cwd.slice(h.length) : cwd;
}

export default class Pane extends View {
  init(_props, cx) {
    this.hovered = false;
    this.pr = null;
    this.asked = null; // "<cwd>|<branch>" the current this.pr answers
    if (checking()) return;
    cx.timer.every(PR_POLL_MS, (cx) => this.poll(cx, true));
  }

  me() {
    return panes().find((p) => p.pane === props()?.pane);
  }

  // Looks up the pane's PR when its branch changed, or on the timer (force).
  poll(cx, force) {
    const p = this.me();
    const claude = p?.app === "claude-code" && Boolean(p.terminal);
    const key = claude && p.cwd && p.branch && !BASE_BRANCHES.has(p.branch) ? `${p.cwd}|${p.branch}` : null;
    if (!key) { this.pr = null; this.worktree = null; this.asked = null; return; }
    if (this.busy || (!force && key === this.asked)) return;
    this.busy = true;
    cx.spawn(async (cx) => {
      const r = await exec("gh", ["pr", "view", p.branch, "--json", PR_FIELDS], { cwd: p.cwd }).catch(() => null);
      let pr = null;
      try { if (r?.code === 0) pr = JSON.parse(r.stdout); } catch {}
      this.pr = pr && { ...pr, ci: ciOf(pr.statusCheckRollup) };
      // only asked once merged: that's when Clean up shows
      this.worktree = pr?.state === "MERGED" ? await linkedWorktree(p.cwd) : null;
      this.asked = key;
      this.busy = false;
      cx.notify();
    });
  }

  // The PR's number, state and CI; click opens it on GitHub.
  prBadge(t, p) {
    const pr = this.pr;
    const [text, color] =
      pr.state === "MERGED" ? ["merged", t.done]
      : pr.state === "CLOSED" ? ["closed", t.dim]
      : pr.mergeable === "CONFLICTING" ? ["conflict", t.blocked]
      : pr.ci === "failed" ? ["CI failed", t.blocked]
      : pr.ci === "running" ? ["CI running", t.working]
      : ["CI ✓", t.done];
    return h_flex()
      .id(`ph-prs-${p.pane}`)
      .flex_none()
      .gap(4)
      .px(6)
      .h(20)
      .items_center()
      .rounded(4)
      .text_size(11)
      .text_color(t.dim)
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .tooltip(`Open PR #${pr.number} on GitHub`)
      .on_click((_e, cx) => {
        cx.stop_propagation();
        if (/^https:\/\/github\.com\//.test(pr.url ?? "")) exec("open", [pr.url]).catch(() => {});
      })
      .child(svg("mods/pane-pr/pr.svg").size(13))
      .child(`#${pr.number}`)
      .when(pr.ci === "running" && pr.state === "OPEN", (el) => el.child(svg("mods/workspace-chrome/spinner.svg").size(10).text_color(color).spin(900)))
      .child(div().text_color(color).child(text));
  }

  // A header button that types `text` into this pane's agent.
  // hc send pastes + Enter; waits if the person has an unfinished draft.
  send(t, p, key, icon, label, text) {
    return div()
      .id(`ph-${key}-${p.pane}`)
      .flex_none()
      .flex()
      .items_center()
      .gap(4)
      .px(6)
      .h(20)
      .rounded(4)
      .text_size(11)
      .text_color(t.dim)
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .on_click((_e, cx) => {
        cx.stop_propagation();
        hc(["send", p.terminal, text])
          .then((r) => r.code && Promise.reject(r.stderr || r.stdout))
          .catch((e) => notify({ title: `${label} prompt not sent`, body: String(e), level: "error" }));
      })
      .child(svg(icon).size(13))
      .child(label);
  }

  button(t, id, icon, command, args) {
    return div()
      .id(id)
      .p(3)
      .rounded(4)
      .text_color(t.dim)
      .hover((s) => s.bg(t.hover).text_color(t.foreground))
      .on_click((_e, cx) => {
        cx.stop_propagation();
        run(command, args);
      })
      .child(svg(`mods/pane-pr/${icon}.svg`).size(14));
  }

  render(cx) {
    const t = theme();
    const p = this.me();
    if (!p) return div();
    const name = ((p.program?.agent || p.program?.shell) && p.program.name) || p.title || p.program?.name || "shell";
    const pic = icon(p.program, 14, t.dim);
    const st = p.status;
    const pane = p.pane;
    const claude = p.app === "claude-code" && Boolean(p.terminal);
    const bottom = paneFrame(layout())?.header?.position === "bottom";
    if (!checking()) this.poll(cx, false); // no-op unless the branch changed
    const pr = claude ? this.pr : null;
    // Clean up: merged PR, linked worktree, and no other pane working in it.
    const wt = pr?.state === "MERGED" ? this.worktree : null;
    const shared = wt && panes().some((q) => q.pane !== pane && q.cwd && (q.cwd === wt || q.cwd.startsWith(wt + "/")));
    const cleanup = Boolean(wt && !shared);
    return h_flex()
      .id(`pane-head-${pane}`)
      .size_full()
      .px(10)
      .gap(8)
      .items_center()
      .bg(t.background)
      .when(bottom, el => el.border_t(1))
      .when(!bottom, el => el.border_b(1))
      .border_color(t.border)
      .text_size(12)
      .on_hover((hovered, cx) => { this.hovered = hovered; cx.notify(); })
      .on_click(() => run("pane.focus", { pane }))
      .when(Boolean(pic), (el) => el.child(pic))
      .child(div().flex_none().truncate().max_w(260).font_medium().text_color(t.foreground).child(name))
      .child(div().flex_1().truncate().text_color(t.dim).child(folder(p.cwd)))
      .when(st === "working", el => el.child(svg("mods/workspace-chrome/spinner.svg").size(12).flex_none().text_color(t.working).spin(900)))
      .when(st === "blocked", el => el.child(div().flex_none().px(6).h(18).flex().items_center().rounded(5).bg(t.blocked + "26").text_size(10.5).font_semibold().text_color(t.blocked).child("Needs you")))
      .when(st === "done", el => el.child(div().size(7).flex_none().rounded(4).bg(t.done)))
      .when(claude && !pr, el => el.child(this.send(t, p, "pr", "mods/pane-pr/pr.svg", "PR", PR_PROMPT)))
      .when(claude && Boolean(pr), el => el.child(this.prBadge(t, p)))
      .when(claude && pr?.state === "OPEN" && pr.ci === "passed" && pr.mergeable === "MERGEABLE",
        el => el.child(this.send(t, p, "merge", "mods/pane-pr/merge.svg", "Merge", MERGE_PROMPT(pr.number))))
      .when(cleanup, el => el.child(this.send(t, p, "cleanup", "mods/pane-pr/cleanup.svg", "Clean up", CLEANUP_PROMPT(pr.number, p.branch))))
      .when(this.hovered, el => el
        .child(this.button(t, `ph-r-${pane}`, "split-right", "pane.split", { direction: "right", pane }))
        .child(this.button(t, `ph-d-${pane}`, "split-down", "pane.split", { direction: "down", pane }))
        .child(this.button(t, `ph-z-${pane}`, p.zoomed ? "unzoom" : "zoom", "pane.zoom", { pane }))
        .child(this.button(t, `ph-x-${pane}`, "close", "pane.close", { pane })));
  }
}
