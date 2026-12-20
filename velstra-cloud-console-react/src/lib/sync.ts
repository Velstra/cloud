// Whether the system has caught up with the last thing asked of an object.

import type { Resource } from "./model";

export type SyncTone = "ok" | "pending" | "diverged" | "unknown";

/** Whether the system has caught up with the last thing asked of it: the
 *  generation the object is at against the one its controller last saw, and
 *  whether every requested value matches its observed one. Unknown when the
 *  object does not report a generation — never "in sync" by default. */
export function syncOf(r: Resource, disagree: number): { tone: SyncTone; word: string; detail: string } {
  const gen = Number(r.meta.generation ?? NaN);
  const obs = r.status?.observedGeneration;
  if (!Number.isFinite(gen) || obs === undefined || obs === null) return { tone: "unknown", word: "Not reported", detail: "" };
  const seen = Number(obs);
  const detail = `gen ${gen} / observed ${seen}`;
  if (seen < gen) return { tone: "pending", word: "Pending", detail };
  if (disagree > 0) return { tone: "diverged", word: `${disagree} ${disagree === 1 ? "value differs" : "values differ"}`, detail };
  return { tone: "ok", word: "In sync", detail };
}

