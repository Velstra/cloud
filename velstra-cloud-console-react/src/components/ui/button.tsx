import { Button as ButtonPrimitive } from "@base-ui/react/button"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/cn"

// One button, five voices. Primary fills with the accent and is used once per
// region; outline is the everyday action; ghost sits in toolbars; destructive
// keeps the outline shape and says so in red, so a dangerous action never
// shouts louder than the primary one. Hover rules compile under
// `@media (hover: hover)` (Tailwind 4), so a tap never latches a hover state.
const buttonVariants = cva(
  "press group/button inline-flex shrink-0 items-center justify-center gap-1.5 rounded-sm border font-medium whitespace-nowrap select-none outline-none focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-focus-ring disabled:pointer-events-none disabled:opacity-45 aria-invalid:border-err [&_svg]:pointer-events-none [&_svg]:shrink-0 [&_svg:not([class*='size-'])]:size-4",
  {
    variants: {
      variant: {
        default:
          "border-accent bg-accent text-on-accent hover:border-accent-hover hover:bg-accent-hover",
        outline:
          "border-default bg-sheet text-primary hover:border-strong hover:bg-sheet-hover aria-expanded:bg-sheet-hover",
        secondary:
          "border-default bg-sheet text-primary hover:border-strong hover:bg-sheet-hover aria-expanded:bg-sheet-hover",
        ghost:
          "border-transparent bg-transparent text-secondary hover:bg-sheet-hover hover:text-primary aria-expanded:bg-sheet-hover aria-expanded:text-primary",
        destructive:
          "border-default bg-sheet text-err hover:border-err/40 hover:bg-err-soft focus-visible:outline-err",
        // The confirming press of a destructive question: the one place red
        // fills, so it is never mistaken for an everyday action.
        danger:
          "border-danger-fill bg-danger-fill text-white hover:border-danger-hover hover:bg-danger-hover focus-visible:outline-err",
        link: "border-transparent bg-transparent px-0 text-accent-text underline-offset-2 hover:underline",
      },
      size: {
        default: "h-8 px-3 text-ui has-data-[icon=inline-start]:pl-2.5",
        xs: "h-6 gap-1 px-2 text-xs [&_svg:not([class*='size-'])]:size-3",
        sm: "h-7 gap-1 px-2.5 text-ui [&_svg:not([class*='size-'])]:size-3.5",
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
