// The palette (⌘K): anything by name — collections, objects, actions, the
// places you were. Objects are searched against the live API, per collection
// the query could mean, so it reaches an instance that is not on the current
// board.

import { useEffect, useState } from "react";
import { Clock, Contrast, LayoutDashboard, Moon, Plus, Receipt, Rows3, Sun, UserRound, Wind, Workflow } from "lucide-react";
import {
  CommandDialog, CommandEmpty, CommandGroup, CommandInput, CommandItem, CommandList, CommandSeparator,
} from "@/components/ui/command";
import { useCan } from "@/lib/iam";
import { listEvery } from "@/lib/listing";
import { idOf, nameOf, type Resource } from "@/lib/model";
import { collection, navigable, routeId, type Collection } from "@/lib/schema";
import { go, useRoute } from "@/app/router";
import { setState, useStore } from "@/app/store";
import { iconOf } from "@/app/icons";
import { State } from "@/features/State";
import type { Census } from "@/app/Shell";

const SEARCH_MIN = 2;
const SEARCH_COLLECTIONS = 12;
const PER_COLLECTION = 4;
const FOUND_MAX = 12;

export function Palette({ open, onOpenChange, census }: { open: boolean; onOpenChange: (o: boolean) => void; census: Census }) {
  const can = useCan();
  const recents = useStore((s) => s.recents);
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const [q, setQ] = useState("");
  const [found, setFound] = useState<{ coll: Collection; r: Resource }[]>([]);
  const route = useRoute();

  useEffect(() => {
    if (!open || q.trim().length < SEARCH_MIN) { setFound([]); return; }
    let live = true;
    const targets = navigable(!!who?.cellAdmin).filter((c) => c.condition !== "" && (who?.cellAdmin || c.scope !== "project" || !who?.capabilities || !!who.capabilities[project]?.[c.id]?.includes("read"))).slice(0, SEARCH_COLLECTIONS);
    Promise.all(targets.map((c) =>
      listEvery(c, project).then((a) =>
        a.rows.filter((r: Resource) => idOf(r).toLowerCase().includes(q.toLowerCase())).slice(0, PER_COLLECTION).map((r: Resource) => ({ coll: c, r })))
        .catch(() => []),
    )).then((all) => { if (live) setFound(all.flat().slice(0, FOUND_MAX)); });
    return () => { live = false; };
  }, [q, open, who, project]);

  const run = (fn: () => void) => { fn(); onOpenChange(false); setQ(""); };
  const current = route.view === "board" ? collection(route.coll) : undefined;
  const Count = ({ children }: { children: React.ReactNode }) =>
    <span className="ml-auto text-xs tabular-nums text-[var(--text-muted)]">{children}</span>;

  return (
    <CommandDialog open={open} onOpenChange={onOpenChange} title="Jump" description="Collections, objects and actions, by name">
      <CommandInput placeholder="Where to, or what to do…" value={q} onValueChange={setQ} />
      <CommandList>
        <CommandEmpty>Nothing by that name.</CommandEmpty>
        {found.length > 0 && (
          <CommandGroup heading="Objects">
            {found.map(({ coll, r }) => {
              const Icon = iconOf(coll.id);
              return (
                <CommandItem key={nameOf(r)} value={`${coll.id}/${idOf(r)}`} onSelect={() => run(() => go({ view: "board", coll: coll.id, id: routeId(coll, r, project) }))}>
                  <Icon /><span className="truncate font-mono text-[12.5px]">{coll.id}/{idOf(r)}</span><span className="ml-auto"><State of={r} coll={coll} /></span>
                </CommandItem>
              );
            })}
          </CommandGroup>
        )}
        {recents.length > 0 && !q && (
          <CommandGroup heading="Recent">
            {recents.map((ref) => {
              const [c, id] = ref.split("/");
              return <CommandItem key={ref} value={"recent " + ref} onSelect={() => run(() => go({ view: "board", coll: c, id }))}><Clock /><span className="truncate font-mono text-[12.5px]">{ref}</span></CommandItem>;
            })}
          </CommandGroup>
        )}
        <CommandGroup heading="Actions">
          {current?.creatable && can("write", current) && <CommandItem value={`new ${current.singular}`} onSelect={() => run(() => go({ view: "board", coll: current.id, mode: "new" }))}><Plus />New {current.singular}</CommandItem>}
          <CommandItem value="theme dark" onSelect={() => run(() => setState({ theme: "dark" }))}><Moon />Appearance: dark</CommandItem>
          <CommandItem value="theme light" onSelect={() => run(() => setState({ theme: "light" }))}><Sun />Appearance: light</CommandItem>
          <CommandItem value="theme system" onSelect={() => run(() => setState({ theme: "system" }))}><Contrast />Appearance: follow the system</CommandItem>
          <CommandItem value="density compact" onSelect={() => run(() => setState({ density: "compact" }))}><Rows3 />Compact rows</CommandItem>
          <CommandItem value="density comfortable" onSelect={() => run(() => setState({ density: "comfortable" }))}><Rows3 />Comfortable rows</CommandItem>
          <CommandItem value="motion reduced" onSelect={() => run(() => setState({ motion: "reduced" }))}><Wind />Motion: reduced</CommandItem>
          <CommandItem value="motion auto" onSelect={() => run(() => setState({ motion: "auto" }))}><Wind />Motion: as the system says</CommandItem>
        </CommandGroup>
        <CommandSeparator />
        <CommandGroup heading="Go to">
          <CommandItem value="overview" onSelect={() => run(() => go({ view: "overview" }))}><LayoutDashboard />Overview</CommandItem>
          <CommandItem value="spend" onSelect={() => run(() => go({ view: "spend" }))}><Receipt />Spend</CommandItem>
          <CommandItem value="account" onSelect={() => run(() => go({ view: "me" }))}><UserRound />Your account</CommandItem>
          <CommandItem value="map topology network" onSelect={() => run(() => go({ view: "map" }))}><Workflow />Map</CommandItem>
          {navigable(!!who?.cellAdmin).filter((c) => who?.cellAdmin || c.scope !== "project" || can("read", c)).map((c) => {
            const Icon = iconOf(c.id);
            return (
              <CommandItem key={c.id} value={`${c.title} ${c.group}`} onSelect={() => run(() => go({ view: "board", coll: c.id }))}>
                <Icon />{c.title}<Count>{c.group}{census[c.id] ? ` · ${census[c.id].total}` : ""}</Count>
              </CommandItem>
            );
          })}
        </CommandGroup>
      </CommandList>
    </CommandDialog>
  );
}
