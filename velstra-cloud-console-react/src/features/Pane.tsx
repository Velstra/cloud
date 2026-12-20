// The chrome of everything that opens beside a board — an object, its edit
// form, a new one: a way back, the header sheet with the name and what can be
// done to it, and the page under it. It slides in from the side it lives on.

import { useId } from "react";
import { ArrowLeft, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { href } from "@/app/router";
import type { Collection } from "@/lib/schema";

export function Pane({ coll, title, sub, status, actions, summary, onClose, children }: {
  coll: Collection; title: string; sub?: string; status?: React.ReactNode; actions?: React.ReactNode;
  summary?: React.ReactNode; onClose: () => void; children: React.ReactNode;
}) {
  return (
    <div className="arrive-right flex h-full min-h-0 flex-col bg-[var(--canvas)]">
      <div className="min-h-0 flex-1 overflow-y-auto overscroll-contain px-4 pt-3 pb-8 md:px-6 md:pt-4">
        <div className="mb-3 flex items-center gap-2">
          <a href={href({ view: "board", coll: coll.id })} className="link inline-flex min-h-8 items-center gap-1.5 rounded-[4px] text-[13px]">
            <ArrowLeft className="size-4" aria-hidden="true" />Back to {coll.title}
          </a>
          <Button size="icon-sm" variant="ghost" className="ml-auto" aria-label="Close" onClick={onClose}><X /></Button>
        </div>
        <header className="sheet px-5 py-4">
          <div className="flex flex-wrap items-start gap-x-4 gap-y-3">
            <div className="min-w-0 flex-[1_1_14rem]">
              <div className="flex flex-wrap items-center gap-x-3 gap-y-1">
                <h2 className="min-w-0 truncate text-[19px] leading-tight font-semibold tracking-[-0.01em] text-[var(--text-primary)]">{title}</h2>
                {status}
              </div>
              {sub && <p className="mt-1 truncate font-mono text-xs text-[var(--text-muted)]" title={sub}>{sub}</p>}
            </div>
            {actions && <div className="flex flex-wrap items-center gap-1.5">{actions}</div>}
          </div>
          {summary && <dl className="mt-4 grid grid-cols-[repeat(auto-fill,minmax(9.5rem,1fr))] gap-x-5 gap-y-3 border-t border-[var(--border-subtle)] pt-4">{summary}</dl>}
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
      <dt className="meta-k">{label}</dt>
      <dd className={`meta-v mt-0.5 truncate ${mono ? "font-mono text-[12.5px]" : ""}`}>{children}</dd>
    </div>
  );
}

/** A titled sheet inside a pane. */
export function Section({ label, sub, aside, children, flush }: { label: string; sub?: string; aside?: React.ReactNode; children: React.ReactNode; flush?: boolean }) {
  const id = useId();
  return (
    <section className="sheet" aria-labelledby={id}>
      <div className="sheet-head min-h-11 py-2.5">
        <div className="min-w-0">
          <h3 id={id} className="sheet-title text-[14px]">{label}</h3>
          {sub && <p className="text-xs text-[var(--text-muted)]">{sub}</p>}
        </div>
        {aside}
      </div>
      <div className={flush ? "" : "sheet-body py-4"}>{children}</div>
    </section>
  );
}
