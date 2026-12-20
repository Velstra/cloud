// Rings and meters: how much of a limit is used. They fill once, the first
// time a given gauge appears in this session; a refresh moves the arc to its
// new value without replaying the fill, so motion means "arrived", not
// "re-read". Colour follows the share used — accent, then warning from 80 %,
// then full — and the number beside it always says the same in words.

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

const COLOUR: Record<Level, string> = {
  normal: "var(--accent)", warning: "var(--warn-dot)", full: "var(--err-dot)", none: "var(--neutral-dot)",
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
          <circle cx={size / 2} cy={size / 2} r={RING_R} fill="none" stroke="var(--ring-track)" strokeWidth={RING_STROKE} />
          {pct != null && (
            <circle className="ring-arc" data-arrive={first || undefined} cx={size / 2} cy={size / 2} r={RING_R} fill="none"
              stroke={COLOUR[level]} strokeWidth={RING_STROKE} strokeLinecap="round"
              strokeDasharray={RING_C} strokeDashoffset={RING_C * (1 - shown / 100)}
              style={{ "--ring-c": `${RING_C}` } as React.CSSProperties} />
          )}
        </svg>
        <span className="absolute inset-0 grid place-items-center text-[13px] font-semibold tabular-nums text-[var(--text-primary)]">
          {pct == null ? "∞" : `${Math.round(shown)}%`}
        </span>
      </div>
      <div className="min-w-0">
        <p className="text-[13px] font-medium text-[var(--text-secondary)]">{label}</p>
        <p className="font-mono text-[13px] whitespace-nowrap text-[var(--text-primary)]">{value}</p>
        <p className="text-xs text-[var(--text-muted)]">{caption}</p>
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
      <div className="flex flex-wrap items-baseline justify-between gap-x-3 text-[13px]">
        <span className={hideLabel ? "sr-only" : "text-[var(--text-secondary)]"}>{label}</span>
        <span className={`font-mono text-[12.5px] ${level === "full" ? "text-[var(--err)]" : "text-[var(--text-primary)]"}`}>{value}</span>
      </div>
      <div role="meter" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={pct ?? undefined}
        aria-valuetext={pct == null ? "No limit" : `${Math.round(shown)} percent`}
        className="h-1.5 overflow-hidden rounded-full bg-[var(--ring-track)]">
        {pct != null && <div className="meter-fill h-full rounded-full transition-[width] duration-[var(--dur-slow)] ease-[var(--ease-settle)]" data-arrive={first || undefined}
          style={{ width: `${shown}%`, background: COLOUR[level] }} />}
      </div>
    </div>
  );
}

export function Legend() {
  return (
    <ul className="flex flex-wrap gap-x-4 gap-y-1 text-xs text-[var(--text-muted)]" aria-label="Legend">
      {([["normal", "Normal"], ["warning", `Warning ≥ ${WARN_AT}%`], ["full", "Full"]] as const).map(([k, word]) => (
        <li key={k} className="inline-flex items-center gap-1.5"><span className="size-2 rounded-full" style={{ background: COLOUR[k] }} aria-hidden="true" />{word}</li>
      ))}
    </ul>
  );
}
