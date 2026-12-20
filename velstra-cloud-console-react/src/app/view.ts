// The two ways of looking at the cell, and what decides between them.
//
// "Platform admin" is the operator's view of every project at once — the
// `ALL` scope — with the cell's own collections (hosts, pools, releases,
// accounts) in the navigation. "Project console" is one project as its
// members see it. The switch between them is offered only to a cell
// operator: for anybody else there is no platform view to switch to, and the
// API would refuse every read it would make.

import { ALL, groups } from "@/lib/schema";

export type View = "platform" | "project";

export const viewOf = (project: string): View => project === ALL ? "platform" : "project";

/** The sider's groups for this person in this view. An operator in the
 *  project console gets the project's own navigation; everybody else gets
 *  what they always had. */
export const railGroups = (cellAdmin: boolean, project: string) =>
  groups(cellAdmin && viewOf(project) === "platform");

/** Where "Project console" goes: the project last shown, if it still exists,
 *  or the first one. `undefined` when the cell has none. */
export const projectTarget = (last: string, projects: string[]) =>
  last && projects.includes(last) ? last : projects[0];
