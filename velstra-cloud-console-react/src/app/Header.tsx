// The bar across the top: where you are (cell, project, which view of it),
// how to get anywhere (search), what needs you (the inbox), and who you are.
// On a phone everything that is not the inbox or the account folds into the
// account menu, so nothing is lost to the width.

import { cn } from "@/lib/cn";
import { Check, ChevronDown, Contrast, LogOut, Menu, Moon, PanelLeft, Rows3, Search, Sun, UserRound, Wind } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  DropdownMenu, DropdownMenuContent, DropdownMenuGroup, DropdownMenuItem, DropdownMenuLabel, DropdownMenuSeparator, DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { call, clearToken } from "@/api/transport";
import { ALL } from "@/lib/schema";
import { go } from "@/app/router";
import { setState, useStore, type Theme } from "@/app/store";
import { useCensus, whole } from "@/app/census";
import { projectTarget, viewOf, type View } from "@/app/view";
import { Inbox } from "@/app/Inbox";
import { usePlaces } from "@/app/places";

const THEME_NEXT: Record<Theme, Theme> = { dark: "light", light: "system", system: "dark" };

export function Header({ projects, railOpen, onOpenRail, onPalette, onSweep }: {
  projects: string[]; railOpen: boolean; onOpenRail: () => void; onPalette: () => void; onSweep: () => void;
}) {
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const lastProject = useStore((s) => s.lastProject);
  const compact = useStore((s) => s.railCompact);
  const theme = useStore((s) => s.theme);
  const density = useStore((s) => s.density);
  const motion = useStore((s) => s.motion);
  const view = viewOf(project);
  const target = projectTarget(lastProject, projects);
  const switchView = (to: View) => {
    if (to === view) return;
    if (to === "project" && !target) return;
    setState({ project: to === "platform" ? ALL : target });
    go({ view: "overview" });
  };
  const signOut = async () => {
    try { await call("signOut", "DELETE", "/api/v1/sessions/current"); } catch { /* the token is going either way */ }
    clearToken(); setState({ who: null }); location.reload();
  };
  const ThemeIcon = theme === "light" ? Sun : theme === "dark" ? Moon : Contrast;

  return (
    <header className="flex h-header shrink-0 items-center gap-2 border-b border-subtle bg-header px-2 md:gap-3 md:px-4">
      <Button size="icon" variant="ghost" className="md:hidden" aria-label="Open the navigation" aria-expanded={railOpen} aria-controls="rail" onClick={onOpenRail}>
        <Menu className="size-4.5" />
      </Button>
      <Tooltip>
        <TooltipTrigger render={<Button size="icon" variant="ghost" className="-ml-1 hidden md:inline-flex" aria-label={compact ? "Expand navigation" : "Collapse navigation"} onClick={() => setState({ railCompact: !compact })} />}>
          <PanelLeft className="size-4.5" />
        </TooltipTrigger>
        <TooltipContent>{compact ? "Expand navigation" : "Collapse navigation"}</TooltipContent>
      </Tooltip>
      <CellChip />
      <ProjectPicker projects={projects} />
      {who?.cellAdmin && <ViewSwitch view={view} canProject={!!target} onSwitch={switchView} />}

      <div className="ml-auto flex items-center gap-1 md:gap-2">
        <button onClick={onPalette} className="press hidden h-8 w-[min(16rem,22vw)] items-center gap-2 rounded-sm border border-default bg-sheet-subtle pr-1.5 pl-2.5 text-ui text-muted hover:border-strong md:flex">
          <Search className="size-4 shrink-0" aria-hidden="true" />
          <span className="flex-1 truncate text-left">Search</span>
          <kbd className="rounded-xs border border-default bg-sheet px-1.5 text-xs leading-4.5 text-secondary">⌘K</kbd>
        </button>
        <Button size="icon" variant="ghost" className="md:hidden" aria-label="Search" aria-haspopup="dialog" onClick={onPalette}><Search className="size-4.5" /></Button>
        <Inbox onSweep={onSweep} />
        <Tooltip>
          <TooltipTrigger render={<Button size="icon" variant="ghost" className="hidden md:inline-flex" aria-label="Toggle appearance" onClick={() => setState({ theme: THEME_NEXT[theme] })} />}>
            <ThemeIcon className="size-4.5" />
          </TooltipTrigger>
          <TooltipContent>Appearance: {theme === "system" ? "follow the system" : theme}</TooltipContent>
        </Tooltip>
        <DropdownMenu>
          <DropdownMenuTrigger render={<button aria-label="Account and settings" className="press flex h-9 items-center gap-2 rounded-sm pr-1.5 pl-1 hover:bg-sheet-hover aria-expanded:bg-sheet-hover" />}>
            <span className="grid size-7 place-items-center rounded-full bg-accent-soft text-tag font-semibold text-accent-text" aria-hidden="true">{initials(who?.displayName || who?.subject || "")}</span>
            <span className="hidden max-w-40 truncate text-ui font-medium text-primary xl:inline">{who?.displayName ?? "—"}</span>
            <ChevronDown className="hidden size-3.5 text-muted md:block" aria-hidden="true" />
          </DropdownMenuTrigger>
          <DropdownMenuContent align="end" className="w-64">
            <DropdownMenuGroup>
              <DropdownMenuLabel>
                <span className="block truncate text-ui text-primary">{who?.displayName ?? "—"}</span>
                <span className="block truncate font-normal">{who?.cellAdmin ? "Cell operator" : who?.projects?.[project] ? `${who.projects[project]} in ${project}` : who?.subject}</span>
              </DropdownMenuLabel>
            </DropdownMenuGroup>
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={() => go({ view: "me" })}><UserRound />Your account</DropdownMenuItem>
            <DropdownMenuItem className="md:hidden" onClick={onPalette}><Search />Search</DropdownMenuItem>
            {who?.cellAdmin && <>
              <DropdownMenuItem className="lg:hidden" disabled={!target} onClick={() => switchView("project")}><span className="size-4" aria-hidden="true">{view === "project" && <Check className="size-4" />}</span>Project console</DropdownMenuItem>
              <DropdownMenuItem className="lg:hidden" onClick={() => switchView("platform")}><span className="size-4" aria-hidden="true">{view === "platform" && <Check className="size-4" />}</span>Platform admin</DropdownMenuItem>
            </>}
            <DropdownMenuSeparator />
            <DropdownMenuItem className="md:hidden" onClick={() => setState({ theme: THEME_NEXT[theme] })}><ThemeIcon />Appearance: {theme === "system" ? "follow the system" : theme}</DropdownMenuItem>
            <DropdownMenuItem onClick={() => setState({ density: density === "compact" ? "comfortable" : "compact" })}><Rows3 />{density === "compact" ? "Comfortable rows" : "Compact rows"}</DropdownMenuItem>
            <DropdownMenuItem onClick={() => setState({ motion: motion === "reduced" ? "auto" : "reduced" })}><Wind />{motion === "reduced" ? "Motion: as the system says" : "Motion: reduced"}</DropdownMenuItem>
            <DropdownMenuSeparator />
            <DropdownMenuItem onClick={signOut}><LogOut />Sign out</DropdownMenuItem>
          </DropdownMenuContent>
        </DropdownMenu>
      </div>
    </header>
  );
}

