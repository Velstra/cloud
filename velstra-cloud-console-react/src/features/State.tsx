// The verdict, as a word and a dot. Colour is never the only carrier — the
// word says it — and a dot that pulses is one whose object is being worked
// on right now. Nothing else on the page pulses.

import { cn } from "@/lib/cn";
import { verdict, type Resource } from "@/lib/model";
import { syncOf } from "@/lib/sync";
import type { Collection } from "@/lib/schema";

const DOT: Record<string, string> = {
  settled: "bg-ok-dot", drifting: "bg-warn-dot", action: "bg-warn-dot", failing: "bg-err-dot",
};

export function State({ of, coll, detail }: { of: Resource; coll?: Collection; detail?: boolean }) {
  const v = verdict(of, coll);
  const visual = v.tone ?? v.kind;
  const dot = DOT[visual];
  const tone = visual === "failing" ? "text-err" : visual === "unreported" || visual === "deleting" ? "text-secondary" : "text-primary";
  return (
    <span className={cn("inline-flex items-center gap-1.75 text-ui font-medium whitespace-nowrap", tone)}>
      <span className={cn("size-1.75 shrink-0 rounded-full", dot ?? "inset-ring-[1.5px] inset-ring-neutral-dot", v.busy && "breathing")} aria-hidden="true" />
      {v.word}
      {detail && v.reason && <span className="font-normal text-muted">· {v.reason}</span>}
    </span>
  );
}

export function Sync({ of, disagree }: { of: Resource; disagree: number }) {
  const s = syncOf(of, disagree);
  const color = s.tone === "diverged" ? "text-err font-medium" : s.tone === "pending" ? "text-warn" : "text-secondary";
  return (
    <span className="inline-flex min-w-0 flex-col leading-tight" title={s.detail || undefined}>
      <span className={cn("truncate text-ui", color)}>{s.word}</span>
      {s.detail && <span className="truncate font-mono text-xs text-muted">{s.detail}</span>}
    </span>
  );
}
