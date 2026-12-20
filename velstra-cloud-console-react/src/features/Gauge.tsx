// Rings and meters: how much of a limit is used. They fill once, the first
// time a given gauge appears in this session; a refresh moves the arc to its
// new value without replaying the fill, so motion means "arrived", not
// "re-read". Colour follows the share used — accent, then warning from 80 %,
// then full — and the number beside it always says the same in words.

import { cn } from "@/lib/cn";
import { useState } from "react";
import { WARN_AT, type Level } from "@/lib/level";

const RING_R = 30;
const RING_STROKE = 7;
const RING_C = 2 * Math.PI * RING_R;

/** Gauges that have already arrived, by key, for this page load. */
const arrived = new Set<string>();

/** True on a gauge's first render in this session, false after. Read once
 *  and kept, so the same mount keeps its answer through re-renders. */
function useFirstArrival(key: string) {
  const [first] = useState(() => {
    const was = arrived.has(key);
    arrived.add(key);
    return !was;
  });
  return first;
}

const FILL: Record<Level, string> = {
  normal: "bg-accent", warning: "bg-warn-dot", full: "bg-err-dot", none: "bg-neutral-dot",
};
const STROKE: Record<Level, string> = {
  normal: "stroke-accent", warning: "stroke-warn-dot", full: "stroke-err-dot", none: "stroke-neutral-dot",
};

export function Ring({ id, label, pct, level, value, caption }: {
  id: string; label: string; pct: number | null; level: Level; value: React.ReactNode; caption: React.ReactNode;
}) {
  const first = useFirstArrival(`ring:${id}`);
  const shown = Math.max(0, Math.min(100, pct ?? 0));
  const size = (RING_R + RING_STROKE) * 2;
  return (
    <div className="flex min-w-0 items-center gap-3.5">
      <div role="meter" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct ?? undefined}
        aria-valuetext={pct == null ? "No limit" : `${Math.round(shown)} percent`} className="relative shrink-0" style={{ width: size, height: size }}>
        <svg viewBox={`0 0 ${size} ${size}`} className="-rotate-90" width={size} height={size} aria-hidden="true">
          <circle className="stroke-ring-track" cx={size / 2} cy={size / 2} r={RING_R} fill="none" strokeWidth={RING_STROKE} />
          {pct != null && (
            <circle className={cn("transition-[stroke-dashoffset] duration-slow ease-settle data-arrive:animate-ring-fill", STROKE[level])} data-arrive={first || undefined} cx={size / 2} cy={size / 2} r={RING_R} fill="none"
              strokeWidth={RING_STROKE} strokeLinecap="round"
              strokeDasharray={RING_C} strokeDashoffset={RING_C * (1 - shown / 100)}
              style={{ "--ring-c": `${RING_C}` } as React.CSSProperties} />
          )}
        </svg>
        <span className="absolute inset-0 grid place-items-center text-ui font-semibold tabular-nums text-primary">
          {pct == null ? "∞" : `${Math.round(shown)}%`}
        </span>
      </div>
      <div className="min-w-0">
        <p className="text-ui font-medium text-secondary">{label}</p>
        <p className="font-mono text-ui whitespace-nowrap text-primary">{value}</p>
        <p className="text-xs text-muted">{caption}</p>
      </div>
    </div>
  );
}

export function Meter({ id, label, pct, level, value, hideLabel }: {
  id: string; label: string; pct: number | null; level: Level; value: React.ReactNode; hideLabel?: boolean;
}) {
  const first = useFirstArrival(`meter:${id}`);
  const shown = Math.max(0, Math.min(100, pct ?? 0));
  return (
    <div className="grid min-w-0 gap-1.5">
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 text-ui">
        <span className={hideLabel ? "sr-only" : "text-secondary"}>{label}</span>
        <span className={`font-mono text-ui ${level === "full" ? "text-err" : "text-primary"}`}>{value}</span>
      </div>
      <div role="meter" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct ?? undefined}
        aria-valuetext={pct == null ? "No limit" : `${Math.round(shown)} percent`}
        className="h-1.5 overflow-hidden rounded-full bg-ring-track">
        {pct != null && <div className={cn("h-full origin-left rounded-full transition-[width] duration-slow ease-settle data-arrive:animate-meter-fill", FILL[level])} data-arrive={first || undefined}
          style={{ width: `${shown}%` }} />}
      </div>
    </div>
  );
}

export function Legend() {
  return (
    <ul className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-muted" aria-label="Legend">
      {([["normal", "Normal"], ["warning", `Warning ≥ ${WARN_AT}%`], ["full", "Full"]] as const).map(([k, word]) => (
        <li key={k} className="inline-flex items-center gap-1.5"><span className={cn("size-2 rounded-full", FILL[k])} aria-hidden="true" />{word}</li>
      ))}
    </ul>
  );
}
