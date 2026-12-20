// What needs a person: every object the last inventory sweep found
// unsettled, worst first, and whether the sweep itself was whole. The inbox,
// the sider and the overview all read it from here, so they cannot disagree.

import { useMemo } from "react";
import { verdict, VERDICT_ORDER, type Resource, type Verdict } from "@/lib/model";
import { SCHEMA, type Collection } from "@/lib/schema";
import { useCensus, whole } from "@/app/census";

/** Ask the shell to open the inbox — the overview's "View all" does. */
export const OPEN_INBOX = "velstra:open-inbox";
export const openInbox = () => dispatchEvent(new Event(OPEN_INBOX));

export function useAttention() {
  const inventory = useCensus();
  const attention = useMemo(() => {
    const out: { coll: Collection; r: Resource; kind: Verdict }[] = [];
    for (const c of SCHEMA) {
      if (c.condition === "") continue;
      for (const r of inventory.rows[c.id] ?? []) {
        const kind = verdict(r, c).kind;
        if (kind !== "settled") out.push({ coll: c, r, kind });
      }
    }
    return out.sort((a, b) => VERDICT_ORDER[a.kind] - VERDICT_ORDER[b.kind]);
  }, [inventory]);
  const checked = whole(inventory);
  const incomplete = inventory.sweptAt > 0 && !checked;
  const failing = attention.filter((a) => a.kind === "failing").length;
  return { inventory, attention, checked, incomplete, failing };
}

