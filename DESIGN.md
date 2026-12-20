---
version: skyline
name: Velstra Cloud
description: Compact operational console for cloud administrators and project members.
colors:
  accent: "#1668dc"
  canvas: "#eff3f8"
  sheet: "#ffffff"
  sider: "#1f2329"
  foreground: "#141923"
  mark: "#EE4C31"
typography:
  sans:
    fontFamily: "IBM Plex Sans Variable, system-ui, sans-serif"
  mono:
    fontFamily: "IBM Plex Mono, ui-monospace, monospace"
rounded:
  control: "4px"
  sheet: "6px"
  overlay: "8px"
spacing:
  navigation: "220px"
  navigation-compact: "56px"
  header: "48px"
components:
  sheet: {}
  banner: {}
  meter: {}
  ring: {}
---

# Velstra Cloud design: Skyline

## Overview

A working cloud console for infrastructure operators and project members. The
layout follows the Skyline concept
(`cloud-design-concepts/velstra-skyline.html`). It has a graphite sider, a
light 48px header, white sheets on a cool canvas, and one blue accent. The
signature is that the requested spec and the observed state appear side by
side everywhere: in the board's Spec / observed column, in the detail's verdict
banner, and in its comparison table. Prefer facts that can be scanned over
explanatory paragraphs. Avoid marketing heroes and decorative charts.

## Brand

The mark is the official strata mark from `assets/brand/cloud.svg`. It is
inlined in `components/brand/Mark.tsx` with the top stratum in `#EE4C31` and
the base in `currentColor`, and it is never a generic cloud icon.
`public/favicon.svg` is the same mark, with a light base under a dark
`prefers-color-scheme`.

## Colors

The canonical source is `velstra-cloud-console-react/src/index.css`.

| Role | Light | Dark |
|---|---|---|
| Canvas / sheet / subtle sheet | #eff3f8 / #ffffff / #f7f9fc | #101318 / #171b22 / #1c212a |
| Text primary / secondary / muted | #141923 / #3c4656 / #5f6b7c | #eef2f6 / #c1c8d4 / #8f9aaa |
| Accent fill / accent text | #1668dc / #1668dc | #2f6fd6 / #5a9bf8 |
| Control boundary | #8a94a4 | white 36% |
| Settled / drifting / failing text | #17803d / #b45309 / #c42336 | #4cc38a / #f0a442 / #f46b78 |
| Sider | #1f2329 | #13171d |

Every text pair meets WCAG 2.2 AA (4.5:1), and control boundaries meet 3:1, in
both themes. The muted tier is the lowest text colour allowed. Signals always
pair colour with a word (Running, Failed, Updating) and a dot.

### Tokens as Tailwind utilities

The values live once, as CSS variables in `:root` and
`:root[data-theme="dark"]`. Tailwind's `@theme inline` block in index.css
only names them, so every utility follows the theme without a class change.
Components use these utilities; an arbitrary value (`text-[13px]`,
`bg-[var(--sheet)]`) is a token that is missing, not a shortcut. Inline
`style` is left for values that are computed: widths, percentages, ring
offsets, positions, grid templates built from data.

| Group | Utilities |
|---|---|
| Text | `text-primary` · `text-secondary` · `text-muted` · `text-disabled` · `text-on-accent` |
| Fills | `bg-canvas` · `bg-sheet` · `bg-sheet-subtle` · `bg-sheet-hover` · `bg-sheet-selected` · `bg-overlay` · `bg-header` · `bg-input` · `bg-scrim` · `bg-terminal` |
| Lines | `border-subtle` · `border-default` · `border-strong` · `border-control`; `line`, `line-subtle`, `line-strong` for `bg-` / `ring-` / `divide-` |
| Accent | `accent` · `accent-hover` · `accent-soft` · `accent-text` · `accent-border` · `focus-ring` (any colour utility) |
| Signals | `ok` / `warn` / `err`, each with `-dot` and `-soft`; `settled` · `drifting` · `failing`; `neutral-dot`; `danger-fill` / `danger-hover` |
| Sider | `sider` · `sider-sub` · `sider-hover` · `sider-text` · `sider-muted` · `sider-active` · `sider-selected` · `sider-border` · `sider-field` · `sider-control` · `sider-failing` · `sider-drifting` |
| Type | `text-2xs` 10 · `text-kbd` 10.5 · `text-pip` 11 · `text-tag` 11.5 · `text-xs` 12 · `text-ui` 13 · `text-sm` 14 · `text-title` 15 · `text-lead` 17 · `text-heading` 19 · `text-page` 21 · `text-display` 28; `leading-title`, `leading-subhead`; `tracking-sheet` / `-title` / `-wordmark` / `-figure`; `font-book` (450) |
| Shape | `rounded-xs` 3 · `rounded-sm` 4 · `rounded-lg` 6 · `rounded-xl` 8 |
| Depth | `shadow-sheet` · `shadow-raised` · `shadow-overlay` · `shadow-thumb`; `inset-shadow-rule` (selected row) · `-cursor` · `-changed` · `-hairline` |
| Motion | `duration-press` / `-fast` / `-base` / `-slow` / `-exit` · `ease-enter` / `-exit` / `-settle` · `animate-arrive-up` / `-right` · `animate-tick` · `animate-shimmer` · `animate-noticed` · `animate-meter-fill` / `-ring-fill`; the `still:` variant |
| Frame | `h-header` · `w-sider` · `w-sider-compact` |

