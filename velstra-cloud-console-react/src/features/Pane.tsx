// The chrome of everything that opens beside a board — an object, its edit
// form, a new one: a way back, the header sheet with the name and what can be
// done to it, and the page under it. It slides in from the side it lives on.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { useId } from "react";
import { ArrowLeft, RefreshCw, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { href } from "@/app/router";
import { Pressed } from "./Pressed";
import type { Collection } from "@/lib/schema";

export function Pane({ coll, title, sub, status, actions, summary, onClose, onRefresh, children }: {
  coll: Collection; title: string; sub?: string; status?: React.ReactNode; actions?: React.ReactNode;
  summary?: React.ReactNode; onClose: () => void;
  /** Re-read the object. Offered only on a phone, where the pane has the
   *  screen to itself; beside the board, the board's Refresh re-reads both. */
  onRefresh?: () => unknown;
  children: React.ReactNode;
}) {
  return (
    <div className="animate-arrive-right flex h-full min-h-0 flex-col bg-canvas">
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 pt-3 pb-8 md:px-6 md:pt-4">
        <div className="mb-3 flex items-center gap-2">
          <a href={href({ view: "board", coll: coll.id })} className={cn(surface.link, "inline-flex min-h-8 items-center gap-1.5 rounded-sm text-ui")}>
            <ArrowLeft className="size-4" aria-hidden="true" />Back to {coll.title}
          </a>
          <span className="ml-auto flex items-center gap-1">
            {onRefresh && <Pressed size="icon-sm" variant="ghost" className="md:hidden" aria-label="Refresh" title="Refresh" busyLabel="Refreshing…" onPress={onRefresh}><RefreshCw /></Pressed>}
            <Button size="icon-sm" variant="ghost" aria-label="Close" onClick={onClose}><X /></Button>
          </span>
        </div>
        <header className={cn(surface.sheet, "px-5 py-4")}>
          {/* One row from md up: the title gives way (it truncates, with the
              full name in the line under it) before the actions ever wrap.
              On a phone the actions go under the title. */}
          <div className="flex flex-wrap items-start gap-x-4 gap-y-3 md:flex-nowrap">
            <div className="min-w-0 basis-full md:basis-auto md:flex-1">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                <h2 className="min-w-0 truncate text-heading leading-tight font-semibold tracking-title text-primary">{title}</h2>
                {status}
              </div>
              {sub && <p className="mt-1 truncate font-mono text-xs text-muted" title={sub}>{sub}</p>}
            </div>
            {actions && <div className="flex flex-wrap items-center gap-1.5 md:shrink-0 md:flex-nowrap">{actions}</div>}
          </div>
          {summary && <dl className="mt-4 grid grid-cols-[repeat(auto-fill,minmax(9.5rem,1fr))] gap-x-5 gap-y-3 border-t border-subtle pt-4">{summary}</dl>}
        </header>
        <div className="mt-4 grid gap-4">{children}</div>
      </div>
    </div>
  );
}

/** One fact in the header's summary. */
export function Fact({ label, children, mono }: { label: string; children: React.ReactNode; mono?: boolean }) {
  return (
    <div className="min-w-0">
      <dt className={surface.metaKey}>{label}</dt>
      <dd className={cn(surface.metaValue, "mt-0.5 truncate", mono && "font-mono text-ui")}>{children}</dd>
    </div>
  );
}

/** A titled sheet inside a pane. */
export function Section({ label, sub, aside, children, flush }: { label: string; sub?: string; aside?: React.ReactNode; children: React.ReactNode; flush?: boolean }) {
  const id = useId();
  return (
    <section className={surface.sheet} aria-labelledby={id}>
      <div className={cn(surface.sheetHead, "min-h-11 py-2.5")}>
        <div className="min-w-0">
          <h3 id={id} className={cn(surface.sheetTitle, "text-sm")}>{label}</h3>
          {sub && <p className="text-xs text-muted">{sub}</p>}
        </div>
        {aside}
      </div>
      <div className={flush ? undefined : cn(surface.sheetBody, "py-4")}>{children}</div>
    </section>
  );
}
