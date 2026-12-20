// The network, drawn: networks with their subnets, the ports on them, the
// routers and floating IPs that reach in, and the guests wired to it all.
// Laid out by layer so the picture reads top-down — the way traffic does —
// and every box is the object, one click away, wearing its verdict.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { useMemo, useState } from "react";
import { ReactFlow, Background, Controls, MiniMap, type Edge as FlowEdge, type Node as FlowNode } from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import { idOf } from "@/lib/model";
import { buildGraph, networkSlice } from "@/lib/graph";
import { useCensus, whole, whyNotWhole } from "@/app/census";
import { flowNode } from "./Relations";

const LAYER: Record<string, number> = {
  routers: 0, "floatingips": 0, "load-balancers": 0,
  networks: 1, subnets: 2, ports: 3, "security-groups": 3, instances: 4,
};

export function Topology() {
  const census = useCensus();
  const [focus, setFocus] = useState<string | null>(null);
  const g = useMemo(() => buildGraph(census.rows), [census.rows]);
  const { names, edges } = useMemo(() => networkSlice(g), [g]);

  const nodes = useMemo<FlowNode[]>(() => {
    const byLayer = new Map<number, string[]>();
    for (const n of names) {
      const l = LAYER[g.nodes.get(n)!.coll.id] ?? 5;
      byLayer.set(l, [...(byLayer.get(l) ?? []), n]);
    }
    const out: FlowNode[] = [];
    for (const [l, list] of [...byLayer.entries()].sort((a, b) => a[0] - b[0])) {
      list.sort().forEach((n, i) => {
        const x = (i - (list.length - 1) / 2) * 200;
        const node = flowNode(g, n, x, l * 120, n === focus);
        out.push(node);
      });
    }
    return out;
  }, [names, g, focus]);

  const flow = useMemo<FlowEdge[]>(() => edges.map((e, i) => ({
    id: String(i), source: e.from, target: e.to, label: e.label === "runs on" ? "" : e.label,
    animated: e.label === "runs on",
    style: { stroke: focus && (e.from === focus || e.to === focus) ? "var(--brand)" : "var(--border-strong)" },
    labelStyle: { fill: "var(--text-muted)", fontSize: 12 }, labelBgStyle: { fill: "var(--sheet-subtle)" },
  })), [edges, focus]);

  if (!names.size) {
    return <p className={cn(surface.banner({ tone: "info" }), "m-6")}>Nothing on the map yet: no networks, subnets or ports have been read. Sweep again from the inbox once the cell has answered.</p>;
  }
  return (
    <div className="animate-arrive-up flex h-full flex-col">
      <header className="px-4 pt-5 pb-3 md:px-6 md:pt-6">
        <p className={cn(surface.crumbs, "mb-1")}>Topology</p>
        <h1 className={surface.pageTitle}>Map</h1>
        <p className="mt-1 max-w-[80ch] text-ui text-pretty text-secondary">
          {names.size} things, {edges.length} wires — drawn from the schema's references, top-down the way traffic goes. Click a box to focus it; double-click to open it.
        </p>
        {/* A map with a hole in it looks exactly like a map of a smaller cell.
            The relations panel refuses to claim completeness it does not have,
            and this is drawn from the same sweep, so it says the same thing. */}
        {!whole(census) && (
          <p className="mt-1 text-ui text-warn">
            Not the whole cell. {whyNotWhole(census)}
          </p>
        )}
      </header>
      <div className="min-h-0 flex-1 px-4 pb-5 md:px-6 md:pb-6">
        <div className={cn(surface.sheet, "h-full overflow-hidden bg-sheet-subtle")}>
          <ReactFlow nodes={nodes} edges={flow} fitView fitViewOptions={{ padding: 0.2 }} nodesConnectable={false}
            proOptions={{ hideAttribution: true }}
            onNodeClick={(_, n) => setFocus(n.id === focus ? null : n.id)}
            onNodeDoubleClick={(_, n) => { const t = g.nodes.get(n.id); if (t) location.hash = `#/c/${t.coll.id}/${encodeURIComponent(idOf(t.r))}`; }}>
            <Background color="var(--border-subtle)" gap={18} />
            <Controls showInteractive={false} />
            {/* xyflow's own stylesheet loads with this chunk, unlayered, so
                the sheet colour needs `!` to outrank its default fill. */}
            <MiniMap className="bg-sheet!" pannable zoomable maskColor="color-mix(in srgb, var(--canvas) 70%, transparent)" nodeColor={() => "var(--border-strong)"} />
          </ReactFlow>
        </div>
      </div>
    </div>
  );
}
