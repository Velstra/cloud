// The first screen. Two of them, really: the platform overview an operator
// sees across every project — hosts, capacity, what needs them — and the
// project overview a member sees for one project — what is running, how much
// room is left, what needs them. Every number is read, never assumed: an
// unread collection shows a dash and says why, a truncated one a "≥".

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { Database, HardDrive, Layers3, Network, Plus, RefreshCw, Server, type LucideIcon } from "lucide-react";
import { useCensus, whole } from "@/app/census";
import { useStore } from "@/app/store";
import { usePlaces } from "@/app/places";
import { viewOf } from "@/app/view";
import { verdict } from "@/lib/model";
import { ALL, collection } from "@/lib/schema";
import { href } from "@/app/router";
import { useCan } from "@/lib/iam";
import { buttonVariants } from "@/components/ui/button";
import { Pressed } from "./Pressed";
import { Quota } from "./Quota";
import { Attention, CellCapacity, Facts, Hypervisors, RecentActivity, RecentInstances, Sheet, SheetLink } from "./OverviewParts";

type Tile = { id: string; title: string; Icon: LucideIcon };
const PLATFORM_TILES: Tile[] = [{ id: "nodes", title: "Hosts", Icon: Server }, { id: "instances", title: "Instances", Icon: Layers3 }, { id: "networks", title: "Networks", Icon: Network }, { id: "ceph-clusters", title: "Ceph clusters", Icon: Database }];
const PROJECT_TILES: Tile[] = [{ id: "instances", title: "Instances", Icon: Layers3 }, { id: "volumes", title: "Volumes", Icon: HardDrive }, { id: "networks", title: "Networks", Icon: Network }, { id: "snapshots", title: "Snapshots", Icon: Database }];

export function Overview({ onRefresh }: { onRefresh: () => Promise<void> }) {
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const can = useCan();
  const platform = !!who?.cellAdmin && viewOf(project) === "platform";
  const tiles = platform ? PLATFORM_TILES : PROJECT_TILES.filter(({ id }) => !!collection(id) && can("read", id));
  return (
    <div className="animate-arrive-up mx-auto grid max-w-370 gap-5 px-4 py-5 md:px-6 md:py-6">
      <header className="flex flex-wrap items-end justify-between gap-3">
        <div className="min-w-0">
          <nav aria-label="Breadcrumb" className={cn(surface.crumbs, "mb-1")}><span>{platform ? "Platform" : "Project"}</span><span aria-hidden="true">/</span><span>{project === ALL ? "All projects" : project}</span></nav>
          <h1 className={surface.pageTitle}>{platform ? "Platform overview" : "Project overview"}</h1>
        </div>
        <div className="flex items-center gap-2">
          <Pressed variant="outline" onPress={onRefresh}><RefreshCw />Refresh</Pressed>
          {can("write", "instances") && <a href="#/c/instances/new" className={buttonVariants()}><Plus />Create instance</a>}
        </div>
      </header>

      {/* The tiles fill their row whatever their count: as many as fit at 10.5rem,
          each row stretched to the edge, so three tiles never leave a fourth
          slot empty and an odd last tile takes the whole row. */}
      <div className="flex flex-wrap gap-3 *:min-w-0 *:flex-[1_1_10.5rem]">{tiles.map((t) => <SummaryTile key={t.id} {...t} />)}</div>

      <div className="grid items-start gap-5 xl:grid-cols-[minmax(0,1.6fr)_minmax(19rem,1fr)]">
        <div className="grid min-w-0 gap-5">
          {platform ? <><CellCapacity /><Hypervisors /></> : <ProjectQuota />}
          <Attention />
          {can("read", "instances") && <RecentInstances canWrite={can("write", "instances")} />}
        </div>
        <div className="grid min-w-0 gap-5">
          {platform ? <CellFacts /> : <ProjectFacts />}
          <RecentActivity />
        </div>
      </div>
    </div>
  );
}

