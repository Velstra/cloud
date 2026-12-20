// The pieces of an object's page that read the object and nothing else: the
// verdict banner with what to do next, the requested-versus-observed table,
// and the raw key/value listing.

import { ExternalLink } from "lucide-react";
import { Button } from "@/components/ui/button";
import { disagreements, humanise, refusals, verdict, type Resource } from "@/lib/model";
import { at, type Collection } from "@/lib/schema";
import { State } from "./State";
import { Section } from "./Pane";

/** What the verdict asks of the person reading it — derived from the verdict
 *  itself, never a guess about the object's insides. */
function nextStep(r: Resource, coll: Collection, differing: number): string {
  const v = verdict(r, coll);
  switch (v.tone ?? v.kind) {
    case "failing": return v.kind === "settled" ? "" : "Change the request, or delete the object.";
    case "action": return "";
    case "drifting": return "The last change is being applied. This page follows it as it moves.";
    case "deleting": return "It disappears when cleanup finishes.";
    case "unreported": return v.busy ? "Being created. Nothing has reported on it yet." : "Nothing has reported on it yet.";
    default: return differing
      ? `${differing} requested ${differing === 1 ? "value differs" : "values differ"} from what is observed.`
      : "What was asked for is in place.";
  }
}

const bannerTone = (kind: string, differing: number) =>
  kind === "failing" ? "failing"
  : kind === "drifting" || kind === "action" ? "drifting"
  : kind === "settled" ? (differing ? "drifting" : "settled")
  : undefined;

export function VerdictBanner({ r, coll, onEdit }: { r: Resource; coll: Collection; onEdit?: () => void }) {
  const v = verdict(r, coll);
  const differing = disagreements(r, coll).length;
  const next = nextStep(r, coll, differing);
  const others = refusals(r).filter((c) => v.kind === "failing" && c.message !== v.detail);
  return (
    <div className="banner items-start" data-tone={bannerTone(v.tone ?? v.kind, differing)}>
      <div className="grid min-w-0 flex-1 gap-1">
        <State of={r} coll={coll} detail />
        {v.detail && <p className="text-[13px] break-words text-[var(--text-primary)]">{v.detail}</p>}
        {others.map((c) => (
          <p key={c.kind} className="text-[13px] break-words text-[var(--text-primary)]">
            <span className="font-mono text-xs text-[var(--err)]">{c.kind} · {c.reason}</span>{c.message ? ` — ${c.message}` : ""}
          </p>
        ))}
        {next && <p className="text-[13px] text-[var(--text-secondary)]">{next}</p>}
      </div>
      {v.kind === "failing" && onEdit && <Button size="sm" variant="outline" onClick={onEdit}>Edit the request</Button>}
    </div>
  );
}

/** Every value the collection promises to compare, as asked and as found.
 *  A row tints only where the two disagree, so a long table of agreement
 *  reads as calm and the one that does not stands out. */
export function Agreements({ r, coll }: { r: Resource; coll: Collection }) {
  const differing = new Set(disagreements(r, coll).map((d) => d.label));
  const rows = coll.agreements
    .map((a) => ({ ...a, askedValue: at(r.spec, a.asked), isValue: at(r.status, a.is) }))
    .filter((a) => a.askedValue !== undefined || a.isValue !== undefined);
  if (!rows.length) return null;
  const gen = r.meta.generation;
  const obs = r.status?.observedGeneration;
  const note = rows.find((a) => differing.has(a.label))?.note;
  const show = (v: unknown) => v === undefined ? "Not reported" : Array.isArray(v) ? v.join(", ") : typeof v === "object" ? JSON.stringify(v) : String(v);
  return (
    <Section label="Requested spec vs observed state" flush
      aside={gen !== undefined ? <span className="font-mono text-xs whitespace-nowrap text-[var(--text-muted)]">gen {gen} / observed {obs ?? "—"}</span> : undefined}>
      <div className="overflow-x-auto">
        <table className="w-full min-w-[26rem] text-[13px]">
          <thead>
            <tr className="text-left text-xs text-[var(--text-muted)]">
              <th className="px-5 py-2 font-medium">Field</th><th className="px-3 py-2 font-medium">Requested</th><th className="px-3 py-2 font-medium">Observed</th><th className="px-5 py-2 text-right font-medium">Match</th>
            </tr>
          </thead>
          <tbody>
            {rows.map((a) => {
              const off = differing.has(a.label);
              const unknown = a.isValue === undefined;
              return (
                <tr key={a.label} data-tint={off ? "drifting" : undefined} className="border-t border-[var(--border-subtle)]">
                  <td className="px-5 py-2.5 text-[var(--text-secondary)]">{a.label}</td>
                  <td className="px-3 py-2.5 font-mono text-[12.5px]">{show(a.askedValue)}</td>
                  <td className={`px-3 py-2.5 font-mono text-[12.5px] ${off ? "font-medium text-[var(--warn)]" : unknown ? "text-[var(--text-muted)]" : ""}`}>{show(a.isValue)}</td>
                  <td className="px-5 py-2.5 text-right text-xs whitespace-nowrap">
                    {off ? <span className="font-medium text-[var(--warn)]">Differs</span> : unknown ? <span className="text-[var(--text-muted)]">Unknown</span> : <span className="text-[var(--ok)]">Matches</span>}
                  </td>
                </tr>
              );
            })}
          </tbody>
        </table>
      </div>
      {note && <p className="border-t border-[var(--border-subtle)] px-5 py-3 text-xs text-[var(--text-secondary)]">{note}</p>}
    </Section>
  );
}

/** Keys and values, with a reference turned into a link to the thing. */
export function KeyValues({ obj, refs }: { obj: Record<string, unknown>; refs?: Collection }) {
  const entries = Object.entries(obj).filter(([, v]) => v !== null && v !== undefined && v !== "" && !(Array.isArray(v) && !v.length));
  if (!entries.length) return <p className="py-3 text-[13px] text-[var(--text-muted)]">Nothing set.</p>;
  return (
    <dl className="kv py-3">
      {entries.map(([k, v]) => {
        const field = refs?.fields.find((f) => f.key === k);
        const link = field?.kind === "ref" && field.collection && typeof v === "string"
          ? { coll: field.collection, id: String(v).split("/").pop()! } : null;
        return (
          <div key={k} className="contents">
            <dt>{field?.label ?? humanise(k)}</dt>
            <dd className="min-w-0 font-mono text-[12.5px]">
              {link ? (
                <a href={`#/c/${link.coll}/${encodeURIComponent(link.id)}`} className="link inline-flex items-center gap-1 hover:underline">
                  {String(v)} <ExternalLink className="size-3" aria-hidden="true" />
                </a>
              ) : typeof v === "object" ? <pre className="whitespace-pre-wrap">{JSON.stringify(v, null, 1)}</pre> : String(v)}
            </dd>
          </div>
        );
      })}
    </dl>
  );
}
