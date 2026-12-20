// The verdict, as a word and a dot. Colour is never the only carrier — the
// word says it — and a dot that pulses is one whose object is being worked
// on right now. Nothing else on the page pulses.

import { verdict, type Resource } from "@/lib/model";
import { syncOf } from "@/lib/sync";
import type { Collection } from "@/lib/schema";

const DOT: Record<string, string> = {
  settled: "var(--ok-dot)", drifting: "var(--warn-dot)", action: "var(--warn-dot)", failing: "var(--err-dot)",
};

export function State({ of, coll, detail }: { of: Resource; coll?: Collection; detail?: boolean }) {
  const v = verdict(of, coll);
  const visual = v.tone ?? v.kind;
  const dot = DOT[visual];
  const tone = visual === "failing" ? "var(--err)" : visual === "unreported" || visual === "deleting" ? "var(--text-secondary)" : "var(--text-primary)";
  return (
    <span className="inline-flex items-center gap-[7px] text-[13px] font-medium whitespace-nowrap" style={{ color: tone }}>
      <span className={"size-[7px] shrink-0 rounded-full" + (v.busy ? " breathing" : "")}
        style={dot ? { background: dot } : { boxShadow: "inset 0 0 0 1.5px var(--neutral-dot)" }} aria-hidden="true" />
      {v.word}
      {detail && v.reason && <span className="font-normal text-[var(--text-muted)]">· {v.reason}</span>}
    </span>
  );
}

export function Sync({ of, disagree }: { of: Resource; disagree: number }) {
  const s = syncOf(of, disagree);
  const color = s.tone === "diverged" ? "var(--err)" : s.tone === "pending" ? "var(--warn)" : "var(--text-secondary)";
  return (
    <span className="inline-flex min-w-0 flex-col leading-tight" title={s.detail || undefined}>
      <span className={`truncate text-[12.5px] ${s.tone === "diverged" ? "font-medium" : ""}`} style={{ color }}>{s.word}</span>
      {s.detail && <span className="truncate font-mono text-xs text-[var(--text-muted)]">{s.detail}</span>}
    </span>
  );
}
