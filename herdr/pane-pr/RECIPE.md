# Pane PR

A pane header that knows about pull requests. On a Claude Code pane it shows a
PR button; one click asks the agent to commit, push and open a PR. Once the
branch has a PR, the button turns into its number and CI state, and Merge and
Clean up buttons appear when they apply.

![Pane PR](preview.png)

## What you see

One row per pane, 12px text, the theme's `background` with a 1px `border` line
on the side facing the terminal. Left to right, 8px apart, 10px side padding:

- The program's icon, 14px, in `dim` when the icon is tintable.
- The name: the agent's or shell's program name, else the terminal title, else
  "shell". Medium weight, `foreground`, cut off at 260px.
- The folder, `dim`, with the home folder shown as `~`. It takes the remaining
  width and is cut off when it doesn't fit.
- The agent's status (see below).
- On Claude Code panes: the PR button or the PR badge, then Merge, then Clean up.
- While the mouse is over the header: split right, split down, zoom or unzoom,
  close. 14px icons with 3px padding.

Buttons are 20px high, 11px text, a 13px icon and a label, `dim`, with a
`hover` background and `foreground` text under the mouse.

## How it behaves

Agent status: working shows a 12px spinner in `working`; blocked shows a
"Needs you" pill (18px high, 10.5px semibold, `blocked` text on `blocked` at
15% opacity); done shows a 7px dot in `done`; idle shows nothing.

A click on the header focuses the pane. Button clicks don't.

**PR** (no PR for the branch yet) types "Commit any remaining work, push the
branch and open a PR." into the pane's agent.

**PR badge** (the branch has a PR): `#<number>` and one state, the first that
applies: merged (`done`), closed (`dim`), conflict (`blocked`), CI failed
(`blocked`), CI running (`working`, with a 10px spinner while the PR is open),
CI ✓ (`done`). Its tooltip is "Open PR #n on GitHub" and a click opens the PR
in the browser.

**Merge** shows when the PR is open, CI passed and GitHub says it is
mergeable. It types "Merge PR #n with a merge commit." into the agent.

**Clean up** shows when the PR is merged, the pane's folder is in a linked git
worktree and no other pane is in that worktree. It asks the agent to remove
the worktree and delete the local branch if nothing would be lost, and to stop
and say so otherwise.

A prompt that could not be sent raises an error toast, "<label> prompt not sent".

## Built from

A clone of the shipped `pane` mod (`mod.json`: `"place": "none"`,
`cloned_from` `pane`), used as a pane header in a personal layout:
`"header": {"content": {"mod": "pane-pr"}, ...}`. Props from the app:
`{ pane, terminal }`.

- `herdr`: `panes`, `props`, `run`, `theme`, `home`, `layout`, `hc`, `exec`,
  `notify`, `checking`.
- Commands: `pane.focus`, `pane.split` (`direction` right or down),
  `pane.zoom`, `pane.close`.
- A Claude Code pane is one with `app === "claude-code"` and a `terminal`.
- Prompts go out with `hc(["send", terminal, text])`. They are the constants
  `PR_PROMPT`, `MERGE_PROMPT` and `CLEANUP_PROMPT` at the top of `main.js`.
- The PR comes from
  `gh pr view <branch> --json number,state,url,mergeable,statusCheckRollup`,
  run in the pane's folder when its folder or branch changes and every 45
  seconds. Never for `main`, `master`, `develop` or `dev`.
- CI state over `statusCheckRollup`, per check: a conclusion or state of
  FAILURE, ERROR, CANCELLED, TIMED_OUT, ACTION_REQUIRED or STARTUP_FAILURE is
  failed; a status other than COMPLETED, or a state of PENDING or EXPECTED, is
  running; anything else passed. One failed check makes the PR failed, else
  one running check makes it running. No checks counts as passed.
- The linked worktree comes from
  `git rev-parse --path-format=absolute --show-toplevel --git-dir --git-common-dir`:
  the top folder when the git dir and the common dir differ. Asked only once
  the PR is merged.
- The PR opens with `open <url>`, only for URLs starting `https://github.com/`.
- The border is on top when the layout's pane header has `position: "bottom"`,
  else on the bottom.
- Art: `pr.svg`, `merge.svg`, `cleanup.svg`, `split-right.svg`,
  `split-down.svg`, `zoom.svg`, `unzoom.svg`, `close.svg` in the mod's folder;
  the spinner is the shipped `mods/workspace-chrome/spinner.svg`.

## Watch out

- It runs programs: `gh`, `git` and `open`, and through `gh` it reaches GitHub.
  Without a logged-in `gh` the PR button stays and nothing else shows.
- `open` is the macOS command. On Linux the badge click does nothing.
- One lookup at a time per pane (a `busy` flag), and none while
  `checking()` is true, so `herdr-app check` starts no timer and no programs.
- The lookup is keyed by `<cwd>|<branch>`. Without that, every render would
  start `gh`.
- Every button click must stop propagation, or it also focuses the pane.
- Merge and Clean up only ask the agent. The mod never merges or deletes
  anything itself.
- Shipped layouts can't take a new header; clone one first
  (`herdr-app do layout.clone --name main --as main-cc`).

## Done when

- `herdr-app check` passes for `pane-pr`.
- A shell pane shows icon, name and folder, and no PR button.
- A Claude Code pane on a feature branch without a PR shows PR; a click types
  the prompt into that pane.
- With an open PR the badge shows its number and CI state, and a click opens it.
- With CI passed and no conflict, Merge shows.
- After the merge, in a worktree no other pane uses, Clean up shows.
- On `main` the PR button stays as it is and `gh` is not run.
