// The attention inbox: everything the last sweep found unsettled, worst
// first — and, as loudly, what the sweep could not read. A missing or
// truncated collection keeps the inbox from ever saying "all clear".

import { cn } from "@/lib/cn";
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
          <Bell className="size-4.5" />
          {attention.length > 0 && (
            <span key={attention.length} aria-hidden="true"
              className={cn("animate-tick absolute top-0.5 right-0.5 grid h-4 min-w-4 place-items-center rounded-full px-1 text-2xs leading-none font-semibold tabular-nums text-white ring-2 ring-header", failing ? "bg-err-dot" : "bg-warn-dot")}>{attention.length > 99 ? "99+" : attention.length}</span>
          )}
          {incomplete && !attention.length && (
            <span aria-hidden="true" className="absolute top-1 right-1 grid size-3.5 place-items-center rounded-full text-2xs leading-none font-bold text-white ring-2 ring-header bg-warn-dot">!</span>
          )}
        </TooltipTrigger>
        <TooltipContent>Attention inbox</TooltipContent>
      </Tooltip>
      <PopoverContent align="end" className="w-[min(26rem,calc(100vw-1.5rem))] gap-0 p-0">
        <div className="flex items-center justify-between gap-3 border-b border-subtle py-2 pr-2 pl-4">
          <span className="text-ui font-semibold">
            {!inventory.sweptAt ? "Checking resource status" : attention.length ? `${attention.length} need attention` : incomplete ? "Some resources could not be checked" : "No resources need attention"}
          </span>
          <Button size="sm" variant="ghost" onClick={onSweep}><RefreshCw className="size-3.5" />Refresh</Button>
        </div>
        {!inventory.sweptAt && <p role="status" className="px-4 py-3 text-ui text-muted">Checking resources…</p>}
        {incomplete && (
          <div role="status" className="border-b border-subtle bg-warn-soft px-4 py-2.5 text-ui">
            {attention.length > 0 && <p className="mb-1 text-secondary">Some resources could not be checked.</p>}
            {[...new Set([...failedCollections, ...inventory.truncated])].map((id) => (
              <a key={id} href={href({ view: "board", coll: id })} className="flex items-center justify-between gap-3 py-1 hover:underline">
                <span>{collection(id)?.title ?? id}</span>
                <span className="font-medium text-warn">{failedCollections.includes(id) ? "Unavailable" : "Partial results"}</span>
              </a>
            ))}
          </div>
        )}
        {inventory.sweptAt > 0 && !attention.length && !incomplete && (
          <p className="px-4 py-6 text-center text-ui text-muted">Everything the inventory reads has settled.</p>
        )}
        {attention.length > 0 && (
          <ul className="max-h-[24rem] overflow-y-auto overscroll-contain py-1">
            {attention.slice(0, 60).map(({ coll, r }) => {
              const v = verdict(r, coll);
              return (
                <li key={nameOf(r)}>
                  <a href={href({ view: "board", coll: coll.id, id: routeId(coll, r, project) })} onClick={() => setOpen(false)}
                    className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-x-3 px-4 py-2 transition-colors duration-fast hover:bg-sheet-hover">
                    <span className="min-w-0">
                      <span className="block truncate text-ui font-medium text-primary">{attentionName(r, coll)}</span>
                      <span className="block truncate text-xs text-muted">{coll.singular}{v.detail ? ` · ${v.detail}` : ""}</span>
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
