// The overview's sheets. Every figure on them is read from the inventory
// sweep, the API's own quota answer, or the audit log — a sheet with nothing
// real to show says so instead of showing a placeholder number.

import { useEffect, useMemo, useState } from "react";
import { ArrowUpRight, CheckCircle2, TriangleAlert } from "lucide-react";
import { Button } from "@/components/ui/button";
import { call } from "@/api/transport";
import { useCensus } from "@/app/census";
import { openInbox } from "@/app/attention";
import { href } from "@/app/router";
import { useStore } from "@/app/store";
import { ago, attentionName, bytes, idOf, nameOf, verdict, VERDICT_ORDER, type Resource } from "@/lib/model";
import { SCHEMA, collection, routeId } from "@/lib/schema";
import { levelOf, share } from "@/lib/level";
import { Legend, Meter, Ring } from "./Gauge";
import { State } from "./State";

const ATTENTION_SHOWN = 6;
const HOSTS_SHOWN = 8;
const AUDIT_PAGE = 6;

export function Sheet({ title, aside, children, className = "" }: { title: string; aside?: React.ReactNode; children: React.ReactNode; className?: string }) {
  return (
    <section className={`overview-panel ${className}`}>
      <div className="sheet-head"><h2>{title}</h2>{aside}</div>
      {children}
    </section>
  );
}

export const SheetLink = ({ to, children }: { to: string; children: React.ReactNode }) =>
  <a href={to} className="link inline-flex min-h-7 items-center gap-1 text-[13px]">{children}<ArrowUpRight className="size-3.5" aria-hidden="true" /></a>;

const useLink = () => {
  const project = useStore((s) => s.project);
  return (coll: string, r: Resource) => href({ view: "board", coll, id: routeId(collection(coll)!, r, project) });
};

export function Attention() {
  const { rows, missing, truncated, sweptAt } = useCensus();
  const link = useLink();
  const attention = useMemo(() => SCHEMA.flatMap((coll) => coll.condition === "" ? [] :
    (rows[coll.id] ?? []).filter((r) => verdict(r, coll).kind !== "settled").map((r) => ({ coll, r })))
    .sort((a, b) => VERDICT_ORDER[verdict(a.r, a.coll).kind] - VERDICT_ORDER[verdict(b.r, b.coll).kind]), [rows]);
  const incomplete = Object.keys(missing).length > 0 || truncated.length > 0;
  const calm = sweptAt > 0 && !incomplete && !attention.length;
  return (
    <Sheet title="Needs attention" aside={attention.length > 0 ? <Button size="sm" variant="ghost" onClick={openInbox}>View all</Button> : undefined}>
      <div className="flex items-center gap-3 px-5 py-3.5">
        {calm ? <CheckCircle2 className="size-5 shrink-0 text-[var(--ok)]" aria-hidden="true" /> : <TriangleAlert className={`size-5 shrink-0 ${sweptAt ? "text-[var(--warn)]" : "text-[var(--text-muted)]"}`} aria-hidden="true" />}
        <div className="min-w-0">
          <p className="text-[14px] font-medium">{!sweptAt ? "Checking resources…" : incomplete ? "Some status data is unavailable" : attention.length ? `${attention.length} resources need attention` : "No resource issues reported"}</p>
          <p className="text-xs text-[var(--text-muted)]">{sweptAt ? `Last checked ${ago(sweptAt)}` : "Waiting for the first inventory read"}</p>
        </div>
      </div>
      {incomplete && (
        <p role="status" className="border-t border-[var(--border-subtle)] bg-[var(--warn-soft)] px-5 py-2.5 text-[12.5px] text-[var(--text-primary)]">
          {Object.keys(missing).map((id) => `${collection(id)?.title ?? id}: unavailable`).concat(truncated.map((id) => `${collection(id)?.title ?? id}: partial inventory`)).join(" · ")}
        </p>
      )}
      <ul>
        {attention.slice(0, ATTENTION_SHOWN).map(({ coll, r }) => (
          <li key={nameOf(r)}>
            <a href={link(coll.id, r)} className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-3 border-t border-[var(--border-subtle)] px-5 py-2.5 transition-colors duration-[var(--dur-fast)] hover:bg-[var(--sheet-hover)]">
              <span className="min-w-0">
                <span className="block truncate text-[13.5px] font-medium text-[var(--accent-text)]">{attentionName(r, coll)}</span>
                <span className="block truncate text-xs text-[var(--text-muted)]">{coll.singular} · {verdict(r, coll).detail || "Waiting for an update"}</span>
              </span>
              <State of={r} coll={coll} />
            </a>
          </li>
        ))}
      </ul>
      {attention.length > ATTENTION_SHOWN && <p className="border-t border-[var(--border-subtle)] px-5 py-2.5 text-xs text-[var(--text-muted)]">{attention.length - ATTENTION_SHOWN} more in the attention inbox</p>}
    </Sheet>
  );
}

