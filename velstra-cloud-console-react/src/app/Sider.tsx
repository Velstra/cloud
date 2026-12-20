// The sider: graphite, grouped by what a thing is, the current collection
// filled with the accent. It folds to a strip of icons on a desk and becomes
// a drawer on a phone — the same console, not a lesser one: somebody woken at
// three in the morning has a phone, and "cordon this node" is four taps or it
// is a drive to a desk.

import { createElement, useRef, useState } from "react";
import { ChevronRight, Search, X } from "lucide-react";
import { cva } from "class-variance-authority";
import { cn } from "@/lib/cn";
import { useCan } from "@/lib/iam";
import { verdict } from "@/lib/model";
import { collection } from "@/lib/schema";
import { href, useRoute } from "@/app/router";
import { setState, useStore } from "@/app/store";
import { groupIcons, iconOf, pageIcons } from "@/app/icons";
import { railGroups, viewOf } from "@/app/view";
import { useAttention } from "@/app/attention";
import { Mark } from "@/components/brand/Mark";
import type { Census } from "@/app/Shell";

/** What a group shows before "More": the collections people open daily. */
const PRIMARY = new Set(["instances", "image-families", "volumes", "ceph-clusters", "pools", "networks", "subnets", "security-groups", "nodes", "maintenance", "projects", "users", "audit", "usage"]);
/** Groups that start folded: records and access are visited, not watched. */
const FOLDED_BY_DEFAULT = ["Records", "Access", "Usage"];

type Tone = "failing" | "drifting";