function SummaryTile({ id, title, Icon }: Tile) {
  const { rows, missing, truncated, sweptAt } = useCensus();
  const coll = collection(id);
  if (!coll) return null;
  const resources = rows[id] ?? [];
  const ready = resources.filter((r) => verdict(r, coll).kind === "settled").length;
  const running = id === "instances" ? resources.filter((r) => r.status?.state === "Running").length : 0;
  const unsettled = resources.length - ready;
  const known = sweptAt > 0 && !missing[id];
  return (
    <a href={href({ view: "board", coll: id })} className={cn(surface.sheet, "group grid gap-3 overflow-hidden p-4 transition-[border-color,box-shadow] duration-fast hover:border-strong hover:shadow-raised")}>
      <span className="flex items-center justify-between gap-2 text-ui text-secondary">
        <span className="inline-flex items-center gap-2"><span className="grid size-7 place-items-center rounded-sm bg-accent-soft text-accent-text"><Icon className="size-4" aria-hidden="true" /></span>{title}</span>
        {known && unsettled > 0 && coll.condition !== "" && <span className={surface.countPip({ tone: "drifting" })} title={`${unsettled} not settled`}>{unsettled}</span>}
      </span>
      <span className="flex flex-wrap items-baseline justify-between gap-2">
        <strong className="text-display leading-none font-semibold tracking-figure tabular-nums">{known ? `${truncated.includes(id) ? "≥ " : ""}${resources.length}` : "—"}</strong>
        <span className="text-xs text-muted">{known ? id === "instances" ? `${running} running` : `${ready} ready` : sweptAt ? "Unavailable" : "Loading…"}</span>
      </span>
    </a>
  );
}

function ProjectQuota() {
  const project = useStore((s) => s.project);
  if (project === ALL) return null;
  // `Quota` owns the three honest states: the answer, "Reading…", and the
  // refusal or failure in words. None of them is drawn as an empty ring.
  return <Sheet title="Quota and capacity"><div className={surface.sheetBody}><Quota project={project} /></div></Sheet>;
}

function ProjectFacts() {
  const who = useStore((s) => s.who);
  const can = useCan();
  const project = useStore((s) => s.project);
  const census = useCensus();
  const places = usePlaces();
  const counted = Object.values(census.rows).reduce((n, list) => n + (list?.length ?? 0), 0);
  const facts: [string, React.ReactNode][] = [
    ["Project", <span key="p" className="font-mono">{project}</span>],
    ["Your access", who?.cellAdmin ? "Cell operator" : who?.projects?.[project] ?? "Custom role"],
  ];
  if (places.length) facts.push(["Cell", <span key="c" className="font-mono">{places.join(", ")}</span>]);
  facts.push(["Objects", census.sweptAt ? <span key="o" className="tabular-nums">{whole(census) ? counted : `≥ ${counted}`}</span> : "—"]);
  const manage = !who?.cellAdmin && can("administer", "projects", project)
    ? <SheetLink to={href({ view: "board", coll: "projects", id: project })}>Manage members</SheetLink> : undefined;
  return <Facts title="Project information" facts={facts} aside={manage} />;
}

function CellFacts() {
  const census = useCensus();
  const places = usePlaces();
  const count = (id: string) => !census.sweptAt || census.missing[id] ? "—" : `${census.truncated.includes(id) ? "≥ " : ""}${census.rows[id]?.length ?? 0}`;
  const facts: [string, React.ReactNode][] = [];
  if (places.length) facts.push([places.length === 1 ? "Cell" : "Cells", <span key="c" className="font-mono">{places.join(", ")}</span>]);
  facts.push(["Projects", <span key="p" className="tabular-nums">{count("projects")}</span>]);
  facts.push(["Hosts", <span key="h" className="tabular-nums">{count("nodes")}</span>]);
  facts.push(["Inventory", !census.sweptAt ? "Checking…" : whole(census) ? "Complete" : <span key="i" className="text-warn">Incomplete</span>]);
  return <Facts title="Cell information" facts={facts} />;
}
