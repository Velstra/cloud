// Wiring: sign in, sweep the census the rail and the inbox are drawn from,
// and route between the overview and a board with its detail pane beside it.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { listEvery, projectNames } from "@/lib/listing";
import { lazy, Suspense, useCallback, useEffect, useRef, useState } from "react";
import { Toaster } from "@/components/ui/sonner";
import { TooltipProvider } from "@/components/ui/tooltip";
import { AskProvider } from "@/features/Ask";
import { call, clearToken, token, whenSessionEnds } from "@/api/transport";
import { verdict } from "@/lib/model";
import { ALL, SCHEMA, collection } from "@/lib/schema";
import { useRoute } from "@/app/router";
import { getState, setState, useStore } from "@/app/store";
import { Shell, type Census } from "@/app/Shell";
import { SessionGate, SignIn } from "@/app/SignIn";
import { setCensus as setCensusStore, type CensusRows } from "@/app/census";
import type { MintedHold } from "@/features/Workspace";
import { Overview } from "@/features/Overview";
import { Skeleton } from "@/components/ui/skeleton";
// The overview is the first screen and comes with the page. Everything else
// is fetched when it is first opened: the board and its table, the forms and
// their validation, the map, and the two account pages. The first screen
// carries none of their weight.
const Workspace = lazy(() => import("@/features/Workspace").then((m) => ({ default: m.Workspace })));
const Me = lazy(() => import("@/features/Me").then((m) => ({ default: m.Me })));
const Spend = lazy(() => import("@/features/Spend").then((m) => ({ default: m.Spend })));
const Topology = lazy(() => import("@/features/Topology").then((m) => ({ default: m.Topology })));

/** The shape of a page while its code arrives: a title and a sheet of rows,
 *  so the frame does not jump when the page lands. */
function PageSkeleton({ label }: { label: string }) {
  return (
    <div className="grid content-start gap-4 px-4 py-4 md:px-6 md:py-5" aria-busy="true">
      <p className="sr-only" role="status">{label}</p>
      <div className="grid gap-2"><Skeleton className="h-3 w-24" /><Skeleton className="h-6 w-48" /></div>
      <div className={cn(surface.sheet, "grid gap-3 p-4")}>
        <Skeleton className="h-7 w-64" />
        {[0, 1, 2, 3, 4].map((i) => <Skeleton key={i} className="h-4" style={{ width: `${92 - i * 9}%` }} />)}
      </div>
    </div>
  );
}

/** How often the inventory behind the sider, the inbox and the overview is
 *  re-read while the tab is visible. */
const SWEEP_MS = 15_000;