Every size but `text-ui` carries its line-height. `text-ui` takes its parent's,
because it sits in tables and heads that set their own. `cn()` (`lib/cn.ts`)
is the stock class merger taught these names, so `cn("text-ui", "text-muted")`
keeps both a size and a colour.

## Typography

The sans face is IBM Plex Sans (variable), and IBM Plex Mono is used for
identifiers, addresses, sizes, revisions and generations. Both are
self-hosted through `@fontsource-variable/ibm-plex-sans` and
`@fontsource/ibm-plex-mono` (400/500). There is no CDN. Plex replaces Geist on
purpose: it has an engineered, technical character without being the default
face of every other console.

- Body text is 14px, and table and control text is 13px. Labels are never
  smaller than 12px, and capitals are never tracked out.
- Page titles are 21px semibold. Sheet titles are 15px semibold, and the
  detail name is 19px.
- Every number, IP, size and count uses tabular figures.
- Headings use `text-wrap: balance`, and short prose uses `text-wrap: pretty`.
- Product copy is English, in sentence case.

## Layout

- **Sider.** The sider is 220px and grouped by task (`groups()` /
  `GROUP_ORDER`). Groups are foldable and show counts. The active item is
  filled with the accent. The sider compacts to a 56px icon rail. On a phone
  it is a drawer behind a scrim.
- **Header.** The header is 48px. It holds the cell chip, the project
  selector, the Project console / Platform admin switch (cell operators only),
  search with ⌘K, the attention bell, the theme toggle and the account menu. On
  a phone, search, view and appearance fold into the account menu.
- **Page.** Every page opens with a crumb line, a title and its primary
  action on the right.
- **Overview.** The overview is tiles, then a two-column grid: capacity or
  quota, attention and recent instances on the left; facts and recent
  activity on the right. Tiles fill their row for any count (a wrapping
  flex row whose tiles grow from 10.5rem):
  three tiles never leave a fourth slot empty.
- **Board.** A board is one sheet: toolbar, table and footer. The footer reads
  "Showing n of m · watch stream · revision N". The detail opens beside the
  board in a resizable split, and on a phone it takes the full width with a
  back link. Beside a detail, and on a phone, the board is a master list: one
  toolbar row (filter, status, Refresh as an icon, and a Board options popover
  with the label filter, collection actions and "Show every column"), and
  only the name (project under it in all projects) and the status. The full
  table returns when the detail closes. The split handle is a 1px line that
  takes the accent and shows its grip on hover, drag and keyboard focus;
  arrow keys, Home and End move it.
- **Detail.** The detail has a header sheet (name, status, actions, summary
  facts), then line tabs: Overview, Diagnostics, Activity, Related and
  Technical. The head's actions are one row from md up; the title truncates
  before they wrap. The head shows only what the state asks for first: the
  verdict's primary (Inspect placement for a refused object, for operators),
  the registry's `quick` edits (Start/Stop/Reboot, Cordon/Evacuate, a move
  under way), Edit, and "More". Everything else is in the More menu: the
  registry's `more` edits, the API's verbs, and Delete last, in red, through
  Ask. One Refresh per screen: beside the board it is the board's, and it
  re-reads the open detail too; on a phone the detail has its own icon.
- **Scrolling.** Tables scroll inside their sheet, so the page never scrolls
  sideways.

## Elevation & Depth

- Borders separate sheets.
- Shadows are only for overlays (menus, popovers, dialogs, the palette, the
  phone drawer) and for a hovered overview tile.
- Selection is a blue wash with an inset 3px accent rule.

## Shapes

- Controls have a 4px radius, sheets 6px, and dialogs and the palette 8px.
  Nested radii are the inner radius plus the padding.
- Capacity is shown as rings for the three headline dimensions and meters for
  the rest. Both fill once, on arrival. Both are `role="meter"` with real
  values. A dimension with no limit says so; it is never shown as zero.

