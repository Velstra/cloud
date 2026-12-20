// The board: every object in a collection, as a table that sorts, filters,
// selects, hides columns, scrolls a thousand rows without stutter, and answers
// the keyboard — j/k to move, Enter to open, Space to pick, Escape to clear.
//
// One sheet: the toolbar (what you do to the selection on the left, how you
// narrow the list on the right), the table, and a footer that says how much
// of the collection is on screen and whether it is keeping itself current.

import { useEffect, useMemo, useRef, useState } from "react";
import {
  type ColumnDef, type SortingState, type VisibilityState, flexRender,
  getCoreRowModel, getFilteredRowModel, getSortedRowModel, useReactTable,
} from "@tanstack/react-table";
import { useVirtualizer } from "@tanstack/react-virtual";
import { ArrowDown, ArrowUp, Columns3, Keyboard, RefreshCw, Search, SlidersHorizontal, Tag, X } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Checkbox } from "@/components/ui/checkbox";
import { Popover, PopoverContent, PopoverTrigger } from "@/components/ui/popover";
import { Switch } from "@/components/ui/switch";
import { Input } from "@/components/ui/input";
import {
  DropdownMenu, DropdownMenuCheckboxItem, DropdownMenuContent, DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "@/components/ui/select";
import { Tooltip, TooltipContent, TooltipTrigger } from "@/components/ui/tooltip";
import { Skeleton } from "@/components/ui/skeleton";
import { toast } from "sonner";
import { call } from "@/api/transport";
import { cellText, disagreements, idOf, nameOf, verdict, VERDICT_ORDER, VERDICT_WORD, type Resource, type Verdict } from "@/lib/model";
import { ALL, at, basePath, projectOf, routeId, type Collection } from "@/lib/schema";
import { entry, collectionActions } from "@/registry";
import { getState, setState, useStore } from "@/app/store";
import { useCan } from "@/lib/iam";
import { go } from "@/app/router";
import { useCollection } from "@/hooks/useCollection";
import { Pressed } from "./Pressed";
import { State, Sync } from "./State";
import { Named, useAsk } from "@/features/Ask";
import { UpgradeButton } from "@/features/Upgrade";
import type { WatchState } from "@/api/transport";

const PHONE = "(max-width: 640px)";
const ROW_COMPACT = 38;
const ROW_COMFORTABLE = 48;
const SKELETON_ROWS = 6;
const ANY = "any";
/** Column sizes of the master list. They are minimums: the table spreads any
 *  spare width over them, and together they fit the narrowest pane. */
const LIST_NAME = 150;
const LIST_STATUS = 116;

export function Board({ coll, selectedId, narrow, onRefreshed }: {
  coll: Collection; selectedId?: string; narrow?: boolean;
  /** Called after Refresh re-read the list, so whatever is open beside the
   *  board is re-read with it — one Refresh for the page. */
  onRefreshed?: () => void;
}) {
  const ask = useAsk();
  const project = useStore((s) => s.project);
  const who = useStore((s) => s.who);
  const density = useStore((s) => s.density);
  // How this board was left: sort, columns, filters — kept per collection, so
  // the board you tuned yesterday is the board you get today.
  const saved = getState().views[coll.id];
  const [labels, setLabels] = useState(saved?.labels ?? "");
  const loaded = useCollection(coll, labels);
  const [sorting, setSorting] = useState<SortingState>((saved?.sorting as SortingState) ?? []);
  const [visibility, setVisibility] = useState<VisibilityState>(saved?.visibility ?? {});
  const [globalFilter, setGlobalFilter] = useState(saved?.filter ?? "");
  useEffect(() => {
    setState({ views: { ...getState().views, [coll.id]: { sorting, visibility, filter: globalFilter, labels } } });
  }, [coll.id, sorting, visibility, globalFilter, labels]);
  const [kind, setKind] = useState<Verdict | null>(null);
  const [selection, setSelection] = useState<Record<string, boolean>>({});
  const can = useCan();
  const [cursor, setCursor] = useState(0);
  useEffect(() => { setSelection({}); setCursor(0); }, [coll.id, project]);
  // Beside an open detail, and on a phone, the board is a master list: the
  // name (with its project under it) and the verdict, nothing clipped. Every
  // column comes back the moment the detail closes, or from the board options
  // for whoever wants them now.
  const [full, setFull] = useState(false);
  const [mobile, setMobile] = useState(() => matchMedia(PHONE).matches);
  useEffect(() => {
    const query = matchMedia(PHONE);
    const changed = () => setMobile(query.matches);
    query.addEventListener("change", changed);
    return () => query.removeEventListener("change", changed);
  }, []);
  const asList = (!!narrow || mobile) && !full;
  const custom = entry(coll.id);
  const converges = coll.condition !== "";

  const rows = useMemo(() => {
    const base = kind ? loaded.rows.filter((r) => verdict(r, coll).kind === kind) : loaded.rows;
    return [...base].sort((a, b) =>
      VERDICT_ORDER[verdict(a, coll).kind] - VERDICT_ORDER[verdict(b, coll).kind] ||
      nameOf(a).localeCompare(nameOf(b)));
  }, [loaded.rows, kind, coll]);

  const counts = useMemo(() => loaded.rows.reduce<Partial<Record<Verdict, number>>>(
    (m, r) => { const k = verdict(r, coll).kind; m[k] = (m[k] ?? 0) + 1; return m; }, {}), [loaded.rows, coll]);

  const columns = useMemo<ColumnDef<Resource>[]>(() => [
    {
      id: "pick", size: 44, enableSorting: false, enableHiding: false,
      header: ({ table }) => (
        table.getRowModel().rows.some((row) => row.getCanSelect()) ? <Checkbox aria-label="Select every row"
          checked={table.getIsAllRowsSelected()} indeterminate={!table.getIsAllRowsSelected() && table.getIsSomeRowsSelected()}
          onCheckedChange={(v) => table.toggleAllRowsSelected(!!v)} /> : null
      ),
      cell: ({ row }) => (
        row.getCanSelect() ? <Checkbox aria-label={`Select ${idOf(row.original)}`} checked={row.getIsSelected()}
          onCheckedChange={(v) => row.toggleSelected(!!v)} onClick={(e) => e.stopPropagation()} />
          : null
      ),
    },
    {
      id: "name", accessorFn: (r) => custom.name?.(r) ?? idOf(r), header: custom.nameLabel ?? (coll.singular === "project" ? "Project" : "Name"), size: asList ? LIST_NAME : 230,
      cell: ({ row }) => (
        <span className="flex min-w-0 flex-col leading-tight">
          <span className="truncate text-[13.5px] font-medium text-[var(--accent-text)]">{custom.name?.(row.original) ?? idOf(row.original)}</span>
          {asList && project === ALL && coll.scope === "project" && <span className="truncate font-mono text-xs text-[var(--text-muted)]">{projectOf(nameOf(row.original))}</span>}
        </span>
      ),
    },
    ...(project === ALL && coll.scope === "project" && !asList ? [{
      id: "project", accessorFn: (r: Resource) => projectOf(nameOf(r)) ?? "", header: "Project", size: 130,
      cell: (x: { getValue: () => unknown }) => <span className="font-mono text-[12.5px] text-[var(--text-secondary)]">{String(x.getValue() ?? "")}</span>,
    }] : []),
    ...(converges ? [{
      id: "verdict", accessorFn: (r: Resource) => VERDICT_ORDER[verdict(r, coll).kind], header: "Status", size: asList ? LIST_STATUS : 150,
      cell: ({ row }: { row: { original: Resource } }) => <State of={row.original} coll={coll} />,
    }] : []),
    // Whether the system has caught up with the request — generation against
    // observed generation, and the collection's own agreements.
    ...(converges && !asList ? [{
      id: "sync", accessorFn: (r: Resource) => disagreements(r, coll).length, header: "Spec / observed", size: 168,
      cell: ({ row }: { row: { original: Resource } }) => <Sync of={row.original} disagree={disagreements(row.original, coll).length} />,
    }] : []),
    // The one column that tells rows apart: the first that carries a word or
    // a name, not a yes/no or a count.
    ...(asList ? [] : coll.columns).map<ColumnDef<Resource>>((c) => ({
      id: c.path, accessorFn: (r) => at(r, c.path) as any, header: c.label, size: Math.max(c.width, 120),
      cell: ({ row }) => {
        const override = custom.cells?.[c.path];
        if (override) return override(row.original);
        const v = at(row.original, c.path);
        const numeric = c.cell === "number" || c.cell === "count";
        return (
          <span className={c.cell === "mono" ? "font-mono text-[12.5px] text-[var(--text-secondary)]" : numeric ? "tabular-nums text-[var(--text-primary)]" : "text-[var(--text-secondary)]"}
            title={c.cell === "mono" ? String(v ?? "") : undefined}>
            {cellText(c, v)}
          </span>
        );
      },
    })),
  ], [coll, custom, asList, project, converges]);

  const maySelect = (r: Resource) => {
    const here = projectOf(nameOf(r)) ?? project;
    if (coll.id === "instances") return can("operate", coll, here);
    if (coll.id === "nodes") return can("administer", coll, here);
    return coll.deletable && can("write", coll, here);
  };
  const table = useReactTable({
    data: rows, columns, getRowId: (r) => nameOf(r),
    state: { sorting, columnVisibility: visibility, globalFilter, rowSelection: selection },
    onSortingChange: setSorting, onColumnVisibilityChange: setVisibility,
    onGlobalFilterChange: setGlobalFilter, onRowSelectionChange: setSelection,
    getCoreRowModel: getCoreRowModel(), getSortedRowModel: getSortedRowModel(),
    getFilteredRowModel: getFilteredRowModel(), enableRowSelection: (row) => maySelect(row.original),
    globalFilterFn: (row, _c, q) => JSON.stringify(row.original).toLowerCase().includes(String(q).toLowerCase()),
  });
  const visible = table.getRowModel().rows;

  const scroller = useRef<HTMLDivElement>(null);
  const rowH = density === "compact" ? ROW_COMPACT : ROW_COMFORTABLE;
  const [paneW, setPaneW] = useState(0);
  useEffect(() => {
    const el = scroller.current; if (!el) return;
    const ro = new ResizeObserver(() => setPaneW(el.clientWidth));
    ro.observe(el); setPaneW(el.clientWidth);
    return () => ro.disconnect();
  }, []);
  const tableW = Math.max(table.getTotalSize(), paneW);
  const virt = useVirtualizer({ count: visible.length, getScrollElement: () => scroller.current, estimateSize: () => rowH, overscan: 12 });

  // The keyboard drives the board. Not when a field has focus: `/` is how you
  // reach the filter, and typing j into it should type j.
  useEffect(() => {
    const on = (e: KeyboardEvent) => {
      if (e.defaultPrevented || e.altKey || e.ctrlKey || e.metaKey) return;
      // The board's shortcuts must never steal activation from a focused
      // control. A key can arrive on the document itself, which has no
      // ancestors to ask.
      const t = e.target;
      if (t instanceof Element && t.closest("input, textarea, select, button, a[href], summary, [contenteditable], [role=button], [role=checkbox], [role=combobox], [role=dialog], [role=listbox], [role=menu], [role=menuitem], [role=tab], [cmdk-root]")) return;
      if (!visible.length) return;
      if (e.key === "j" || e.key === "ArrowDown") { e.preventDefault(); setCursor((c) => Math.min(visible.length - 1, c + 1)); }
      else if (e.key === "k" || e.key === "ArrowUp") { e.preventDefault(); setCursor((c) => Math.max(0, c - 1)); }
      else if (e.key === "Enter" && visible[cursor]) go({ view: "board", coll: coll.id, id: routeId(coll, visible[cursor].original, project) });
      else if (e.key === " " && visible[cursor]) { e.preventDefault(); visible[cursor].toggleSelected(); }
      else if (e.key === "/") { e.preventDefault(); (document.getElementById("boardfilter") as HTMLInputElement | null)?.focus(); }
      else if (e.key === "Escape") { setSelection({}); setKind(null); }
    };
    addEventListener("keydown", on); return () => removeEventListener("keydown", on);
  }, [visible, cursor, coll.id, project]);
  useEffect(() => { setCursor((c) => Math.min(c, Math.max(visible.length - 1, 0))); }, [visible.length]);
  useEffect(() => { if (visible.length) virt.scrollToIndex(cursor); }, [cursor, visible.length, virt]);

  const selectable = new Set(rows.filter(maySelect).map(nameOf));
  const picked = Object.keys(selection).filter((k) => selection[k] && selectable.has(k));
  const pickedCanWrite = picked.every((name) => can("write", coll, projectOf(name) ?? project));
  const bulk = async (label: string, body: unknown | null, destructive = false) => {
    // **Named, not counted.** "Delete 12?" is a number somebody agrees with;
    // seeing `db-1` in the list is what makes them stop.
    if (destructive && !(await ask({
      title: `${label} ${picked.length} ${picked.length === 1 ? coll.singular : coll.title.toLowerCase()}?`,
      body: <Named ids={picked.map((n) => n.split("/").pop()!)} />,
      confirmLabel: label,
      tone: "danger",
    }))) return;
    // The revision each row is showing, so a bulk write cannot land on a
    // version that moved while the confirmation was open.
    const revision: Record<string, string> = {};
    for (const r of loaded.rows) {
      if (r.meta?.revision) revision[nameOf(r)] = String(r.meta.revision);
    }
    let ok = 0; const bad: string[] = [];
    // What did not work, by name — because a second press should retry the
    // failures and nothing else. Partial success is the normal case here.
    const refused: Record<string, boolean> = {};
    for (const name of picked) {
      const id = name.split("/").pop()!;
      const base = basePath(coll, projectOf(name) ?? project);
      try {
        const ifMatch = revision[name] ? { "if-match": revision[name] } : undefined;
        if (body === null)
          await call(`delete:${coll.id}`, "DELETE", `${base}/${encodeURIComponent(id)}`,
            undefined, undefined, ifMatch);
        else
          await call(`patch:${coll.id}`, "PATCH", `${base}/${encodeURIComponent(id)}`,
            undefined, body, ifMatch);
        ok++;
      } catch (e) { bad.push(`${id}: ${(e as Error).message}`); refused[name] = true; }
    }
    toast(ok ? `${label}: ${ok} done${bad.length ? `, ${bad.length} refused` : ""}` : "Nothing was accepted", { description: bad.slice(0, 3).join("\n") || undefined });
    setSelection(refused); loaded.refresh();
  };

  const kinds = (Object.keys(counts) as Verdict[]).sort((a, b) => VERDICT_ORDER[a] - VERDICT_ORDER[b]);
  const refresh = async () => { await loaded.refresh(); onRefreshed?.(); };
  const labelFilter = (
    <div className="relative">
      <Tag className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-[var(--text-muted)]" aria-hidden="true" />
      <Input aria-label="Filter by labels" placeholder="env=prod, tier=web" className={`h-7 pl-8 font-mono text-[12.5px] ${asList ? "w-full" : "w-[min(13rem,60vw)]"}`} value={labels}
        onChange={(e) => setLabels(e.target.value)} />
    </div>
  );
  const actionButtons = collectionActions(coll.id, !!who?.cellAdmin).filter(() => can("operate", coll)).map((a) => (
    <Pressed key={a.id} size="sm" title={a.summary} variant="outline" className={asList ? "justify-start" : ""} onPress={async () => {
      try {
        const r = await call(a.id, a.method, a.path.replace("{project}", project), undefined, a.needsBody ? {} : undefined);
        toast(a.label, { description: typeof r === "string" ? r : JSON.stringify(r).slice(0, 300) });
      } catch (e) { toast.error((e as Error).message); }
    }}>{a.label}</Pressed>
  ));

  return (
    <section className="sheet flex h-full min-h-0 flex-col overflow-hidden" aria-label={`${coll.title} list`}>
      <div className={`flex items-center gap-2 border-b border-[var(--border-subtle)] px-3 py-2.5 flex-wrap`}>
        {picked.length > 0 && (
          <div className={`arrive-up flex flex-wrap items-center gap-2 ${asList ? "w-full" : "border-r border-[var(--border-subtle)] pr-2"}`} role="group" aria-label="Selected rows">
            <span className="rounded-[4px] bg-[var(--accent-soft)] px-2 py-1 text-[12.5px] font-medium tabular-nums text-[var(--accent-text)]">{picked.length} selected</span>
            {coll.id === "instances" && <>
              <Button size="sm" variant="outline" onClick={() => bulk("Start", { spec: { desiredState: "Running" } })}>Start</Button>
              <Button size="sm" variant="outline" onClick={() => bulk("Stop", { spec: { desiredState: "Stopped" } })}>Stop</Button>
            </>}
            {coll.id === "nodes" && <UpgradeButton picked={picked} onDone={() => { setSelection({}); loaded.refresh(); }} />}
            {coll.deletable && pickedCanWrite && <Button size="sm" variant="destructive" onClick={() => bulk("Delete", null, true)}>Delete</Button>}
            <Button size="sm" variant="ghost" onClick={() => setSelection({})}>Clear</Button>
          </div>
        )}
        <div className={`relative ${asList ? "min-w-0 flex-1" : ""}`}>
          <Search className="pointer-events-none absolute top-1/2 left-2.5 size-3.5 -translate-y-1/2 text-[var(--text-muted)]" aria-hidden="true" />
          <Input id="boardfilter" aria-label="Filter rows" placeholder="Filter rows" className={`h-7 pr-12 pl-8 ${asList ? "w-full" : "w-[min(15rem,60vw)]"}`}
            value={globalFilter} onChange={(e) => setGlobalFilter(e.target.value)} />
          {globalFilter
            ? <button aria-label="Clear row filter" className="absolute top-1/2 right-1 grid size-6 -translate-y-1/2 place-items-center rounded-[3px] text-[var(--text-muted)] hover:text-[var(--text-primary)]" onClick={() => { setGlobalFilter(""); document.getElementById("boardfilter")?.focus(); }}><X className="size-3.5" /></button>
            : <kbd className="pointer-events-none absolute top-1/2 right-2 -translate-y-1/2 rounded-[3px] border border-[var(--border)] px-1 text-[10.5px] leading-4 text-[var(--text-muted)]" aria-hidden="true">/</kbd>}
        </div>
        {!asList && labelFilter}
        {converges && kinds.length > 0 && (
          <Select value={kind ?? ANY} onValueChange={(v) => setKind(!v || v === ANY ? null : v as Verdict)}>
            <SelectTrigger size="sm" aria-label="Filter by status" className={asList ? "w-[8.5rem] shrink-0" : "min-w-36"}><SelectValue>{(v: string) => v === ANY || !v ? "All statuses" : VERDICT_WORD[v as Verdict]}</SelectValue></SelectTrigger>
            <SelectContent>
              <SelectItem value={ANY}>All statuses <span className="ml-auto pl-3 tabular-nums text-[var(--text-muted)]">{loaded.rows.length}</span></SelectItem>
              {kinds.map((k) => (
                <SelectItem key={k} value={k}>
                  <span className="size-[7px] shrink-0 rounded-full" style={{ background: k === "settled" ? "var(--ok-dot)" : k === "failing" ? "var(--err-dot)" : k === "unreported" || k === "deleting" ? "var(--neutral-dot)" : "var(--warn-dot)" }} aria-hidden="true" />
                  {VERDICT_WORD[k]} <span className="ml-auto pl-3 tabular-nums text-[var(--text-muted)]">{counts[k]}</span>
                </SelectItem>
              ))}
            </SelectContent>
          </Select>
        )}
        {asList ? (
          <div className="flex shrink-0 items-center gap-1">
            <Pressed size="icon-sm" variant="ghost" aria-label="Refresh" title="Refresh" busyLabel="Refreshing…" onPress={refresh}><RefreshCw className={loaded.busy ? "animate-spin" : ""} /></Pressed>
            <Popover>
              <PopoverTrigger render={<Button size="icon-sm" variant="ghost" className="relative" aria-label={labels ? "Board options, a label filter is on" : "Board options"} title="Board options" />}>
                <SlidersHorizontal />{labels && <span aria-hidden="true" className="absolute top-1 right-1 size-1.5 rounded-full bg-[var(--accent)]" />}
              </PopoverTrigger>
              <PopoverContent align="end" className="grid w-72 gap-3 p-3">
                <div className="grid gap-1.5"><span className="text-xs font-medium text-[var(--text-secondary)]" aria-hidden="true">Filter by labels</span>{labelFilter}</div>
                {actionButtons.length > 0 && <div className="grid gap-1.5">{actionButtons}</div>}
                {(narrow || mobile) && (
                  <label className="flex items-center justify-between gap-3 text-[13px] text-[var(--text-primary)]">
                    Show every column
                    <Switch checked={full} onCheckedChange={(v) => setFull(!!v)} aria-label="Show every column" />
                  </label>
                )}
              </PopoverContent>
            </Popover>
          </div>
        ) : (
          <div className="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-1.5">
            {actionButtons}
            {(narrow || mobile) && (
              <Button size="sm" variant="ghost" aria-pressed={full} onClick={() => setFull(false)} title="Back to the list">As a list</Button>
            )}
            <DropdownMenu>
              <DropdownMenuTrigger render={<Button size="sm" variant="ghost" />}><Columns3 /> Columns</DropdownMenuTrigger>
              <DropdownMenuContent align="end">
                {table.getAllLeafColumns().filter((c) => c.getCanHide()).map((c) => (
                  <DropdownMenuCheckboxItem key={c.id} checked={c.getIsVisible()} onCheckedChange={(v) => c.toggleVisibility(!!v)}>
                    {String(c.columnDef.header)}
                  </DropdownMenuCheckboxItem>
                ))}
              </DropdownMenuContent>
            </DropdownMenu>
            <Pressed size="sm" variant="outline" busyLabel="Refreshing…" onPress={refresh}><RefreshCw className={loaded.busy ? "animate-spin" : ""} />Refresh</Pressed>
          </div>
        )}
      </div>

      {loaded.error && <p className="banner m-3 mb-0" data-tone="failing" role="alert">{loaded.error}</p>}

      <div ref={scroller} className="min-h-0 flex-1 overflow-auto overscroll-contain">
        <table className="border-collapse text-[13px]" style={{ tableLayout: "fixed", width: tableW }}>
          <thead className="sticky top-0 z-10 bg-[var(--sheet-subtle)]">
            {table.getHeaderGroups().map((hg) => (
              <tr key={hg.id}>
                {hg.headers.map((h) => (
                  <th key={h.id} style={{ width: h.getSize() }}
                    className="h-9 border-b border-[var(--border-subtle)] px-3 text-left text-xs font-medium whitespace-nowrap text-[var(--text-muted)] first:pl-4"
                    aria-sort={h.column.getCanSort() ? h.column.getIsSorted() === "asc" ? "ascending" : h.column.getIsSorted() === "desc" ? "descending" : "none" : undefined}>
                    {h.column.getCanSort() ? <button className="-mx-1 inline-flex min-h-6 items-center gap-1 rounded-[3px] px-1 select-none hover:text-[var(--text-primary)]" onClick={h.column.getToggleSortingHandler()}>
                      {flexRender(h.column.columnDef.header, h.getContext())}
                      {h.column.getIsSorted() === "asc" && <ArrowUp className="size-3" />}
                      {h.column.getIsSorted() === "desc" && <ArrowDown className="size-3" />}
                    </button> : flexRender(h.column.columnDef.header, h.getContext())}
                  </th>
                ))}
              </tr>
            ))}
          </thead>
          <tbody style={{ height: virt.getTotalSize(), width: tableW }} className="relative block">
            {loaded.loading && !visible.length && Array.from({ length: SKELETON_ROWS }, (_, i) => (
              <tr key={i} className="absolute left-0 flex w-full items-center gap-6 border-b border-[var(--border-subtle)] px-4" style={{ top: i * rowH, height: rowH }} aria-hidden="true">
                <td className="w-4"><Skeleton className="size-4" /></td>
                <td className="w-[28%]"><Skeleton className="h-3" style={{ width: `${70 - (i % 3) * 12}%` }} /></td>
                <td className="w-[18%]"><Skeleton className="h-3 w-2/3" /></td>
                <td className="flex-1"><Skeleton className="h-3 w-1/3" /></td>
              </tr>
            ))}
            {virt.getVirtualItems().map((vi) => {
              const row = visible[vi.index]; const r = row.original;
              const selected = selectedId === routeId(coll, r, project) || selectedId === routeId(coll, r, ALL);
              const isCursor = vi.index === cursor;
              const open = () => go({ view: "board", coll: coll.id, id: routeId(coll, r, project) });
              return (
                <tr key={row.id} aria-selected={selected} data-changed={loaded.changed.has(nameOf(r)) || undefined}
                  className={`absolute left-0 table cursor-pointer border-b border-[var(--border-subtle)] transition-colors duration-[var(--dur-fast)] ${selected ? "bg-[var(--sheet-selected)]" : row.getIsSelected() ? "bg-[color-mix(in_srgb,var(--accent-soft)_60%,transparent)]" : isCursor ? "bg-[var(--sheet-hover)]" : "hover:bg-[var(--sheet-hover)]"}`}
                  style={{
                    top: vi.start, height: rowH, tableLayout: "fixed", width: tableW,
                    boxShadow: selected ? "inset 3px 0 0 var(--accent)" : isCursor ? "inset 2px 0 0 var(--border-control)" : undefined,
                  }}
                  onClick={open} onMouseEnter={() => setCursor(vi.index)}>
                  {row.getVisibleCells().map((cell) => (
                    <td key={cell.id} style={{ width: cell.column.getSize() }} className="truncate px-3 align-middle first:pl-4">
                      {flexRender(cell.column.columnDef.cell, cell.getContext())}
                    </td>
                  ))}
                </tr>
              );
            })}
          </tbody>
        </table>
        {!loaded.loading && !visible.length && !loaded.error && (
          <div className="grid place-items-center px-6 py-14 text-center">
            <p className="text-[14px] font-medium text-[var(--text-primary)]">{globalFilter || kind || labels ? "Nothing matches these filters." : emptyLine(coll.title)}</p>
            <p className="mt-1 max-w-sm text-[13px] text-[var(--text-muted)]">
              {globalFilter || kind || labels ? "Clear a filter to see more." : coll.creatable && can("write", coll) ? `Use New ${coll.singular} to create the first one.` : "Nothing has been created here."}
            </p>
          </div>
        )}
      </div>
      <footer className="flex flex-wrap items-center gap-x-2 gap-y-1 border-t border-[var(--border-subtle)] bg-[var(--sheet-subtle)] px-4 py-2 text-xs text-[var(--text-muted)]">
        <span className="tabular-nums">Showing {visible.length} of {loaded.rows.length}</span>
        <span aria-hidden="true">·</span><Live state={loaded.live} />
        {loaded.revision && <><span aria-hidden="true">·</span><span className="tabular-nums" title="The list revision this board was read at">revision <span className="font-mono">{loaded.revision}</span></span></>}
        {loaded.truncated && <span className="w-full text-[var(--warn)]" role="status">This list did not finish loading. Narrow it with a filter or labels.</span>}
        <Tooltip>
          <TooltipTrigger render={<span tabIndex={0} className="ml-auto hidden items-center gap-1.5 rounded-[3px] lg:inline-flex" />}>
            <Keyboard className="size-3.5" aria-hidden="true" />Keyboard shortcuts
          </TooltipTrigger>
          <TooltipContent>j / k move · Enter opens · Space selects · / filters · Esc clears</TooltipContent>
        </Tooltip>
      </footer>
    </section>
  );
}

/**
 * Whether this board is keeping itself up to date.
 *
 * The third state is not decoration: it is the thing that tells somebody the
 * screen will not change on its own and they should press Refresh — which
 * otherwise they find out by waiting.
 */
function Live({ state }: { state: WatchState }) {
  const [label, dot, why, busy] =
    state === "live" ? ["watch stream connected", "var(--ok-dot)", "changes arrive as they happen", false]
    : state === "connecting" ? ["connecting…", "var(--neutral-dot)", "opening the stream", true]
    : state === "dropped" ? ["reconnecting…", "var(--warn-dot)", "the stream dropped; it is being reopened", true]
    : ["no live updates", "var(--neutral-dot)", "this board re-reads on its own clock and when you press Refresh", false];
  return (
    <span className="inline-flex items-center gap-1.5" title={why} role="status">
      <span className={`size-1.5 rounded-full ${busy ? "breathing" : ""}`} style={{ background: dot }} aria-hidden="true" />{label}
    </span>
  );
}

/** "No volumes yet." for a plural, "Nothing in Ceph yet." for a name. */
function emptyLine(title: string): string {
  return /s$/.test(title) ? `No ${title.toLowerCase()} yet.` : `Nothing in ${title} yet.`;
}
