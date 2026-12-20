// A collection's page: its title and primary action over the board, and —
// when an object or a new one is open — the pane beside it. The board stays
// on screen with the open row selected, so moving through the rows is one
// click each, not back-and-forth.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { useState } from "react";
import { Info, Plus } from "lucide-react";
import { toast } from "sonner";
import { Button } from "@/components/ui/button";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { ResizableHandle, ResizablePanel, ResizablePanelGroup } from "@/components/ui/resizable";
import { useCan } from "@/lib/iam";
import { ALL, routeId, type Collection } from "@/lib/schema";
import type { Resource } from "@/lib/model";
import { go, href, type Route } from "@/app/router";
import { useStore } from "@/app/store";
import { collectionChanged } from "@/hooks/useCollection";
import { Board } from "./Board";
import { Detail } from "./Detail";
import { Form as ResourceForm } from "./Form";
import { MintedBox, MintedDialog, hasMinted, type Minted } from "./Join";
import { Pane } from "./Pane";
import { Pressed } from "./Pressed";

type BoardRoute = Extract<Route, { view: "board" }>;
/** A credential minted by a create, with the object it belongs to. Held by
 *  the caller, above this page, so leaving and coming back does not lose the
 *  only copy there will ever be. */
export type MintedHold = { coll: string; id: string; minted: Minted; resource: Resource };

// On a phone an open detail takes the whole width: the list and the handle go.
const PHONE_SPLIT = [
  "h-full",
  "max-md:data-[detail=true]:[&>[data-slot=resizable-panel]:first-child]:hidden! max-md:data-[detail=true]:[&>[data-slot=resizable-handle]]:hidden!",
  "max-md:data-[detail=true]:[&>[data-slot=resizable-panel]:last-child]:flex-[1_1_100%]!",
].join(" ");

export function Workspace({ coll, route, onChanged, minted, setMinted }: {
  coll: Collection; route: BoardRoute; onChanged: () => void; minted: MintedHold | null; setMinted: (m: MintedHold | null) => void;
}) {
  const open = !!(route.id || route.mode === "new");
  const [refreshed, setRefreshed] = useState(0);
  return (
    <>
    <ResizablePanelGroup orientation="horizontal" className={PHONE_SPLIT} data-detail={open}>
      <ResizablePanel id="list" defaultSize={open ? "40%" : "100%"} minSize="28%">
        <div className="flex h-full min-w-0 flex-col gap-4 px-4 py-4 md:px-6 md:py-5">
          <PageHead coll={coll} />
          <div className="min-h-0 flex-1"><Board key={coll.id} coll={coll} selectedId={route.id} narrow={open} onRefreshed={() => setRefreshed((n) => n + 1)} /></div>
        </div>
      </ResizablePanel>
      {open && (
        <>
          <ResizableHandle withHandle aria-label="Resize the list and the detail" />
          <ResizablePanel id="detail" defaultSize="60%" minSize="40%">
            <div className="h-full">
              {route.mode === "new"
                ? <NewPane coll={coll} onChanged={onChanged} minted={minted?.coll === coll.id ? minted : null} setMinted={setMinted} />
                : <Detail key={route.id} coll={coll} id={route.id!} mode={route.mode === "edit" ? "edit" : undefined} onChanged={onChanged} refreshed={refreshed} />}
            </div>
          </ResizablePanel>
        </>
      )}
    </ResizablePanelGroup>
    {/* Outside any menu, so a token minted from one outlives the menu. */}
    <MintedDialog />
    </>
  );
}

function PageHead({ coll }: { coll: Collection }) {
  const can = useCan();
  const project = useStore((s) => s.project);
  return (
    <div className="grid gap-1">
      <nav aria-label="Breadcrumb" className={surface.crumbs}>
        <a href={href({ view: "overview" })}>{coll.scope === "project" ? project === ALL ? "All projects" : project : "Cell"}</a>
        <span aria-hidden="true">/</span><span>{coll.group}</span>
      </nav>
      <div className="flex flex-wrap items-center gap-x-3 gap-y-2">
        <h1 className={surface.pageTitle}>{coll.title}</h1>
        {coll.blurb && (
          <Popover>
            <PopoverTrigger render={<Button size="icon-sm" variant="ghost" aria-label={`About ${coll.title.toLowerCase()}`} />}><Info /></PopoverTrigger>
            <PopoverContent align="start" className="w-80 p-3.5 text-ui leading-relaxed text-secondary">{coll.blurb}</PopoverContent>
          </Popover>
        )}
        {coll.creatable && can("write", coll) && (
          <Button className="ml-auto" onClick={() => go({ view: "board", coll: coll.id, mode: "new" })}><Plus />New {coll.singular}</Button>
        )}
      </div>
    </div>
  );
}

/** A registration's credential, held on screen until it is copied. It is
 *  shown once by the API — only a digest is kept — so the page must not move
 *  on by itself the way every other create does. */
function NewPane({ coll, onChanged, minted, setMinted }: { coll: Collection; onChanged: () => void; minted: MintedHold | null; setMinted: (m: MintedHold | null) => void }) {
  const can = useCan();
  const project = useStore((s) => s.project);
  const back = () => go({ view: "board", coll: coll.id });
  return (
    <Pane coll={coll} title={`New ${coll.singular}`} onClose={back}>
      {minted ? (
        <div className={cn(surface.sheet, "grid gap-3 px-5 py-5")}>
          <p className="text-sm text-secondary">
            <span className="font-medium text-primary">{minted.id}</span> is registered. This is what the machine joins with.
          </p>
          <MintedBox minted={minted.minted} what={`the ${coll.singular}`} resource={minted.resource} />
          <div>
            <Pressed size="sm" onPress={() => { const id = minted.id; setMinted(null); go({ view: "board", coll: coll.id, id }); }}>I have copied it</Pressed>
          </div>
        </div>
      ) : !coll.creatable || !can("write", coll) ? (
        <p role="alert" className={surface.banner()}>You do not have permission to create {coll.title.toLowerCase()} here.</p>
      ) : (
        <div className={cn(surface.sheet, "px-5 py-5")}>
          <ResourceForm coll={coll}
            onDone={(r, answer) => {
              const id = r.meta.name.split("/").pop()!;
              onChanged(); collectionChanged(coll.id);
              if (hasMinted(answer)) {
                // Shown once and only here: a node or pool answers its create
                // with the credential a machine joins with, and the object's
                // page cannot show it later. Stay until it is copied.
                setMinted({ coll: coll.id, id, minted: answer, resource: r });
                return;
              }
              toast.success(`${id} created`, coll.condition ? { description: "Tracking deployment status." } : undefined);
              go({ view: "board", coll: coll.id, id: routeId(coll, r, project) });
            }}
            onCancel={back} />
        </div>
      )}
    </Pane>
  );
}
