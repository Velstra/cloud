// The frame around every screen: the graphite sider on the left, the header
// across the top, and the page under it. The frame never moves when the page
// changes — only the content cross-fades (`.view-main`, see index.css) — so
// the eye keeps its place.
//
// The shell owns navigation: the sider, the palette (⌘K), the project and the
// view (project console or platform admin) are all chosen here.

import { lazy, Suspense, useEffect, useState } from "react";
import { call } from "@/api/transport";
import { idOf, type Resource } from "@/lib/model";
import { ALL } from "@/lib/schema";
import { useStore } from "@/app/store";
import { routeLinks } from "@/app/router";
import { Sider } from "@/app/Sider";
import { ChunkBoundary } from "@/app/ChunkBoundary";
import { Header } from "@/app/Header";
// The palette (cmdk and its dialog) is fetched once the page is idle, and
// mounted the first time it is opened — never on the first screen's path.
const loadPalette = () => import("@/app/Palette");
const Palette = lazy(() => loadPalette().then((m) => ({ default: m.Palette })));
const IDLE_PREFETCH_MS = 1500;

export type Census = Record<string, { total: number; unsettled: Resource[] }>;

const PROJECT_PAGE = 200;

export function Shell({ census, onSweep, children }: {
  census: Census; onSweep: () => void; children: React.ReactNode;
}) {
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const [paletteOpen, setPaletteOpenState] = useState(false);
  const [paletteUsed, setPaletteUsed] = useState(false);
  const setPaletteOpen = (next: boolean | ((was: boolean) => boolean)) => {
    setPaletteUsed(true);
    setPaletteOpenState(next);
  };
  useEffect(() => {
    const t = window.setTimeout(() => { loadPalette().catch(() => { /* fetched again when opened */ }); }, IDLE_PREFETCH_MS);
    return () => window.clearTimeout(t);
  }, []);
  // Not persisted: which way the drawer was left on a phone is not a
  // preference, it is where the last tap put it.
  const [railOpen, setRailOpen] = useState(false);
  const [projects, setProjects] = useState<string[]>(() => Object.keys(who?.projects ?? {}));

  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") { e.preventDefault(); setPaletteOpen((o) => !o); }
    };
    addEventListener("keydown", on); return () => removeEventListener("keydown", on);
  }, []);
  useEffect(routeLinks, []);
  useEffect(() => {
    if (!who?.cellAdmin) return;
    call("list:projects", "GET", "/api/v1/projects", { pageSize: PROJECT_PAGE })
      .then((a) => setProjects((a.items ?? []).map((p: Resource) => idOf(p)))).catch(() => {});
  }, [who]);
  // Escape closes the drawer, like every other overlay.
  useEffect(() => {
    if (!railOpen) return;
    const on = (e: KeyboardEvent) => { if (e.key === "Escape") setRailOpen(false); };
    addEventListener("keydown", on); return () => removeEventListener("keydown", on);
  }, [railOpen]);

  // Until the list arrives, the project on screen is the one we know of.
  const known = (projects.length ? projects : [project]).filter((p) => p && p !== ALL);

  return (
    <div className="flex h-full bg-canvas">
      {/* The scrim: only under `md`, and only while the drawer is open.
          Tapping beside a drawer closes it, as everywhere else. */}
      <div aria-hidden="true" onClick={() => setRailOpen(false)} data-open={railOpen}
        className="fixed inset-0 transition-opacity duration-base ease-enter z-30 bg-scrim opacity-0 pointer-events-none data-[open=true]:pointer-events-auto data-[open=true]:opacity-100 md:hidden" />
      <Sider census={census} open={railOpen} onClose={() => setRailOpen(false)} />
      <div className="flex min-w-0 flex-1 flex-col">
        <Header projects={known} railOpen={railOpen} onOpenRail={() => setRailOpen(true)}
          onPalette={() => setPaletteOpen(true)} onSweep={onSweep} />
        <main className="min-h-0 [view-transition-name:main] flex-1 overflow-hidden"><ChunkBoundary>{children}</ChunkBoundary></main>
      </div>
      {paletteUsed && <ChunkBoundary quiet><Suspense fallback={null}><Palette open={paletteOpen} onOpenChange={setPaletteOpen} census={census} /></Suspense></ChunkBoundary>}
    </div>
  );
}
