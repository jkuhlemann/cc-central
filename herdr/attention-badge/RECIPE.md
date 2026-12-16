# Attention badge

The number of agents that need you, on Herdr's Dock icon. It counts agents
that are blocked on a dialog or that finished while you weren't looking, so
the count stays visible when the window is in the background.

![Attention badge](preview.png)

## What you see

Nothing in the window: the mod draws an empty block. The Dock icon carries a
badge with the count, and no badge when the count is zero.

## How it behaves

The count is the number of agents whose status is blocked or done. Working and
idle agents don't count. It updates as soon as an agent's status changes.
There is nothing to click, and no keys.

When the mod closes, the badge is cleared.

## Built from

One view in `main.js` and a `mod.json` of `{ "place": "bottom", "size": 1 }`.
In a personal layout it is a block in any column:
`{"id": "attention-badge", "type": "block", "content": {"mod": "attention-badge"}, "size": {"px": 1}}`.

- `herdr`: `agents` and `setBadge`.
- `render` counts `agents()` with status `blocked` or `done`, calls
  `setBadge` with the count as text, or with `null` for zero, and returns an
  empty `div()`.
- `close` calls `setBadge(null)`.

## Watch out

- No timer: `render` runs again whenever `agents()` changes.
- Keep the last text and call `setBadge` only when it changes, or every
  render sets the badge again.
- The block needs some size to be mounted; 1px is enough and stays invisible.
- Shipped layouts can't take new blocks; clone one first
  (`herdr-app do layout.clone --name main --as main-cc`).
- It reads nothing outside Herdr, runs no programs and uses no network.

## Done when

- `herdr-app check` passes for `attention-badge`.
- With one agent waiting on a permission dialog the Dock icon shows 1.
- Once every agent is working or idle the badge is gone.
- Removing the block from the layout clears the badge.