export function Sider({ census, open, onClose }: { census: Census; open: boolean; onClose: () => void }) {
  const route = useRoute();
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const can = useCan();
  const collapsed = useStore((s) => s.railCollapsed);
  const compactPref = useStore((s) => s.railCompact);
  const { attention, failing } = useAttention();
  const navInput = useRef<HTMLInputElement>(null);
  const [navQuery, setNavQuery] = useState("");
  const [more, setMore] = useState<Record<string, boolean>>({});
  // The drawer is always full width: a folded strip on a phone would be a
  // drawer of unlabelled icons.
  const compact = compactPref && !open;
  const current = route.view === "board" ? collection(route.coll) : undefined;
  const platform = !!who?.cellAdmin && viewOf(project) === "platform";

  return (
    <aside
      id="rail"
      data-open={open}
      data-compact={compact}
      aria-label="Navigation"
      className={`flex shrink-0 flex-col overflow-hidden bg-sider text-sider-text max-md:fixed max-md:transition-transform max-md:duration-base max-md:ease-settle max-md:inset-y-0 max-md:left-0 max-md:z-40 max-md:w-[min(var(--sider-w),85vw)] max-md:-translate-x-full max-md:data-[open=true]:translate-x-0 max-md:data-[open=true]:shadow-overlay md:transition-[width] md:duration-base md:ease-settle ${compact ? "md:w-sider-compact" : "md:w-sider"}`}
    >
      <div className="flex h-header shrink-0 items-center gap-2 border-b border-sider-border pr-2 pl-4">
        <a href={href({ view: "overview" })} className="flex min-w-0 items-center gap-2.5 overflow-hidden whitespace-nowrap text-white" aria-label="Velstra Cloud, overview">
          <Mark className="size-6 shrink-0 text-mark-base" />
          <span className={`text-title tracking-title transition-opacity duration-fast ${compact ? "opacity-0" : ""}`}><span className="font-semibold">Velstra</span> <span className="font-normal text-sider-text">Cloud</span></span>
        </a>
        <button onClick={onClose} aria-label="Close the navigation" className="ml-auto grid size-9 place-items-center rounded-sm text-sider-text hover:bg-sider-hover md:hidden"><X className="size-4" /></button>
      </div>

      {!compact && (
        <div className="shrink-0 px-3 pt-3 pb-2">
          <p className="px-1 pb-2 text-xs text-sider-muted">{platform ? "Platform administration" : "Project workspace"}</p>
          <div className="relative">
            <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-sider-muted" aria-hidden="true" />
            <input ref={navInput} aria-label="Filter navigation" value={navQuery} onChange={(e) => setNavQuery(e.target.value)} placeholder="Find a section"
              className="h-8 w-full rounded-sm border border-sider-control bg-sider-field pr-8 pl-8 text-base text-white outline-none placeholder:text-sider-muted focus-visible:border-accent-text md:text-ui" />
            {navQuery && (
              <button aria-label="Clear navigation filter" onClick={() => { setNavQuery(""); navInput.current?.focus(); }}
                className="absolute top-1/2 right-1 grid size-6 -translate-y-1/2 place-items-center rounded-xs text-sider-muted hover:text-white"><X className="size-3.5" /></button>
            )}
          </div>
        </div>
      )}

      {/* A link followed from in here closes the drawer, on the click that
          caused it rather than on the route it produced — and a *link* rather
          than any click, because folding a group open is not leaving. */}
      <nav className="min-h-0 flex-1 overflow-x-hidden overflow-y-auto overscroll-contain pb-6 sider-scroll"
        onClick={(e) => { if ((e.target as HTMLElement).closest("a")) onClose(); }}>
        <TopLink compact={compact} icon={pageIcons.overview} active={route.view === "overview"} to={href({ view: "overview" })} label="Overview"
          badge={attention.length ? <Count n={attention.length} tone={failing ? "failing" : "drifting"} onAccent={route.view === "overview"} /> : null} />
        <TopLink compact={compact} icon={pageIcons.map} active={route.view === "map"} to={href({ view: "map" })} label="Map" />
        {railGroups(!!who?.cellAdmin, project).map((g) => {
          const items = g.items.filter((c) => (who?.cellAdmin || (c.scope === "project" && can("read", c))) && (!navQuery || c.title.toLowerCase().includes(navQuery.toLowerCase())));
          const hasSpend = g.items.some((c) => c.id === "usage");
          if (!items.length) return null;
          const isOpen = compact || !!navQuery || !(collapsed[g.name] ?? FOLDED_BY_DEFAULT.includes(g.name));
          const expanded = compact || !!navQuery || (more[g.name] ?? items.some((c) => c.id === current?.id && !PRIMARY.has(c.id)));
          const shown = expanded ? items : items.filter((c) => PRIMARY.has(c.id));
          const unsettled = items.reduce((n, c) => n + (census[c.id]?.unsettled.length ?? 0), 0);
          return (
            <div key={g.name} className={compact ? "mt-1 border-t border-sider-border pt-1" : ""}>
              {!compact && (
                <button aria-expanded={isOpen} onClick={() => setState({ railCollapsed: { ...collapsed, [g.name]: isOpen } })} className={siderTop({ compact })}>
                  <GroupGlyph group={g.items[0].group} />
                  <span className="flex-1">{g.name}</span>
                  {!isOpen && unsettled > 0 && <Count n={unsettled} tone="drifting" />}
                  <ChevronRight data-chevron className="size-3.5 text-sider-muted transition-transform duration-base ease-settle [[aria-expanded=true]>&]:rotate-90" aria-hidden="true" />
                </button>
              )}
              {/* A group folds by its rows, so the list is seen to go. */}
              <div className={cn("grid grid-rows-[1fr] transition-[grid-template-rows] duration-base ease-settle *:min-h-0 *:overflow-hidden", !isOpen && "grid-rows-[0fr]")}><div>
                <div className={compact ? "" : "bg-sider-sub py-1"}>
                  {shown.map((c) => {
                    const seen = census[c.id]; const un = seen?.unsettled.length ?? 0;
                    const tone: Tone = seen?.unsettled.some((r) => verdict(r, c).kind === "failing") ? "failing" : "drifting";
                    return (
                      <SubLink key={c.id} compact={compact} id={c.id} active={current?.id === c.id} to={href({ view: "board", coll: c.id })} label={c.title}
                        badge={un ? <Count n={un} tone={tone} /> : seen ? <span className="font-mono text-tag text-sider-muted">{seen.total}</span> : null} />
                    );
                  })}
                  {!compact && !navQuery && items.some((c) => !PRIMARY.has(c.id)) && (
                    <button aria-expanded={expanded} onClick={() => setMore((old) => ({ ...old, [g.name]: !expanded }))}
                      className="flex min-h-8 w-full items-center pl-10.5 text-left text-xs text-sider-muted hover:text-white">
                      {expanded ? "Show less" : `More (${items.length - shown.length})`}
                    </button>
                  )}
                  {/* The bill belongs with the readings it is summed from. It
                      is not a collection, so the schema cannot put it here. */}
                  {hasSpend && <SubLink compact={compact} id="spend" active={route.view === "spend"} to={href({ view: "spend" })} label="Spend" />}
                </div>
              </div></div>
            </div>
          );
        })}
      </nav>
    </aside>
  );
}

