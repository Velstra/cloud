// Where the objects on screen live, as their own metadata says — the region
// and cell the API placed them in. Never guessed: an inventory whose objects
// carry no placement has no place to show.

import { useMemo } from "react";
import { useCensus } from "@/app/census";

export function usePlaces(): string[] {
  const { rows } = useCensus();
  return useMemo(() => {
    const seen = new Set<string>();
    for (const list of Object.values(rows)) for (const r of list ?? []) {
      const p = r.meta?.placement;
      if (p?.cell) seen.add(p.region ? `${p.region} · ${p.cell}` : p.cell);
    }
    return [...seen];
  }, [rows]);
}
