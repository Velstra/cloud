// What this project used, for the month.
//
// The API has summed it all along — `projects/{p}:explainUsage` adds the
// hourly readings the way a bill does — and the only way to it from here was
// a generic "Explain usage" button on a *project's* detail, which is an
// operator screen. A customer, whose bill it is, had no route to it at all.
//
// Two things this screen does that a flat key/value dump cannot. It picks the
// month, because the API takes one and only this month was ever visible. And
// it puts `hours` next to `hoursInMonthSoFar`, which is the one thing the
// answer says about its own trustworthiness: a cell that was down took no
// readings, and those hours are missing from the sum rather than invented. Two
// unrelated rows in a table hide exactly that.

import { useEffect, useState } from "react";
import { call, ApiError } from "@/api/transport";
import { useStore } from "@/app/store";
import { ALL } from "@/lib/schema";
import { bytes, number } from "@/lib/model";

type Usage = {
  month: string;
  hours: number;
  hoursInMonthSoFar: number;
  vcpuHours: number;
  memoryGibHours: number;
  volumeGibHours: number;
  instanceHours: number;
  floatingIpHours: number;
  loadBalancerHours: number;
  deviceHours: number;
  snapshotGibHours: number;
  backupGibHours: number;
  rxBytes: number;
  txBytes: number;
};

/** The last twelve months, newest first, as the API spells them. */
function months(): string[] {
  const out: string[] = [];
  const d = new Date();
  for (let i = 0; i < 12; i++) {
    out.push(`${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, "0")}`);
    d.setMonth(d.getMonth() - 1);
  }
  return out;
}

export function Spend() {
  const project = useStore((s) => s.project);
  const choices = months();
  const [month, setMonth] = useState(choices[0]);
  const [u, setU] = useState<Usage | null>(null);
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(true);

  useEffect(() => {
    if (!project || project === ALL) { setLoading(false); return; }
    setLoading(true); setError("");
    call("explainUsage", "GET", `/api/v1/projects/${encodeURIComponent(project)}:explainUsage`, { month })
      .then((x) => setU(x))
      .catch((e) => { setU(null); setError(e instanceof ApiError ? e.message : String(e)); })
      .finally(() => setLoading(false));
  }, [project, month]);

  if (!project || project === ALL) {
    return (
      <SpendFrame project={null}>
        <div className="sheet"><div className="sheet-body grid justify-items-center gap-1 py-12 text-center">
          <p className="text-[14px] font-medium text-[var(--text-primary)]">Choose a project to see its spend</p>
          <p className="text-[13px] text-[var(--text-muted)]">A bill is per project. Pick one in the project selector at the top.</p>
        </div></div>
      </SpendFrame>
    );
  }

  // Every hour the month has held so far that took no reading. The gap is the
  // headline, not a footnote: it is what says whether the rest is complete.
  const missing = u ? Math.max(0, u.hoursInMonthSoFar - u.hours) : 0;
  const complete = u ? u.hoursInMonthSoFar === 0 || u.hours >= u.hoursInMonthSoFar : false;

  const lines: [string, string, string][] = u ? [
    ["Guests", `${number(u.instanceHours)} hours`, "one guest running for one hour is one"],
    ["vCPU", `${number(u.vcpuHours)} hours`, "vCPUs summed hour by hour"],
    ["Memory", `${number(u.memoryGibHours)} GiB-hours`, ""],
    ["Volumes", `${number(u.volumeGibHours)} GiB-hours`, "what was provisioned, not what was written"],
    ["Snapshots", `${number(u.snapshotGibHours)} GiB-hours`, ""],
    ["Backups", `${number(u.backupGibHours)} GiB-hours`, ""],
    ["Public addresses", `${number(u.floatingIpHours)} hours`, "held, whether or not anything used them"],
    ["Load balancers", `${number(u.loadBalancerHours)} hours`, ""],
    ["Passed-through devices", `${number(u.deviceHours)} hours`, ""],
    ["Traffic in", bytes(u.rxBytes), "summed, never differenced — a gap is a gap, not a spike"],
    ["Traffic out", bytes(u.txBytes), ""],
  ] : [];

  return (
    <SpendFrame project={project} aside={
      <label className="flex items-center gap-2 text-[13px] text-[var(--text-secondary)]">
        Month
        <select value={month} onChange={(e) => setMonth(e.target.value)}
          className="h-8 rounded-[4px] border border-[var(--border-control)] bg-[var(--input-bg)] px-2 font-mono text-[13px] tabular-nums text-[var(--text-primary)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--accent)]">
          {choices.map((m) => <option key={m} value={m}>{m}</option>)}
        </select>
      </label>
    }>
      {loading && <p className="shimmer rounded-[4px] px-3 py-2 text-[13px] text-[var(--text-muted)]">Adding it up…</p>}
      {error && <p className="banner" data-tone="failing">{error}</p>}

      {u && (
        <>
          <p className="banner" data-tone={complete ? "settled" : "drifting"}>
            {complete
              ? `${number(u.hours)} of ${number(u.hoursInMonthSoFar)} hours read — the month is complete so far.`
              : `${number(u.hours)} of ${number(u.hoursInMonthSoFar)} hours read. ${number(missing)} ${missing === 1 ? "hour" : "hours"} took no reading, so those are missing from every number below rather than estimated.`}
          </p>

          <section className="sheet" aria-labelledby="spend-lines">
            <div className="sheet-head"><h2 id="spend-lines" className="sheet-title">Usage for <span className="font-mono">{month}</span></h2></div>
            <table className="w-full text-[13px]">
              <tbody>
                {lines.map(([label, value, note]) => (
                  <tr key={label} className="border-t border-[var(--border-subtle)] first:border-t-0">
                    <td className="px-5 py-2.5 align-top text-[var(--text-primary)]">
                      {label}
                      {note && <div className="text-xs text-pretty text-[var(--text-muted)]">{note}</div>}
                    </td>
                    <td className="px-5 py-2.5 text-right align-top font-mono tabular-nums text-[var(--text-primary)]">{value}</td>
                  </tr>
                ))}
              </tbody>
            </table>
            <p className="border-t border-[var(--border-subtle)] bg-[var(--sheet-subtle)] px-5 py-3 text-xs text-pretty text-[var(--text-muted)]">
              Each reading is one hour at what the reading says — the same arithmetic a bill uses.
              The readings themselves are on the Usage board.
            </p>
          </section>
        </>
      )}
    </SpendFrame>
  );
}

/** The page around the bill: crumbs, title, and the month picker beside it. */
function SpendFrame({ project, aside, children }: { project: string | null; aside?: React.ReactNode; children: React.ReactNode }) {
  return (
    <div className="arrive-up mx-auto grid max-w-3xl gap-4 px-4 py-5 md:px-6 md:py-6">
      <header className="flex flex-wrap items-end justify-between gap-3">
        <div className="min-w-0">
          <p className="crumbs mb-1">{project ? <>Project / <span className="font-mono">{project}</span></> : "Usage"}</p>
          <h1 className="page-title">Spend</h1>
          {project && <p className="mt-1 text-[13px] text-pretty text-[var(--text-secondary)]">What <span className="font-mono">{project}</span> used, summed from the hourly readings.</p>}
        </div>
        {aside}
      </header>
      {children}
    </div>
  );
}