export function RecentInstances({ canWrite }: { canWrite: boolean }) {
  const { rows, missing, sweptAt } = useCensus();
  const link = useLink();
  const machines = [...(rows.instances ?? [])].sort((a, b) => Number(b.meta.createdAt ?? 0) - Number(a.meta.createdAt ?? 0)).slice(0, ATTENTION_SHOWN);
  return (
    <Sheet title="Instances" aside={<SheetLink to="#/c/instances">View all</SheetLink>}>
      {!sweptAt || missing.instances
        ? <p className="px-5 py-4 text-[13px] text-[var(--text-muted)]">{missing.instances ? "Instances are unavailable. Refresh to retry." : "Loading instances…"}</p>
        : !machines.length
          ? <div className="px-5 py-4"><p className="text-[13px] text-[var(--text-secondary)]">Your first instance starts here.</p>{canWrite && <a className="link mt-1 inline-block text-[13px]" href="#/c/instances/new">Create instance</a>}</div>
          : <ul>{machines.map((r) => (
            <li key={nameOf(r)}>
              <a href={link("instances", r)} className="grid grid-cols-[minmax(0,1fr)_auto] items-center gap-3 border-t border-[var(--border-subtle)] px-5 py-2.5 first:border-t-0 transition-colors duration-[var(--dur-fast)] hover:bg-[var(--sheet-hover)]">
                <span className="min-w-0">
                  <span className="block truncate text-[13.5px] font-medium text-[var(--accent-text)]">{idOf(r)}</span>
                  <span className="font-mono text-xs text-[var(--text-muted)]">{r.spec?.vcpus ?? "—"} vCPU · {bytes(Number(r.spec?.memoryMib ?? 0) * 1024 ** 2)}</span>
                </span>
                <State of={r} coll={collection("instances")} />
              </a>
            </li>
          ))}</ul>}
    </Sheet>
  );
}

/** Allocated against capacity, summed over the hosts that report both. A
 *  host that reports neither is counted aloud, not as zero. */
export function CellCapacity() {
  const { rows, missing, sweptAt } = useCensus();
  const nodes = rows.nodes ?? [];
  const sum = (k: string) => nodes.reduce((acc, n) => {
    const cap = Number(n.status?.capacity?.[k]); const used = Number(n.status?.allocated?.[k] ?? 0);
    return Number.isFinite(cap) && cap > 0 ? { cap: acc.cap + cap, used: acc.used + used, hosts: acc.hosts + 1 } : acc;
  }, { cap: 0, used: 0, hosts: 0 });
  const cpu = sum("vcpus"); const mem = sum("memoryMib");
  const silent = nodes.length - Math.max(cpu.hosts, mem.hosts);
  const body = !sweptAt ? <p className="text-[13px] text-[var(--text-muted)]" role="status">Reading hosts…</p>
    : missing.nodes ? <p className="text-[13px] text-[var(--text-muted)]">Hosts are unavailable, so capacity is unknown.</p>
    : !cpu.hosts && !mem.hosts ? <p className="text-[13px] text-[var(--text-muted)]">{nodes.length ? "No host has reported its capacity yet." : "No hosts reported."}</p>
    : <div className="grid gap-5">
      <div className="grid grid-cols-[repeat(auto-fit,minmax(12.5rem,1fr))] gap-5">
        {cpu.hosts > 0 && <Ring id="cell:vcpus" label="vCPU allocated" pct={share(cpu.used, cpu.cap)} level={levelOf(share(cpu.used, cpu.cap))} value={`${cpu.used} / ${cpu.cap}`} caption={`across ${cpu.hosts} ${cpu.hosts === 1 ? "host" : "hosts"}`} />}
        {mem.hosts > 0 && <Ring id="cell:memory" label="Memory allocated" pct={share(mem.used, mem.cap)} level={levelOf(share(mem.used, mem.cap))} value={`${bytes(mem.used * 1024 ** 2)} / ${bytes(mem.cap * 1024 ** 2)}`} caption={`across ${mem.hosts} ${mem.hosts === 1 ? "host" : "hosts"}`} />}
      </div>
      <div className="flex flex-wrap items-center justify-between gap-3 border-t border-[var(--border-subtle)] pt-3.5">
        <p className="text-[13px] text-[var(--text-secondary)]">{silent > 0 ? `${silent} ${silent === 1 ? "host has" : "hosts have"} not reported capacity and ${silent === 1 ? "is" : "are"} not counted.` : "Every host reported its capacity."}</p>
        <Legend />
      </div>
    </div>;
  return <Sheet title="Cell capacity" aside={<SheetLink to="#/c/nodes">Manage hosts</SheetLink>}><div className="sheet-body">{body}</div></Sheet>;
}

