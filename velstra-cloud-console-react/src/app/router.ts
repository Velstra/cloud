// Where you are, in the URL. `#/overview`, `#/c/instances`, `#/c/instances/db-1`,
// `#/c/instances/db-1/edit`, `#/c/instances/new`. A link you can send someone.

import { useSyncExternalStore } from "react";

export type Route =
  | { view: "overview" }
  | { view: "map" }
  // One's own account. Not a board: `users` is the cell's collection of
  // everybody, which a customer neither sees nor should, and their own account
  // is not a screenful of other people filtered down to one.
  | { view: "me" }
  // What this project used, for a month. Not a board: the readings are the
  // evidence and have one; this is the sum, which the API computes.
  | { view: "spend" }
  | { view: "board"; coll: string; id?: string; mode?: "edit" | "new" };

/** A malformed escape (`%E0%A4%A`) is read as written rather than thrown
 *  from inside a render. */
const decode = (part: string) => { try { return decodeURIComponent(part); } catch { return part; } };

export function parse(hash: string): Route {
  const parts = hash.replace(/^#\/?/, "").split("/").filter(Boolean).map(decode);
  if (parts[0] === "c" && parts[1]) {
    const coll = parts[1];
    if (parts[2] === "new") return { view: "board", coll, mode: "new" };
    if (parts[2]) return { view: "board", coll, id: parts[2], mode: parts[3] === "edit" ? "edit" : undefined };
    return { view: "board", coll };
  }
  if (parts[0] === "map") return { view: "map" };
  if (parts[0] === "me") return { view: "me" };
  if (parts[0] === "spend") return { view: "spend" };
  return { view: "overview" };
}

export const href = (r: Route) =>
  r.view === "overview" ? "#/overview" : r.view === "map" ? "#/map" : r.view === "me" ? "#/me" : r.view === "spend" ? "#/spend"
    : `#/c/${r.coll}${r.mode === "new" ? "/new" : r.id ? "/" + encodeURIComponent(r.id) + (r.mode === "edit" ? "/edit" : "") : ""}`;

/** The longest a cross-fade waits for the new screen before it gives up and
 *  fades to whatever is there. */
const SETTLE_MS = 300;

export const stillMotion = () => matchMedia("(prefers-reduced-motion: reduce)").matches ||
  document.documentElement.dataset.motion === "reduced";

/// Move, through a cross-fade where the browser can: the old screen is not
/// yanked out from under the pointer. The transition's "after" picture is
/// taken once the hash has changed and React has drawn the new screen — not
/// the instant the hash is written, which would fade the old screen into
/// itself. Skipped when motion is reduced.
export const go = (r: Route) => {
  const next = href(r);
  const doc = document as Document & { startViewTransition?: (cb: () => Promise<void>) => Transition };
  if (stillMotion() || !doc.startViewTransition || location.hash === next) { location.hash = next; return; }
  const t = doc.startViewTransition(() => new Promise<void>((done) => {
    const give = setTimeout(done, SETTLE_MS);
    addEventListener("hashchange", () => requestAnimationFrame(() => { clearTimeout(give); done(); }), { once: true });
    location.hash = next;
  }));
  // A second navigation inside the cross-fade skips the first one, which
  // rejects its promises. The navigation itself still happened; only the
  // animation was dropped, and that is not an error worth surfacing.
  for (const p of [t.ready, t.finished, t.updateCallbackDone]) p.catch(() => {});
};

type Transition = { ready: Promise<void>; finished: Promise<void>; updateCallbackDone: Promise<void> };

/** Route a plain click on an in-console link through `go`, so a link gets the
 *  same cross-fade as a button. Modified clicks (new tab, new window) are the
 *  browser's. */
export function routeLinks() {
  const on = (e: MouseEvent) => {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    const a = (e.target as Element | null)?.closest?.("a[href^='#/']");
    if (!a || a.getAttribute("target")) return;
    // Only a link that names a route of this console; anything else under
    // "#/" keeps the browser's own behaviour instead of becoming the overview.
    const to = parse(a.getAttribute("href") ?? "");
    if (to.view === "overview" && !/^#\/?(overview)?$/.test(a.getAttribute("href") ?? "")) return;
    e.preventDefault();
    go(to);
  };
  addEventListener("click", on);
  return () => removeEventListener("click", on);
}

export function useRoute(): Route {
  const hash = useSyncExternalStore(
    (l) => { addEventListener("hashchange", l); return () => removeEventListener("hashchange", l); },
    () => location.hash,
    () => location.hash,
  );
  return parse(hash);
}
