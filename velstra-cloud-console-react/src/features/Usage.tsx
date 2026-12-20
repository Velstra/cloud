import type { Resource } from "@/lib/model";
import { bytes } from "@/lib/model";

const value = (n: unknown, unit = "") => typeof n === "number" && Number.isFinite(n)
  ? n.toLocaleString() + (unit ? ` ${unit}` : "") : "—";
const traffic = (n: unknown) => typeof n === "number" && Number.isFinite(n) ? bytes(n) : "—";

export function Usage({ r }: { r: Resource }) {
  const used = r.spec?.used ?? {};
  const totals = r.spec?.traffic ?? {};
  const primary = [
    ["Instances", value(used.instances)], ["vCPUs", value(used.vcpus)],
    ["Memory", value(used.memoryMib, "MiB")], ["Volumes", value(used.volumes)],
    ["Storage", value(used.volumeGib, "GiB")], ["Public IPs", value(used.floatingIps)],
  ];
  const additional = [
    ["Load balancers", value(used.loadBalancers)], ["Devices", value(used.devices)],
    ["Snapshots", value(used.snapshots)], ["Snapshot storage", value(used.snapshotGib, "GiB")],
    ["Backups", value(used.backups)], ["Backup storage", value(used.backupGib, "GiB")],
    ["Traffic in", traffic(totals.rxBytes)], ["Traffic out", traffic(totals.txBytes)],
  ];
  const readings = (items: string[][], label: string) => <dl aria-label={label} className="grid grid-cols-2 gap-x-6 gap-y-3 text-[13px]">
    {items.map(([label, amount]) => <div key={label} className="min-w-0">
      <dt className="text-xs text-[var(--text-muted)]">{label}</dt>
      <dd className="mt-1 break-words font-medium tabular-nums">{amount}</dd>
    </div>)}
  </dl>;
  return <div className="grid gap-4">
    {readings(primary, "Usage readings")}
    <details className="text-[13px]"><summary className="cursor-pointer text-[var(--text-secondary)]">More usage</summary><div className="mt-3">{readings(additional, "More usage readings")}</div></details>
  </div>;
}
