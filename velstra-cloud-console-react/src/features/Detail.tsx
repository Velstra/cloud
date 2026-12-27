// One object, beside the board rather than over it: the verdict and what to
// do about it, where what was asked for and what is disagree, every action the
// API has for it, its activity, what it is tied to, and the raw record. A
// pane you can keep open while you move through the rows.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { ChevronDown, ChevronRight, MapPinned, Pencil, RefreshCw, Trash2, Zap } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Tabs, TabsContent, TabsList, TabsTrigger } from "@/components/ui/tabs";
import { Skeleton } from "@/components/ui/skeleton";
import { toast } from "sonner";
import { call } from "@/api/transport";
import { collectionChanged, fetchOne } from "@/hooks/useCollection";
import { ago, cellText, disagreements, idOf, nameOf, verdict, type Resource } from "@/lib/model";
import { at, columnsFor, pathOf, projectOf, type Collection } from "@/lib/schema";
import { entry, objectActions, type Action } from "@/registry";
import { remember, useStore } from "@/app/store";
import { useCan } from "@/lib/iam";
import { go } from "@/app/router";
import { Explain } from "./Explain";
import { Form as ResourceForm } from "./Form";
import { Timeline } from "./Timeline";
import { History } from "./History";
import { Pressed } from "./Pressed";
import { State } from "./State";
import { Fact, Pane, Section } from "./Pane";
import { Agreements, KeyValues, VerdictBanner } from "./DetailParts";
import { useAsk } from "@/features/Ask";
const Relations = lazy(() => import("./Relations").then((m) => ({ default: m.Relations })));

const SUMMARY_COLUMNS = 4;
/** Longer than a dialog's exit (`--dur-exit`), so focus is returned after it. */
const FOCUS_RETURN_MS = 200;
/** An exact timestamp for a tooltip, or nothing for one that does not parse. */
const exactTime = (t: string | number) => { const d = new Date(t); return Number.isNaN(d.getTime()) ? undefined : d.toISOString(); };
/** The more menu's first entry that is not Delete, or the menu itself. */
const firstEdit = () => document.querySelector<HTMLElement>('[data-more-menu] button:not([data-tone="danger"])')
  ?? document.querySelector<HTMLElement>("[data-more-menu]");
/** "placement" → "Placement": an answer's heading starts with a capital. */
const humaniseHead = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);
const MIN_RECHECK_S = 3;
const DEFAULT_RECHECK_S = 5;

