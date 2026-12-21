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

/** Scroll the element with `data-rec-id={id}` into view and flash it. */
export function flashRow(id: string) {
  const el = document.querySelector<HTMLElement>(`[data-rec-id="${CSS.escape(id)}"]`);
  if (!el) return false;
  el.scrollIntoView({ behavior: "smooth", block: "center" });
  el.classList.remove("just-done");
  // Restart the animation even when the same row flashes twice.
  void el.offsetWidth;
  el.classList.add("just-done");
  setTimeout(() => el.classList.remove("just-done"), 2600);
  return true;
}
