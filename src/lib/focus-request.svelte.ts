// One-shot "show me what just finished" hand-off from the Upload dialog to a
// list page. The dialog sets it and navigates; the page takes it once, opens
// the conversation (or scrolls to the note) and flashes the row.

export type FocusPage = "conversations" | "history";

export type FocusRequest = {
  page: FocusPage;
  ids: string[];
  /** Open the item in full (one conversation) rather than only highlight it. */
  open: boolean;
};

class FocusRequestStore {
  req = $state<FocusRequest | null>(null);

  set(r: FocusRequest) {
    this.req = r;
  }

  /** Claim the request if it is for `page`; it is cleared either way. */
  take(page: FocusPage): FocusRequest | null {
    const r = this.req;
    if (!r || r.page !== page) return null;
    this.req = null;
    return r;
  }
}

export const focusRequest = new FocusRequestStore();

/** Scroll the element with `data-rec-id={id}` into view and flash a ring
 *  around it three times.
 *
 *  Done with the Web Animations API, not a CSS class: the cards already carry
 *  a CSS entrance animation, and swapping `animation` in and out through a
 *  class would restart that entrance when the flash ends (the card would
 *  vanish and rise again). */
export function flashRow(id: string) {
  const el = document.querySelector<HTMLElement>(`[data-rec-id="${CSS.escape(id)}"]`);
  if (!el) return false;
  const calm = window.matchMedia?.("(prefers-reduced-motion: reduce)").matches ?? false;
  el.scrollIntoView({ behavior: calm ? "auto" : "smooth", block: "center" });
  const style = getComputedStyle(el);
  const colour = style.getPropertyValue("--convo").trim() || style.getPropertyValue("--accent").trim() || "#ec7c34";
  const ring = `0 0 0 3px ${colour}`;
  if (calm) {
    // No pulsing: one steady ring for two seconds.
    el.animate([{ boxShadow: ring }, { boxShadow: ring }], { duration: 2000 });
  } else {
    el.animate(
      [{ boxShadow: "0 0 0 0 transparent" }, { boxShadow: ring }, { boxShadow: "0 0 0 0 transparent" }],
      { duration: 850, iterations: 3, easing: "ease-in-out" },
    );
  }
  return true;
}
