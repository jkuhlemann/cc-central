// Dock badge: how many agents need you (blocked on a dialog, or done while
// you weren't looking). Herdr already posts the toasts; this keeps the count
// visible when the window is in the background.
import { View, div } from "gpui-kit";
import { agents, setBadge } from "herdr";

export default class AttentionBadge extends View {
  render() {
    // render reruns whenever agents() changes, so no polling
    const n = agents().filter((a) => a.status === "blocked" || a.status === "done").length;
    const text = n ? String(n) : null;
    if (text !== this.shown) {
      this.shown = text;
      setBadge(text);
    }
    return div();
  }

  async close() {
    setBadge(null);
  }
}