export function Hypervisors() {
  const { rows, missing } = useCensus();
  const link = useLink();
  const nodes = rows.nodes ?? [];
  const coll = collection("nodes");
  return (
    <Sheet title="Hypervisor hosts" aside={<SheetLink to="#/c/nodes">View all</SheetLink>}>
      {!nodes.length ? <p className="px-5 py-4 text-[13px] text-[var(--text-muted)]">{missing.nodes ? "Hosts are unavailable." : "No hosts reported."}</p> : (
        <div className="overflow-x-auto">
          <table className="w-full min-w-[34rem] text-[13px]">
            <thead><tr className="bg-[var(--sheet-subtle)] text-left text-xs text-[var(--text-muted)]">
              <th className="px-5 py-2 font-medium">Host</th><th className="px-3 py-2 font-medium">Status</th><th className="w-[26%] px-3 py-2 font-medium">vCPU</th><th className="w-[26%] px-5 py-2 font-medium">Memory</th>
            </tr></thead>
            <tbody>{nodes.slice(0, HOSTS_SHOWN).map((n) => {
              const cap = n.status?.capacity ?? {}; const used = n.status?.allocated ?? {};
              const gauge = (k: string, f: (x: number) => string) => {
                const pct = share(Number(used[k] ?? 0), Number(cap[k]));
                return pct == null ? <span className="text-xs text-[var(--text-muted)]">Not reported</span>
                  : <Meter id={`host:${nameOf(n)}:${k}`} label={`${k === "vcpus" ? "vCPU" : "Memory"} on ${idOf(n)}`} pct={pct} level={levelOf(pct)} value={`${f(Number(used[k] ?? 0))} / ${f(Number(cap[k]))}`} hideLabel />;
              };
              return (
                <tr key={nameOf(n)} className="border-t border-[var(--border-subtle)] align-middle">
                  <td className="px-5 py-2.5"><a className="font-medium text-[var(--accent-text)] hover:underline" href={link("nodes", n)}>{idOf(n)}</a></td>
                  <td className="px-3 py-2.5"><State of={n} coll={coll} /></td>
                  <td className="px-3 py-2.5">{gauge("vcpus", String)}</td>
                  <td className="px-5 py-2.5">{gauge("memoryMib", (x) => bytes(x * 1024 ** 2))}</td>
                </tr>
              );
            })}</tbody>
          </table>
        </div>
      )}
    </Sheet>
  );
}

export function Facts({ title, facts, aside }: { title: string; facts: [string, React.ReactNode][]; aside?: React.ReactNode }) {
  return (
    <Sheet title={title} aside={aside}>
      <dl className="kv sheet-body">
        {facts.map(([k, v]) => <div key={k} className="contents"><dt>{k}</dt><dd>{v}</dd></div>)}
      </dl>
    </Sheet>
  );
}

type AuditSpec = { kind?: string; verb?: string; target?: string; subject?: string; at?: number };
const VERBS: Record<string, string> = { create: "Created", update: "Updated", delete: "Deleted" };
const describe = (s: AuditSpec) => s.kind === "changed" ? (VERBS[String(s.verb)] ?? String(s.verb)) : s.kind === "signed-in" ? "Signed in" : s.kind === "signed-out" ? "Signed out" : "Access refused";

export function RecentActivity() {
  const { sweptAt } = useCensus();
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const [audit, setAudit] = useState<Resource[]>([]);
  const [auditError, setAuditError] = useState("");
  useEffect(() => {
    let current = true;
    call("list:audit", "GET", "/api/v1/audit", { pageSize: AUDIT_PAGE, orderBy: "createdAt desc" })
      .then((a) => { if (current) { setAudit(a.items ?? []); setAuditError(""); } })
      .catch(() => { if (current) setAuditError("Activity is unavailable. Refresh to retry."); });
    return () => { current = false; };
  }, [project, who?.subject, sweptAt]);
  return (
    <Sheet title="Recent activity" aside={<SheetLink to="#/c/audit">Audit log</SheetLink>}>
      {auditError ? <p role="status" className="px-5 py-4 text-[13px] text-[var(--text-muted)]">{auditError}</p>
        : !audit.length ? <p className="px-5 py-4 text-[13px] text-[var(--text-muted)]">No activity to show.</p>
        : <ol>{audit.map((r) => {
          const s = (r.spec ?? {}) as AuditSpec;
          const at = Number(s.at ?? r.meta.createdAt);
          return (
            <li key={nameOf(r)} className="grid grid-cols-[auto_minmax(0,1fr)] gap-x-3 border-t border-[var(--border-subtle)] px-5 py-2.5 first:border-t-0">
              <span className={`mt-1.5 size-1.5 rounded-full ${s.kind === "refused" || (s.kind !== "changed" && s.kind !== "signed-in" && s.kind !== "signed-out") ? "bg-[var(--err-dot)]" : "bg-[var(--neutral-dot)]"}`} aria-hidden="true" />
              <div className="min-w-0">
                <p className="text-[13px] break-words">{describe(s)}{s.target ? <> <span className="font-mono text-[12.5px]">{String(s.target).split("/").pop()}</span></> : ""}</p>
                <p className="text-xs text-[var(--text-muted)]"><span>{s.subject || "System"}</span><span title={new Date(at).toLocaleString()}> · {ago(at)}</span></p>
              </div>
            </li>
          );
        })}</ol>}
    </Sheet>
  );
}