export default function App() {
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const route = useRoute();
  const [census, setCensus] = useState<Census>({});
  const [sessionAttempt, setSessionAttempt] = useState(0);
  const [sessionChecking, setSessionChecking] = useState(!!token());
  const [sessionError, setSessionError] = useState("");
  const sweepId = useRef(0);
  const runningSweep = useRef<{ who: typeof who; project: string } | null>(null);
  // A registration's credential, held on screen until it is copied. It is
  // shown once by the API — only a digest is kept — so the page must not move
  // on by itself the way every other create does.
  const [minted, setMinted] = useState<MintedHold | null>(null);

  useEffect(() => {
    if (!token()) return;
    let active = true;
    call("session", "GET", "/api/v1/sessions/current").then((w) => {
      if (!active) return;
      const projects: Record<string, string> = w.projects ?? {};
      setState({ who: { subject: w.subject, displayName: w.displayName ?? w.subject, cellAdmin: !!w.cellAdmin, projects, capabilities: w.capabilities } });
      // A tenant lands in a project they are bound in, not in whatever the
      // last person on this browser had picked.
      const mine = Object.keys(projects);
      if (!w.cellAdmin && mine.length && !projects[getState().project]) setState({ project: mine[0] });
      // And an operator lands somewhere that exists. Their `projects` map is
      // empty — being an operator is not a binding — so the check above can
      // never help them, and whatever this browser had stored was kept even
      // when this cell has no such project. On a cell whose projects are not
      // named like the contract server's, that is every project-scoped board
      // reading zero while the cell is full. `ALL` is the operator's view and
      // is true of any cell; a deliberate pick that still exists is kept.
      if (w.cellAdmin) {
        const picked = getState().project;
        projectNames()
          .then((names) => {
            // One project is the whole cell, so land in it: `ALL` fans the
            // list out per project and cannot hold a watch, so a board there
            // says "no live updates" — which is the honest answer for a cell
            // with several and a needless one for a cell with one.
            if (names.length === 1) {
              if (picked !== names[0]) setState({ project: names[0] });
              return;
            }
            if (picked !== ALL && !names.includes(picked)) setState({ project: ALL });
          })
          .catch(() => { if (picked !== ALL) setState({ project: ALL }); });
      }
    }).catch(() => {
      if (active && token()) setSessionError("The session could not be loaded. Retry when the connection is available.");
    }).finally(() => { if (active) setSessionChecking(false); });
    return () => { active = false; };
  }, [sessionAttempt]);

  // The API is the one that knows a session ended; when it says so, the shell
  // shows the sign-in form rather than a signed-in frame that refuses.
  useEffect(() => whenSessionEnds(() => { setState({ who: null }); setSessionChecking(false); setSessionError(""); }), []);

  const sweep = useCallback(async () => {
    if (!who) return;
    // A full inventory can take longer than the refresh interval on a busy
    // cell. Let it finish instead of repeatedly invalidating it before the
    // dashboard has ever received a complete first read.
    if (runningSweep.current?.who === who && runningSweep.current.project === project) return;
    const run = { who, project };
    runningSweep.current = run;
    try {
      const request = ++sweepId.current;
      const out: Census = {};
      const all: CensusRows = {};
      // Records — audit entries, usage readings — are facts about the past, not
      // objects anybody manages, and a cell keeps hundreds of thousands of them.
      // The census counts what converges; those two are read where they are shown.
      // Everything this person can read, including the plumbing: the map and the
      // relations panel are drawn from it, and a port that is not in the census
      // is a wire missing from the picture. What it does *not* sweep is what the
      // API would refuse — a tenant's census used to ask for `migrations` and
      // `nodes` and count two silent 403s as "nothing there".
      const mine = SCHEMA.filter((c) =>
        (who.cellAdmin ? c.audience !== undefined : c.audience !== "operator")
        && c.id !== "audit" && c.id !== "usage"
        && (who.cellAdmin || c.scope !== "project" || !who.capabilities || !!who.capabilities[project]?.[c.id]?.includes("read")));
      // What could not be read, and what was cut short — kept, not swallowed.
      // The relations panel puts a claim beside the Delete button that is only
      // true of a sweep that saw everything, and it cannot tell whether this was
      // one unless the sweep says so.
      const missing: Record<string, string> = {};
      const truncated: string[] = [];
      await Promise.all(mine.map(async (c) => {
        try {
          const page = await listEvery(c, project);
          all[c.id] = page.rows;
          if (page.truncated) truncated.push(c.id);
          out[c.id] = { total: page.rows.length, unsettled: c.condition === "" ? [] : page.rows.filter((r) => verdict(r, c).kind !== "settled") };
        } catch (e) {
          // The board says why when it is opened — and until somebody opens it,
          // this is the only record that the question was asked and not answered.
          missing[c.id] = (e as Error).message;
        }
      }));
      if (request !== sweepId.current || getState().project !== project || getState().who !== who) return;
      setCensusStore({ rows: all, missing, truncated });
      setCensus(out);
    } finally {
      if (runningSweep.current === run) runningSweep.current = null;
    }
  }, [who, project]);
  useEffect(() => {
    setCensus({});
    setCensusStore({ rows: {}, missing: {}, truncated: [], sweptAt: 0 });
    void sweep();
    const timer = setInterval(() => { if (!document.hidden) void sweep(); }, SWEEP_MS);
    return () => { ++sweepId.current; clearInterval(timer); };
  }, [sweep]);

  if (!who) return token() ? <SessionGate checking={sessionChecking} error={sessionError}
    retry={() => { setSessionChecking(true); setSessionError(""); setSessionAttempt((attempt) => attempt + 1); }}
    useAnotherAccount={() => { clearToken(); setSessionError(""); setSessionChecking(false); setSessionAttempt((attempt) => attempt + 1); }} />
    : <SignIn onSignedIn={() => { setSessionChecking(true); setSessionAttempt((attempt) => attempt + 1); }} />;

  const coll = route.view === "board" ? collection(route.coll) : undefined;

  return (
    <TooltipProvider>
      <AskProvider>
      <Shell census={census} onSweep={sweep}>
        {route.view === "spend" ? (
          <div className="h-full overflow-y-auto"><Suspense fallback={<PageSkeleton label="Loading spend…" />}><Spend /></Suspense></div>
        ) : route.view === "me" ? (
          <div className="h-full overflow-y-auto"><Suspense fallback={<PageSkeleton label="Loading your account…" />}><Me /></Suspense></div>
        ) : route.view === "map" ? (
          <Suspense fallback={<p className="p-8 text-sm text-muted" role="status">Drawing the map…</p>}><Topology /></Suspense>
        ) : route.view !== "board" || !coll ? (
          <div className="h-full overflow-y-auto"><Overview onRefresh={sweep} /></div>
        ) : (
          <Suspense fallback={<PageSkeleton label={`Loading ${coll.title.toLowerCase()}…`} />}>
            <Workspace coll={coll} route={route} onChanged={sweep} minted={minted} setMinted={setMinted} />
          </Suspense>
        )}
      </Shell>
      <Toaster position="bottom-right" />
      </AskProvider>
    </TooltipProvider>
  );
}