const initials = (name: string) => name.split(/[\s._-]+/).filter(Boolean).slice(0, 2).map((w) => w[0]!.toUpperCase()).join("") || "?";

/** Where the objects on screen live, as their own metadata says. Shown only
 *  when the inventory carries a placement — never guessed. The dot is the
 *  inventory's own health: grey while the first read is out, amber when a
 *  collection could not be read in full, green only when every read came
 *  back whole. */
function CellChip() {
  const inventory = useCensus();
  const places = usePlaces();
  if (!places.length) return null;
  const ok = whole(inventory);
  const dot = !inventory.sweptAt ? "bg-neutral-dot" : ok ? "bg-ok-dot" : "bg-warn-dot";
  const state = !inventory.sweptAt ? "inventory loading" : ok ? "inventory complete" : "inventory incomplete";
  const label = places.length === 1 ? places[0] : `${places.length} cells`;
  return (
    <Tooltip>
      <TooltipTrigger render={<span tabIndex={0} className="hidden h-7 items-center gap-2 rounded-sm border border-default bg-sheet-subtle px-2.5 font-mono text-xs whitespace-nowrap text-secondary lg:inline-flex" aria-label={`Cell ${label}, ${state}`} />}>
        <span className={cn("size-2 rounded-full", dot)} aria-hidden="true" />{label}
      </TooltipTrigger>
      <TooltipContent>{places.length > 1 ? places.join(", ") : "Cell"} — {state}</TooltipContent>
    </Tooltip>
  );
}

