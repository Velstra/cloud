// What a project may use and what it has used, read from `:explainQuota` —
// which also says the one thing a limit table never does: the largest guest
// that could actually start now, and what bounds it.

import { useEffect, useState } from "react";
import { call } from "@/api/transport";
import { bytes, humanise } from "@/lib/model";
import { useStore } from "@/app/store";
import { levelOf, share } from "@/lib/level";
import { Legend, Meter, Ring } from "./Gauge";

type Dim = { name: string; used: number; limit: number; left: number | null; unlimited: boolean; exhausted: boolean };
type Largest = { none: boolean; vcpus?: number; memoryMib?: number; memoryLimitedBy?: string; vcpusLimitedBy?: string };
type Answer = { dimensions: Dim[]; largestStartable?: Largest };

const fmt = (name: string, n: number) => name === "memoryMib" ? bytes(n * 1024 * 1024) : name === "volumeGib" ? bytes(n * 1024 ** 3) : String(n);
const label = (name: string) => ({ memoryMib: "Memory", volumeGib: "Volume space", floatingIps: "Public IPs", loadBalancers: "Load balancers", vcpus: "vCPU" } as Record<string, string>)[name] ?? humanise(name);

export function useQuota(project: string) {
  const who = useStore((s) => s.who);
  const [result, setResult] = useState<{ who: typeof who; project: string; q: Answer | null; err: string } | null>(null);
  const canReadProject = !!who?.cellAdmin || (who?.capabilities
    ? !!who.capabilities[project]?.projects?.includes("read")
    : !!who?.projects?.[project] && ["viewer", "operator", "editor", "admin"].includes(who.projects[project]));
  useEffect(() => {
    if (!project || project === "*") return;
    if (!canReadProject) return;
    let active = true;
    call("explainQuota", "GET", `/api/v1/projects/${encodeURIComponent(project)}:explainQuota`)
      .then((answer) => { if (active) setResult({ who, project, q: answer, err: "" }); })
      .catch((e) => { if (active) setResult({ who, project, q: null, err: (e as Error).message }); });
    return () => { active = false; };
  }, [project, who, canReadProject]);
  const current = result?.who === who && result.project === project;
  return {
    q: current ? result.q : null,
    err: !canReadProject && project && project !== "*" ? "Project limits are not available to this role." : current ? result.err : "",
  };
}

/** The three a person sizes a guest by, drawn as rings; the rest as meters. */
const RINGS = ["instances", "vcpus", "memoryMib"];
const COMPACT_METERS = ["volumeGib"];

export function QuotaBars({ q, compact }: { q: Answer; compact?: boolean }) {
  const project = useStore((s) => s.project);
  const rings = q.dimensions.filter((d) => RINGS.includes(d.name));
  const meters = q.dimensions.filter((d) => !RINGS.includes(d.name) && (!compact || COMPACT_METERS.includes(d.name)));
  const l = q.largestStartable;
  const value = (d: Dim) => d.unlimited ? `${fmt(d.name, d.used)} · no limit` : `${fmt(d.name, d.used)} / ${fmt(d.name, d.limit)}`;
  return (
    <div className="grid gap-5">
      {rings.length > 0 && (
        <div className="grid grid-cols-[repeat(auto-fit,minmax(12.5rem,1fr))] gap-5">
          {rings.map((d) => {
            const pct = share(d.used, d.limit, d.unlimited);
            return <Ring key={d.name} id={`${project}:${d.name}`} label={label(d.name)} pct={pct} level={levelOf(pct, d.exhausted)} value={value(d)}
              caption={d.unlimited ? "No limit set" : d.exhausted ? "Limit reached" : d.left != null ? `${fmt(d.name, d.left)} left` : ""} />;
          })}
        </div>
      )}
      {meters.length > 0 && (
        <div className="grid grid-cols-1 gap-x-8 gap-y-3.5 md:grid-cols-2">
          {meters.map((d) => {
            const pct = share(d.used, d.limit, d.unlimited);
            return <Meter key={d.name} id={`${project}:${d.name}`} label={label(d.name)} pct={pct} level={levelOf(pct, d.exhausted)} value={value(d)} />;
          })}
        </div>
      )}
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-[var(--border-subtle)] pt-3.5">
        {l ? (
          <p className={`text-[13px] ${l.none ? "font-medium text-[var(--err)]" : "text-[var(--text-secondary)]"}`}>
            {l.none ? "Nothing more could start right now." : <>Largest guest that could start now: <span className="font-mono font-medium text-[var(--text-primary)]">{l.vcpus} vCPU · {bytes((l.memoryMib ?? 0) * 1024 * 1024)}</span>{l.memoryLimitedBy ? ` — memory limited by the ${l.memoryLimitedBy}` : ""}{l.vcpusLimitedBy && l.vcpusLimitedBy !== l.memoryLimitedBy ? `, vCPU by the ${l.vcpusLimitedBy}` : ""}.</>}
          </p>
        ) : <span />}
        <Legend />
      </div>
    </div>
  );
}

export function Quota({ project }: { project: string }) {
  const who = useStore((s) => s.who);
  const { q, err } = useQuota(project);
  if (err) return <p className="banner" data-tone="failing">{err}</p>;
  if (!q) return <p className="text-[13px] text-[var(--text-muted)]" role="status">Reading…</p>;
  return (
    <div className="grid gap-3">
      <QuotaBars q={q} />
      <p className="text-xs text-[var(--text-muted)]">
        {who?.cellAdmin ? "Limits are set under Edit; zero means no limit." : "Limits are the cell's to set — ask your operator for more room."}
      </p>
    </div>
  );
}