// The sider's rows: a group or top-level entry, and a collection under it.
// The current page is filled; a sub-entry also carries a rule on its right
// edge. A hover answers only where the row is not already the current one.
const SIDER_ROW = "text-sider-text transition-colors duration-fast ease-enter hover:not-aria-[current=page]:bg-sider-hover hover:not-aria-[current=page]:text-sider-active";
const siderTop = cva(`flex w-full items-center gap-2.5 text-left text-sm font-medium ${SIDER_ROW} aria-[current=page]:bg-accent aria-[current=page]:text-sider-active`, {
  variants: { compact: { false: "min-h-9.5 pr-3.5 pl-4", true: "min-h-10 justify-center" } },
});
const siderLink = cva([
  `relative flex items-center gap-2.5 text-ui ${SIDER_ROW}`,
  "aria-[current=page]:bg-sider-selected aria-[current=page]:font-medium aria-[current=page]:text-sider-active",
  "aria-[current=page]:after:absolute aria-[current=page]:after:inset-y-0 aria-[current=page]:after:right-0 aria-[current=page]:after:bg-accent-text",
].join(" "), {
  variants: { compact: { false: "min-h-8.5 pr-3.5 pl-10.5 aria-[current=page]:after:w-0.75", true: "min-h-10 justify-center aria-[current=page]:after:w-0.5" } },
});

function GroupGlyph({ group }: { group: string }) {
  return createElement(groupIcons[group] ?? ChevronRight, { className: "size-4.25 shrink-0 text-sider-muted", strokeWidth: 1.75, "aria-hidden": true });
}

function TopLink({ active, to, label, badge, compact, icon: Icon }: { active: boolean; to: string; label: string; badge?: React.ReactNode; compact: boolean; icon: React.ComponentType<{ className?: string; strokeWidth?: number }> }) {
  return (
    <a href={to} aria-current={active ? "page" : undefined} title={compact ? label : undefined} aria-label={compact ? label : undefined} className={siderTop({ compact })}>
      <Icon className={`size-4.25 shrink-0 ${active ? "" : "text-sider-muted"}`} strokeWidth={1.75} />
      {!compact && <><span className="flex-1">{label}</span>{badge}</>}
    </a>
  );
}

function SubLink({ id, active, to, label, badge, compact }: { id: string; active: boolean; to: string; label: string; badge?: React.ReactNode; compact: boolean }) {
  return (
    <a href={to} aria-current={active ? "page" : undefined} title={compact ? label : undefined} aria-label={compact ? label : undefined} className={siderLink({ compact })}>
      {compact ? createElement(id === "spend" ? pageIcons.spend : iconOf(id), { className: "size-4.25", strokeWidth: 1.75 }) : <><span className="flex-1 truncate">{label}</span>{badge}</>}
    </a>
  );
}

/** Signal colours tuned for the graphite sider (≥ 4.5:1 on it). */
const ON_SIDER: Record<Tone, string> = { failing: "text-sider-failing", drifting: "text-sider-drifting" };
const DOT: Record<Tone, string> = { failing: "bg-err-dot", drifting: "bg-warn-dot" };

function Count({ n, tone, onAccent }: { n: number; tone: Tone; onAccent?: boolean }) {
  return (
    <span key={n} className={cn("animate-tick inline-flex items-center gap-1.5 font-mono text-tag font-medium", onAccent ? "text-white" : ON_SIDER[tone])}>
      <span className={cn("size-1.5 rounded-full", DOT[tone])} aria-hidden="true" />{n}
    </span>
  );
}
