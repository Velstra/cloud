// The attention inbox: everything the last sweep found unsettled, worst
// first — and, as loudly, what the sweep could not read. A missing or
// truncated collection keeps the inbox from ever saying "all clear".

import { useEffect, useState } from "react";
import { Bell, RefreshCw } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { attentionName, nameOf, verdict } from "@/lib/model";
import { collection, routeId } from "@/lib/schema";
import { href } from "@/app/router";
import { useStore } from "@/app/store";
import { OPEN_INBOX, useAttention } from "@/app/attention";
import { State } from "@/features/State";

export function Inbox({ onSweep }: { onSweep: () => void }) {
  const project = useStore((s) => s.project);
  const { inventory, attention, incomplete, failing } = useAttention();
  const [open, setOpen] = useState(false);
  useEffect(() => {
    const on = () => setOpen(true);
    addEventListener(OPEN_INBOX, on); return () => removeEventListener(OPEN_INBOX, on);
  }, []);
  const failedCollections = Object.keys(inventory.missing);
  const inboxLabel = !inventory.sweptAt ? "Attention inbox, checking resource status"
    : incomplete ? (attention.length ? `${attention.length} objects need attention; inventory incomplete` : "Attention inbox, inventory incomplete")
    : `${attention.length} objects need attention`;

  return (
    <Popover open={open} onOpenChange={setOpen}>
      <Tooltip>
        <TooltipTrigger render={<PopoverTrigger render={<Button size="icon" variant="ghost" aria-label={inboxLabel} className="relative" />} />}>
          <Bell className="size-[18px]" />
          {attention.length > 0 && (
            <span key={attention.length} aria-hidden="true"
              className="ticked absolute top-0.5 right-0.5 grid h-4 min-w-4 place-items-center rounded-full px-1 text-[10px] leading-none font-semibold tabular-nums text-white ring-2 ring-[var(--header)]"
              style={{ background: failing ? "var(--err-dot)" : "var(--warn-dot)" }}>{attention.length > 99 ? "99+" : attention.length}</span>
          )}
          {incomplete && !attention.length && (
            <span aria-hidden="true" className="absolute top-1 right-1 grid size-3.5 place-items-center rounded-full text-[10px] leading-none font-bold text-white ring-2 ring-[var(--header)]" style={{ background: "var(--warn-dot)" }}>!</span>
          )}
        </TooltipTrigger>
        <TooltipContent>Attention inbox</TooltipContent>
      </Tooltip>
      <PopoverContent align="end" className="w-[min(26rem,calc(100vw-1.5rem))] gap-0 p-0">
        <div className="flex items-center justify-between gap-3 border-b border-[var(--border-subtle)] py-2 pr-2 pl-4">
          <span className="text-[13px] font-semibold">
            {!inventory.sweptAt ? "Checking resource status" : attention.length ? `${attention.length} need attention` : incomplete ? "Some resources could not be checked" : "No resources need attention"}
          </span>
          <Button size="sm" variant="ghost" onClick={onSweep}><RefreshCw className="size-3.5" />Refresh</Button>
        </div>
        {!inventory.sweptAt && <p role="status" className="px-4 py-3 text-[13px] text-[var(--text-muted)]">Checking resources…</p>}
        {incomplete && (
          <div role="status" className="border-b border-[var(--border-subtle)] bg-[var(--warn-soft)] px-4 py-2.5 text-[12.5px]">
            {attention.length > 0 && <p className="mb-1 text-[var(--text-secondary)]">Some resources could not be checked.</p>}
            {[...new Set([...failedCollections, ...inventory.truncated])].map((id) => (
              <a key={id} href={href({ view: "board", coll: id })} className="flex items-center justify-between gap-3 py-1 hover:underline">
                <span>{collection(id)?.title ?? id}</span>
                <span className="font-medium text-[var(--warn)]">{failedCollections.includes(id) ? "Unavailable" : "Partial results"}</span>
              </a>
            ))}
          </div>
        )}
        {inventory.sweptAt > 0 && !attention.length && !incomplete && (
          <p className="px-4 py-6 text-center text-[13px] text-[var(--text-muted)]">Everything the inventory reads has settled.</p>
        )}
        {attention.length > 0 && (
          <ul className="max-h-[24rem] overflow-y-auto overscroll-contain py-1">
            {attention.slice(0, 60).map(({ coll, r }) => {
              const v = verdict(r, coll);
              return (
                <li key={nameOf(r)}>
                  <a href={href({ view: "board", coll: coll.id, id: routeId(coll, r, project) })} onClick={() => setOpen(false)}
                    className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 px-4 py-2 transition-colors duration-[var(--dur-fast)] hover:bg-[var(--sheet-hover)]">
                    <span className="min-w-0">
                      <span className="block truncate text-[13px] font-medium text-[var(--text-primary)]">{attentionName(r, coll)}</span>
                      <span className="block truncate text-xs text-[var(--text-muted)]">{coll.singular}{v.detail ? ` · ${v.detail}` : ""}</span>
                    </span>
                    <State of={r} coll={coll} />
                  </a>
                </li>
              );
            })}
          </ul>
        )}
      </PopoverContent>
    </Popover>
  );
}
