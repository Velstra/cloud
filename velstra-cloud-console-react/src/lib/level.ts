// How full a limit is, in the three words every gauge uses.

/** From this share used, a gauge warns. */
export const WARN_AT = 80;

export type Level = "normal" | "warning" | "full" | "none";

/** `none` when there is no limit to measure against. */
export const levelOf = (pct: number | null, exhausted = false): Level =>
  pct == null ? "none" : exhausted || pct >= 100 ? "full" : pct >= WARN_AT ? "warning" : "normal";

/** A share of a limit, or null when the limit is absent or unlimited. */
export const share = (used: number, limit: number | undefined, unlimited = false): number | null =>
  unlimited || !limit ? null : (used / limit) * 100;