## Motion

Tokens (index.css), with the utility that uses each:

| Token | Utility | Value | Use |
|---|---|---|---|
| `--dur-press` | `duration-press` | 100ms | button press scale (0.97) |
| `--dur-fast` | `duration-fast` | 140ms | hover, colour, chevrons, badges |
| `--dur-base` | `duration-base` | 220ms | overlays, sider width, group fold, tab indicator, arrivals |
| `--dur-slow` | `duration-slow` | 320ms | meter and ring fill |
| `--dur-exit` | `duration-exit` | 120ms | every exit (exits are faster than entrances) |
| `--ease-out` | `ease-enter` | cubic-bezier(0.23, 1, 0.32, 1) | entrances |
| `--ease-in` | `ease-exit` | cubic-bezier(0.55, 0, 1, 0.45) | exits |
| `--ease-settle` | `ease-settle` | cubic-bezier(0.32, 0.72, 0, 1) | position and size changes |

The motions several components share are Tailwind `@utility` rules in
index.css: `press`, `breathing`, `overlay-pop`, `overlay-dialog`,
`overlay-palette` and `overlay-scrim`. They need a separate timing per
property, or a `transform` that composes with a centred dialog's `translate`,
which plain utilities cannot say. The one-off animations are `animate-*`
theme tokens, used where they happen.

- **Route changes** cross-fade the main area through the View Transitions
  API, after the new screen has drawn. A second navigation that interrupts one
  is not an error.
- **Overlays** (Base UI) scale from 0.96 and fade from their trigger's
  `--transform-origin`. Exits are shorter and use ease-in.
- **Sider collapse** animates the width. **Group folds** animate grid rows.
  The **tab indicator** slides.
- **Status pulse** only while an object is converging. **Skeletons**
  shimmer, a **changed row** is highlighted once, and **counts** tick when
  they change.
- **Interruptible:** everything interactive is a CSS transition, never a
  keyframe that must finish.
- **No bounce and no layout shift.**
- **Reduced motion:** both `prefers-reduced-motion` and the app's
  `data-motion="reduced"` set every duration to 0.01ms. The `still:` variant
  matches either one, and components use it for their still equivalents:
  the pulse becomes a static ring, and a changed row becomes an inset accent
  rule. The check is recorded in the browser test and in the review shots.

## Components

Tokens flow from index.css through Tailwind's `@theme inline` names into
the shared `components/ui` primitives. index.css holds only what is global:
tokens, the base layer, keyframes, the shared motion utilities, view
transitions, scrollbars, the xyflow overrides and reduced motion.

- **Shared surfaces** (`components/ui/surface.ts`, imported as `surface`):
  `sheet`, `sheetHead`, `sheetTitle`, `sheetBody`, `pageTitle`, `crumbs`,
  `link`, `subhead`, `kv`, `metaKey` / `metaValue`, `shimmer`, and the cva
  variants `banner({ tone })` and `countPip({ tone })`. Components compose
  them with `cn()`.
- **Frame** (`app/`): `Shell` frames the page. `Sider` and `Header` own
  navigation, `Palette` owns search, and `Inbox` with `app/attention.ts` owns
  the attention inbox.
- **Data:** `app/census.ts` owns the shared inventory snapshot. `Board` owns
  selection.
- **Behaviour:** `Pressed` owns asynchronous buttons, `Form` owns validation,
  and `Ask` owns confirmation.
- **Detail parts:** `Pane` and `DetailParts` hold the header sheet, the
  verdict banner and the comparison table.
- **Action menu:** `surface.actionList` makes every row of a popover
  menu the same — full width, left aligned, one icon column — whatever button
  the action brings; groups are divided by a hairline, `data-tone="danger"`
  is red. Submenus open to the side with a chevron right, never a "▾" glyph.
- **Native selects** share the Base UI trigger's height, border, radius,
  chevron and focus ring (base layer in index.css); they stay native where
  the contract says so.
- **Disclosures:** every `<summary>` gets the same chevron that turns a
  quarter on open; a summary that draws its own `.chevron` keeps it.
- **Loading:** the overview ships with the page. The workspace (board,
  detail, forms), the map, the account pages and the palette are fetched when
  first needed, behind a skeleton of the page's shape; the palette is
  prefetched once the page is idle.

## Do's and Don'ts

- Show stale, incomplete and failed reads explicitly; never infer health from missing data.
- Show requested changes separately from observed completion.
- Keep disk erasure and permission consequences visible before confirmation.
- Put extended explanations behind disclosure; retain clear labels and error recovery.
- Keep project-qualified resource links when viewing all projects.
- Do not invent metrics: no cost tile, no health score; only what the API returns.
