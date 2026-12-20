// Convergence as a process, not a word: what was asked at which generation,
// what has been observed, and what each condition said and when. Read left
// to right, it is the object's story so far.

import { cn } from "@/lib/cn";
import { ago, verdict, type Resource, type Verdict } from "@/lib/model";
import type { Collection } from "@/lib/schema";

// What the timeline concludes, in the verdict's colours. `deleting` has no
// colour of its own: it inherits the text and shows no dot.
const VERDICT_TEXT: Record<Verdict, string> = {
  settled: "text-settled", drifting: "text-drifting", failing: "text-failing", action: "text-warn", unreported: "text-muted", deleting: "",
};
const VERDICT_DOT: Record<Verdict, string> = {
  settled: "bg-ok-dot", drifting: "bg-warn-dot", failing: "bg-err-dot", action: "bg-warn-dot", unreported: "bg-line-strong", deleting: "",
};

export function Timeline({ r, coll }: { r: Resource; coll: Collection }) {
  const v = verdict(r, coll);
  const gen = Number(r.meta.generation ?? 0);
  const obs = Number(r.status?.observedGeneration ?? 0);
  const conds = (r.status?.conditions ?? []) as { kind: string; status: string; reason?: string; message?: string; lastTransition?: number; observedGeneration?: number }[];

  // `dot` is the step's marker: a ring in the tone, filled unless nothing was seen.
  const steps: { label: string; sub?: string; dot: string; when?: number }[] = [
    { label: `Asked · generation ${gen}`, sub: r.meta.createdAt ? `created ${ago(r.meta.createdAt)}` : undefined, dot: "border-accent bg-accent" },
    obs
      ? { label: `Observed · generation ${obs}`, sub: obs < gen ? `${gen - obs} behind` : "caught up", dot: obs < gen ? "border-warn-dot bg-warn-dot" : "border-muted bg-muted" }
      : { label: "Observed · nothing yet", sub: "no agent has reported", dot: "border-line-strong bg-sheet" },
    ...conds.map((c) => ({
      label: `${c.kind} · ${c.status}`,
      sub: [c.reason, c.lastTransition ? ago(c.lastTransition) : ""].filter(Boolean).join(" · "),
      dot: c.status === "True" ? "border-ok-dot bg-ok-dot" : c.status === "False" ? "border-err-dot bg-err-dot" : "border-warn-dot bg-warn-dot",
      when: c.lastTransition,
    })),
  ];

  return (
    <ol className="relative grid gap-0 pl-4" aria-label="Convergence so far">
      <span className="absolute left-1.25 top-2 bottom-2 w-px bg-line" aria-hidden />
      {steps.map((s, i) => (
        <li key={i} className="relative py-1.5 text-xs">
          <span className={cn("absolute -left-4 top-2.25 size-2.75 rounded-full border-2", s.dot)} aria-hidden />
          <div className="text-primary">{s.label}</div>
          {s.sub && <div className="text-muted">{s.sub}</div>}
        </li>
      ))}
      <li className={cn("relative py-1.5 text-xs font-medium", VERDICT_TEXT[v.kind])}>
        <span className={cn("absolute -left-4 top-2.25 size-2.75 rounded-full", VERDICT_DOT[v.kind])} aria-hidden />
        So: {v.word.toLowerCase()}{v.reason ? ` — ${v.reason}` : ""}
      </li>
    </ol>
  );
}
