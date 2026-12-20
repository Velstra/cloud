// One icon per collection and one per group. The sider shows group icons
// when it is open and collection icons when it is folded to a strip, where
// the icon is the only thing that tells two links apart.

import {
  Box, Monitor, HardDrive, Link, Waypoints, Network, Cable, ShieldCheck, RadioTower, Library, Disc3,
  MoveRight, Server, CalendarClock, Package, RefreshCcw, CalendarSync, Camera, CloudUpload, ArchiveRestore,
  CalendarDays, ScrollText, Cpu, Gauge, Radio, Route, Globe2, Scale, Database, ChartNoAxesColumn, ListChecks,
  Users, Blocks, KeyRound, FolderTree, Building2, LayoutDashboard, Workflow, Receipt, type LucideIcon,
} from "lucide-react";

export const collectionIcons: Record<string, LucideIcon> = {
  instances: Monitor, volumes: HardDrive, attachments: Link, networks: Waypoints,
  subnets: Network, ports: Cable, "security-groups": ShieldCheck, "image-sources": RadioTower,
  families: Library, images: Disc3, migrations: MoveRight, nodes: Server,
  "maintenance-windows": CalendarClock, releases: Package, rollouts: RefreshCcw,
  "snapshot-schedules": CalendarSync, captures: Camera, "backup-targets": CloudUpload,
  backups: ArchiveRestore, "backup-schedules": CalendarDays, audit: ScrollText,
  "device-classes": Cpu, flavors: Gauge, "bgp-peers": Radio, routers: Route,
  floatingips: Globe2, "load-balancers": Scale, pools: Database, usage: ChartNoAxesColumn,
  operations: ListChecks, users: Users, "ceph-clusters": Blocks, roles: KeyRound,
  folders: FolderTree, projects: Building2,
};

export const iconOf = (collectionId: string): LucideIcon => collectionIcons[collectionId] ?? Box;

/** Keyed by the schema's group name, which is the same for both audiences;
 *  the label shown is the audience's own word for it. */
export const groupIcons: Record<string, LucideIcon> = {
  Compute: Monitor, Storage: Database, Network: Waypoints, Hardware: Server, Records: ScrollText, Access: KeyRound,
};

export const pageIcons = { overview: LayoutDashboard, map: Workflow, spend: Receipt } as const;