function ProjectPicker({ projects }: { projects: string[] }) {
  const who = useStore((s) => s.who);
  const project = useStore((s) => s.project);
  const mine = Object.entries(who?.projects ?? {});
  const value = <span className="truncate font-mono text-ui font-medium text-primary">{project === ALL ? "all projects" : project}</span>;
  const shell = "flex h-8 min-w-0 items-center gap-2 rounded-sm px-2 text-ui";
  if (!who?.cellAdmin && mine.length <= 1) {
    return <span className={shell} title={who?.projects?.[project] ? `you are ${who.projects[project]} here` : undefined}><span className="hidden text-muted sm:inline">Project</span>{value}</span>;
  }
  return (
    <DropdownMenu>
      <DropdownMenuTrigger render={<button aria-label={`Project: ${project === ALL ? "all projects" : project}`} className={`press ${shell} max-w-[46vw] border border-default hover:border-strong hover:bg-sheet-hover aria-expanded:bg-sheet-hover`} />}>
        <span className="hidden text-muted sm:inline">Project</span>{value}<ChevronDown className="size-3.5 shrink-0 text-muted" aria-hidden="true" />
      </DropdownMenuTrigger>
      <DropdownMenuContent align="start" className="min-w-56">
        {who?.cellAdmin ? <>
          <DropdownMenuItem onClick={() => setState({ project: ALL })}><Mark on={project === ALL} />All projects</DropdownMenuItem>
          <DropdownMenuSeparator />
          {projects.map((p) => <DropdownMenuItem key={p} onClick={() => setState({ project: p })}><Mark on={project === p} /><span className="font-mono text-ui">{p}</span></DropdownMenuItem>)}
        </> : mine.map(([p, rung]) => (
          <DropdownMenuItem key={p} onClick={() => setState({ project: p })}><Mark on={project === p} /><span className="font-mono text-ui">{p}</span><span className="ml-auto text-xs text-muted">{rung}</span></DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

const Mark = ({ on }: { on: boolean }) => <span className="grid size-4 place-items-center" aria-hidden="true">{on && <Check className="size-4 text-accent-text" />}</span>;

/** The two views of the cell, side by side, the current one raised. A
 *  segmented switch rather than a menu: there are exactly two, and which one
 *  you are in changes the whole navigation. */
function ViewSwitch({ view, canProject, onSwitch }: { view: View; canProject: boolean; onSwitch: (v: View) => void }) {
  return (
    <div role="group" aria-label="View" className="relative hidden h-8 grid-cols-2 rounded-lg border border-default bg-sheet-subtle p-0.5 lg:grid">
      <span aria-hidden="true" className={cn("absolute inset-y-0.5 left-0.5 w-[calc(50%-2px)] rounded-sm bg-sheet shadow-thumb ring-1 ring-line-subtle transition-transform duration-base ease-settle", view === "platform" && "translate-x-full")} />
      {([["project", "Project console"], ["platform", "Platform admin"]] as const).map(([v, label]) => (
        <button key={v} aria-pressed={view === v} disabled={v === "project" && !canProject} onClick={() => onSwitch(v)}
          className={`relative z-1 rounded-sm px-3 text-ui font-medium whitespace-nowrap transition-colors duration-fast disabled:opacity-45 ${view === v ? "text-primary" : "text-muted hover:text-primary"}`}>
          {label}
        </button>
      ))}
    </div>
  );
}