export function Detail({ coll, id, mode, onChanged, refreshed = 0 }: {
  coll: Collection; id: string; mode?: "edit"; onChanged: () => void;
  /** Bumped by the board's Refresh: one Refresh re-reads the page. */
  refreshed?: number;
}) {
  const ask = useAsk();
  const project = useStore((s) => s.project);
  const who = useStore((s) => s.who);
  const can = useCan();
  const [r, setR] = useState<Resource | null>(null);
  const [err, setErr] = useState("");
  const [answers, setAnswers] = useState<Record<string, unknown>>({});
  const [tab, setTab] = useState("overview");
  const [moreOpen, setMoreOpen] = useState(false);
  const moreTrigger = useRef<HTMLButtonElement>(null);
  // A question asked from the menu closes it; when the answer leaves the page
  // here, focus goes back to the menu's button rather than to the page top.
  const afterMenu = async (done: Promise<unknown>) => {
    await done;
    // After the question's own exit, which tries to return focus to the menu
    // entry that is gone by then.
    window.setTimeout(() => {
      if (!document.querySelector("[data-more-menu]") && document.activeElement === document.body) moreTrigger.current?.focus();
    }, FOCUS_RETURN_MS);
  };

  const generation = useRef(0);
  const request = useRef(0);
  const load = useCallback(async () => {
    const current = generation.current;
    const sequence = ++request.current;
    try {
      const value = await fetchOne(coll, project, id);
      if (current === generation.current && sequence === request.current) { setR(value); setErr(""); }
    } catch (e) {
      if (current === generation.current && sequence === request.current) setErr((e as Error).message);
    }
  }, [coll, project, id]);
  useEffect(() => {
    generation.current++;
    setR(null); setErr(""); setAnswers({});
    void load(); remember(`${coll.id}/${id}`);
    const timer = setInterval(() => { if (!document.hidden) void load(); }, Math.max(MIN_RECHECK_S, coll.recheck || DEFAULT_RECHECK_S) * 1000);
    return () => { generation.current++; clearInterval(timer); };
  }, [coll.id, id, project, load]);
  const seenRefresh = useRef(refreshed);
  useEffect(() => {
    if (refreshed === seenRefresh.current) return;
    seenRefresh.current = refreshed;
    void load();
  }, [refreshed, load]);

  const close = () => go({ view: "board", coll: coll.id });
  const toDetail = () => go({ view: "board", coll: coll.id, id });

  if (err && !r) return (
    <Pane coll={coll} title={id} onClose={close}>
      <div className={surface.banner({ tone: "failing" })} role="alert"><span>{err}</span><Pressed size="sm" variant="outline" onPress={load}>Retry</Pressed></div>
    </Pane>
  );
  if (!r) return (
    <Pane coll={coll} title={id} onClose={close}>
      <div className={cn(surface.sheet, "grid gap-3 p-5")} aria-busy="true"><p className="sr-only" role="status">Reading…</p>
        <Skeleton className="h-4 w-1/3" /><Skeleton className="h-3 w-2/3" /><Skeleton className="h-3 w-1/2" />
      </div>
    </Pane>
  );

  const allActions = objectActions(coll.id, !!who?.cellAdmin);
  const diagnostics = allActions.filter((a) => /explain/i.test(a.id));
  const actions = allActions.filter((a) => !/explain/i.test(a.id));
  // What the verdict asks for first. A refused object's question is "why,
  // and where could it go" — the placement answer, one click from the head.
  const placement = diagnostics.find((a) => /:explainPlacement$/.test(a.path));
  const refused = coll.condition !== "" && verdict(r, coll).kind === "failing";
  const custom = entry(coll.id);
  const here = projectOf(nameOf(r)) ?? project;
  const mayOperate = can("operate", coll, here); const mayWrite = can("write", coll, here);
  const converges = coll.condition !== "";
  const differing = disagreements(r, coll).length;
  const editable = coll.editable && mayOperate;
  const edit = () => go({ view: "board", coll: coll.id, id, mode: "edit" });

  if (mode === "edit") {
    return (
      <Pane coll={coll} title={`Edit ${idOf(r)}`} sub={nameOf(r)} onClose={toDetail}>
        {!editable
          ? <p role="alert" className={surface.banner()}>You do not have permission to edit this {coll.singular}.</p>
          : <div className={cn(surface.sheet, "px-5 py-5")}>
            <ResourceForm coll={coll} existing={r}
              onDone={(saved) => {
                toast.success(`${idOf(saved)} saved.`);
                setR(saved); onChanged(); collectionChanged(coll.id);
                toDetail();
              }}
              onCancel={toDetail} />
          </div>}
      </Pane>
    );
  }

  const inspectPlacement = async () => {
    if (!placement) return;
    setTab("diagnostics");
    await run(placement);
  };
  const run = async (a: Action) => {
    if (a.destructive && !(await ask({ title: `${a.label} ${idOf(r)}?`, confirmLabel: a.label, tone: "danger" }))) return;
    try {
      const answer = await call(a.id, a.method, a.path.replace("{project}", here).replace(/\{(name|id)\}/, encodeURIComponent(idOf(r))), undefined, a.needsBody ? {} : undefined);
      setAnswers((s) => ({ ...s, [a.id]: answer }));
      if (!/explain/i.test(a.id)) { toast(a.label + " answered."); void load(); }
    } catch (e) { toast.error((e as Error).message); }
  };
  const remove = async () => {
    if (!(await ask({ title: `Delete ${idOf(r)}?`, body: "This can take a moment if other resources still use it.", confirmLabel: "Delete", tone: "danger" }))) return;
    try {
      // The revision this screen is showing, so a delete cannot land on a
      // version somebody else changed while the dialog was open.
      await call(`delete:${coll.id}`, "DELETE", `${pathOf(coll, r, project)}/${encodeURIComponent(idOf(r))}`,
        undefined, undefined,
        r.meta.revision ? { "if-match": String(r.meta.revision) } : undefined);
      toast("Deleting…", { description: "The resource will disappear when cleanup finishes." });
      onChanged(); collectionChanged(coll.id); close();
    } catch (e) { toast.error((e as Error).message); }
  };

  return (
    <Pane coll={coll} title={custom.name?.(r) ?? idOf(r)} sub={nameOf(r)} onClose={close}
      status={converges ? <State of={r} coll={coll} /> : undefined}
      onRefresh={load}
      actions={<>
        {refused && placement && (
          <Pressed size="sm" title={placement.summary} busyLabel="Asking the cell…" onPress={inspectPlacement}><MapPinned /> Inspect placement</Pressed>
        )}
        {mayOperate && custom.quick?.(r, coll, load)}
        {editable && <Button size="sm" variant={refused && !placement ? "default" : "outline"} onClick={edit}><Pencil /> Edit</Button>}
        {((mayOperate && (actions.length > 0 || custom.more)) || (coll.deletable && mayWrite)) && (
          <Popover open={moreOpen} onOpenChange={setMoreOpen}>
            <PopoverTrigger render={<Button ref={moreTrigger} size="sm" variant="outline" aria-label="More actions" />}>More<ChevronDown className="size-3.5 transition-transform duration-fast ease-settle in-data-[popup-open]:rotate-180" aria-hidden="true" /></PopoverTrigger>
            {/* Focus lands on the first edit, never on Delete; while the
                menu's own parts are still arriving, on the menu itself. */}
            <PopoverContent align="end" className={cn(surface.actionList, "w-72 gap-0 p-1")} data-more-menu=""
              initialFocus={firstEdit}>
              {mayOperate && custom.more && <div role="group" aria-label="Edits" className="grid">{custom.more(r, coll, load)}</div>}
              {mayOperate && actions.length > 0 && (
                <div role="group" aria-label="Operations" className="grid">
                  {actions.map((a) => (
                    <Pressed key={a.id} size="sm" variant="ghost" title={a.summary} onPress={() => afterMenu(run(a))}><Zap /> {a.label}</Pressed>
                  ))}
                </div>
              )}
              {coll.deletable && mayWrite && (
                <div role="group" aria-label="Delete" className="grid">
                  <Pressed size="sm" variant="ghost" data-tone="danger" onPress={() => { setMoreOpen(false); return afterMenu(remove()); }}><Trash2 /> Delete {coll.singular}</Pressed>
                </div>
              )}
            </PopoverContent>
          </Popover>
        )}
      </>}
      summary={<Summary r={r} coll={coll} />}>
      {err && (
        <div role="alert" className={surface.banner({ tone: "failing" })}>
          <span className="min-w-0 flex-1">Update failed. Displaying the last known state. {err}</span>
          <Pressed size="sm" variant="outline" onPress={load}><RefreshCw /> Retry</Pressed>
        </div>
      )}

      <Tabs value={tab} onValueChange={(v) => setTab(String(v))} className="gap-4">
        <TabsList variant="line" className="w-full">
          <TabsTrigger value="overview">Overview{differing > 0 && <span className={surface.countPip({ tone: "drifting" })}>{differing}</span>}</TabsTrigger>
          {diagnostics.length > 0 && <TabsTrigger value="diagnostics">Diagnostics</TabsTrigger>}
          <TabsTrigger value="activity">Activity</TabsTrigger>
          <TabsTrigger value="related">Related</TabsTrigger>
          <TabsTrigger value="technical">Technical</TabsTrigger>
        </TabsList>

        {/* Kept mounted: a console session in a registry panel must not end
            because somebody glanced at the activity. */}
        <TabsContent value="overview" keepMounted className="grid gap-4 [&[hidden]]:hidden">
          {converges && <VerdictBanner r={r} coll={coll} onEdit={editable ? edit : undefined} />}
          {converges && (
            <details className={cn(surface.sheet, "group")}>
              <summary className="flex min-h-11 items-center gap-2 px-5 text-sm font-medium"><ChevronRight data-chevron className="size-4 text-muted transition-transform duration-base ease-settle group-open:rotate-90" aria-hidden="true" />Deployment details</summary>
              <div className="border-t border-subtle px-5 py-4"><Timeline r={r} coll={coll} /></div>
            </details>
          )}
          <Agreements r={r} coll={coll} />
          {custom.panels?.map((p) => (
            <Section key={p.id} label={p.title} sub={p.sub}>{p.render(r, coll, load)}</Section>
          ))}
        </TabsContent>

        {diagnostics.length > 0 && (
          <TabsContent value="diagnostics" className="grid gap-4">
            <Section label="Ask the cell" sub="Each answer is computed by the API from the live state.">
              <div className="flex flex-wrap gap-2">{diagnostics.map((a) => (
                <Pressed key={a.id} size="sm" variant="outline" title={a.summary} onPress={() => run(a)}>{a.label.replace(/^Explain /, "Show ")}</Pressed>
              ))}</div>
            </Section>
            {Object.entries(answers).filter(([k]) => diagnostics.some((a) => a.id === k)).map(([k, a]) => (
              <Section key={k} label={humaniseHead(diagnostics.find((d) => d.id === k)!.label.replace(/^Explain /, ""))}><Explain answer={a} /></Section>
            ))}
          </TabsContent>
        )}

        <TabsContent value="activity"><Section label="Activity history"><History r={r} /></Section></TabsContent>
        <TabsContent value="related">
          <Section label="Related resources">
            <Suspense fallback={<p className="text-ui text-muted" role="status">Loading related resources…</p>}><Relations r={r} coll={coll} /></Suspense>
          </Section>
        </TabsContent>
        <TabsContent value="technical">
          <Section label="Record">
            <Tabs defaultValue="spec" className="gap-1">
              <TabsList>
                <TabsTrigger value="spec">Specification</TabsTrigger>
                <TabsTrigger value="status">Status</TabsTrigger>
                <TabsTrigger value="meta">Metadata</TabsTrigger>
              </TabsList>
              <TabsContent value="spec"><KeyValues obj={r.spec ?? {}} refs={coll} /></TabsContent>
              <TabsContent value="status"><KeyValues obj={r.status ?? {}} /></TabsContent>
              <TabsContent value="meta"><KeyValues obj={r.meta as Record<string, unknown>} /></TabsContent>
            </Tabs>
          </Section>
        </TabsContent>
      </Tabs>
    </Pane>
  );
}

/** The header's facts: where it lives, the board's own first columns, how
 *  old it is, and whether the controller has seen the latest request. */
function Summary({ r, coll }: { r: Resource; coll: Collection }) {
  const custom = entry(coll.id);
  const cellAdmin = useStore((s) => !!s.who?.cellAdmin);
  const project = coll.scope === "project" ? projectOf(nameOf(r)) : undefined;
  const gen = r.meta.generation;
  const obs = r.status?.observedGeneration;
  return <>
    {project && <Fact label="Project" mono>{project}</Fact>}
    {columnsFor(coll, cellAdmin).slice(0, SUMMARY_COLUMNS).map((c) => (
      <Fact key={c.path} label={c.label} mono={c.cell === "mono"}>{custom.cells?.[c.path]?.(r) ?? cellText(c, at(r, c.path))}</Fact>
    ))}
    {r.meta.createdAt ? <Fact label="Created"><span title={exactTime(r.meta.createdAt)}>{ago(r.meta.createdAt)}</span></Fact> : null}
    {coll.condition !== "" && gen !== undefined && <Fact label="Generation" mono>{gen} / observed {obs ?? "—"}</Fact>}
  </>;
}
