import { Button as ButtonPrimitive } from "@base-ui/react/button"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/cn"

// One button, five voices. Primary fills with the accent and is used once per
// region; outline is the everyday action; ghost sits in toolbars; destructive
// keeps the outline shape and says so in red, so a dangerous action never
// shouts louder than the primary one. Hover rules compile under
// `@media (hover: hover)` (Tailwind 4), so a tap never latches a hover state.
const buttonVariants = cva(
  "press group/button inline-flex shrink-0 items-center justify-center gap-1.5 rounded-[4px] border font-medium whitespace-nowrap select-none outline-none focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--focus-ring)] disabled:pointer-events-none disabled:opacity-45 aria-invalid:border-[var(--err)] [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  {
    variants: {
      variant: {
        default:
          "border-[var(--accent)] bg-[var(--accent)] text-[var(--on-accent)] hover:border-[var(--accent-hover)] hover:bg-[var(--accent-hover)]",
        outline:
          "border-[var(--border)] bg-[var(--sheet)] text-[var(--text-primary)] hover:border-[var(--border-strong)] hover:bg-[var(--sheet-hover)] aria-expanded:bg-[var(--sheet-hover)]",
        secondary:
          "border-[var(--border)] bg-[var(--sheet)] text-[var(--text-primary)] hover:border-[var(--border-strong)] hover:bg-[var(--sheet-hover)] aria-expanded:bg-[var(--sheet-hover)]",
        ghost:
          "border-transparent bg-transparent text-[var(--text-secondary)] hover:bg-[var(--sheet-hover)] hover:text-[var(--text-primary)] aria-expanded:bg-[var(--sheet-hover)] aria-expanded:text-[var(--text-primary)]",
        destructive:
          "border-[var(--border)] bg-[var(--sheet)] text-[var(--err)] hover:border-[color-mix(in_srgb,var(--err)_40%,transparent)] hover:bg-[var(--err-soft)] focus-visible:outline-[var(--err)]",
        // The confirming press of a destructive question: the one place red
        // fills, so it is never mistaken for an everyday action.
        danger:
          "border-[var(--danger-fill)] bg-[var(--danger-fill)] text-white hover:border-[var(--danger-hover)] hover:bg-[var(--danger-hover)] focus-visible:outline-[var(--err)]",
        link: "border-transparent bg-transparent px-0 text-[var(--accent-text)] underline-offset-2 hover:underline",
      },
      size: {
        default: "h-8 px-3 text-[13px] has-data-[icon=inline-start]:pl-2.5",
        xs: "h-6 gap-1 px-2 text-xs [&_svg:not([class*='size-'])]:size-3",
        sm: "h-7 gap-1 px-2.5 text-[12.5px] [&_svg:not([class*='size-'])]:size-3.5",
        lg: "h-9 px-4 text-sm",
        icon: "size-8",
        "icon-xs": "size-6 [&_svg:not([class*='size-'])]:size-3",
        "icon-sm": "size-7",
        "icon-lg": "size-9",
      },
    },
    defaultVariants: {
      variant: "default",
      size: "default",
    },
  }
)

function Button({
  className,
  variant = "default",
  size = "default",
  ...props
}: ButtonPrimitive.Props & VariantProps<typeof buttonVariants>) {
  return (
    <ButtonPrimitive
      data-slot="button"
      className={cn(buttonVariants({ variant, size, className }))}
      {...props}
    />
  )
}

export { Button, buttonVariants }
