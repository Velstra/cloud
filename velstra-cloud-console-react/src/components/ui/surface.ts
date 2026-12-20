// The Skyline surfaces, as Tailwind classes in one place: what a sheet, a
// banner, a crumb line or a count looks like. Components compose them with
// cn(); the ones with tones are cva variants. Import as a namespace —
// `surface.sheet`, `surface.banner({ tone })` — so the names read as what
// they are and never collide with a local `link`.

import { cva, type VariantProps } from "class-variance-authority";

/** The one surface data sits on: a border for structure, a shadow only a breath. */
export const sheet = "min-w-0 rounded-lg border border-subtle bg-sheet shadow-sheet";
export const sheetHead = "flex min-h-13 items-center justify-between gap-3 border-b border-subtle px-5 py-3";
export const sheetTitle = "m-0 text-title/title font-semibold tracking-sheet text-primary";
export const sheetBody = "px-5 py-4.5";

/** Every page opens with a crumb line and a title. */
export const pageTitle = "m-0 text-page font-semibold text-primary";
export const crumbs = "flex flex-wrap items-center gap-1.5 text-xs/normal text-muted [&_a]:text-muted [&_a]:decoration-1 [&_a]:underline-offset-2 [&_[aria-current]]:font-medium [&_[aria-current]]:text-primary";

export const link = "font-medium text-accent-text decoration-1 underline-offset-2";

/** A heading inside a sheet: sentence case, never tracked-out capitals. */
export const subhead = "text-ui/subhead font-semibold text-primary";

/** Keys and values: a label column, then the value, both at reading size. */
export const kv = "grid grid-cols-[minmax(104px,150px)_minmax(0,1fr)] gap-x-4 gap-y-2.5 text-ui [&_dt]:text-muted [&_dd]:m-0 [&_dd]:text-primary [&_dd]:wrap-anywhere";

/** A field the overview and the detail's summary share. */
export const metaKey = "block text-xs/normal text-muted";
export const metaValue = "block text-sm font-medium text-primary wrap-anywhere";

/** A count on a tab or a tile, tinted by what it counts. */
export const countPip = cva(
  "inline-flex h-4.5 min-w-4.5 items-center justify-center rounded-full px-1.5 text-pip/none font-semibold tabular-nums",
  {
    variants: {
      tone: {
        neutral: "bg-sheet-subtle text-secondary",
        failing: "bg-err-soft text-err",
        drifting: "bg-warn-soft text-warn",
      },
    },
    defaultVariants: { tone: "neutral" },
  },
);

/** A verdict banner: a soft fill and a 3px rule on the reading edge. */
export const banner = cva(
  "flex flex-wrap items-center justify-between gap-x-4 gap-y-3 rounded-sm border-l-3 px-4 py-3 text-ui/normal text-primary",
  {
    variants: {
      tone: {
        neutral: "border-l-neutral-dot bg-sheet-subtle",
        failing: "border-l-err-dot bg-err-soft",
        drifting: "border-l-warn-dot bg-warn-soft",
        action: "border-l-warn-dot bg-warn-soft",
        settled: "border-l-ok-dot bg-ok-soft",
        info: "border-l-accent bg-accent-soft",
      },
    },
    defaultVariants: { tone: "neutral" },
  },
);

export type BannerTone = NonNullable<VariantProps<typeof banner>["tone"]>;

/**
 * A menu of actions inside a popover: every row the same — full width, left
 * aligned, an icon in the same column — whatever button variant the action
 * brings with it. Groups are divided by a hairline; a `data-tone="danger"`
 * row is red. The rules reach into the buttons, so they outrank the button's
 * own variant classes by specificity (the icon size needs `!`, as the button
 * sizes its icons through a descendant selector of its own).
 */
export const actionList = [
  "[&>[role=group]+[role=group]]:mt-1 [&>[role=group]+[role=group]]:border-t [&>[role=group]+[role=group]]:border-subtle [&>[role=group]+[role=group]]:pt-1",
  "[&_button]:h-8 [&_button]:w-full [&_button]:justify-start [&_button]:gap-2 [&_button]:rounded-sm [&_button]:border-0 [&_button]:bg-transparent [&_button]:px-2.5",
  "[&_button]:text-left [&_button]:font-book [&_button]:text-primary [&_button]:shadow-none [&_button:disabled]:opacity-50",
  "[&_button>span]:place-items-[center_start] [&_button>span>span:first-child]:gap-2",
  "[&_button_svg]:size-3.75! [&_button_svg]:flex-none [&_button_svg]:text-muted [&_button_svg:last-child:not(:first-child)]:ml-auto",
  "[&_button:hover:not(:disabled)]:bg-sheet-hover [&_button[data-popup-open]]:bg-sheet-hover",
  "[&_button:focus-visible]:outline-2 [&_button:focus-visible]:outline-solid [&_button:focus-visible]:-outline-offset-2 [&_button:focus-visible]:outline-focus-ring",
  "[&_button[data-tone=danger]]:text-err [&_button[data-tone=danger]_svg]:text-current [&_button[data-tone=danger]:hover:not(:disabled)]:bg-err/10",
].join(" ");

/** Still reading: a sheen crosses the placeholder, so waiting is told apart from empty. */
export const shimmer = "animate-shimmer bg-linear-to-r/srgb from-sheet-subtle via-sheet-hover via-40% to-sheet-subtle to-80% bg-size-[200%_100%]";
