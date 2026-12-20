import { mergeProps } from "@base-ui/react/merge-props"
import { useRender } from "@base-ui/react/use-render"
import { cva, type VariantProps } from "class-variance-authority"
import { cn } from "@/lib/cn"

const badgeVariants = cva(
  "group/badge inline-flex h-5 w-fit shrink-0 items-center justify-center gap-1 overflow-hidden rounded-4xl border border-transparent px-2 py-0.5 text-xs font-medium whitespace-nowrap transition-all focus-visible:border-accent-text focus-visible:ring-[3px] focus-visible:ring-accent-text/50 has-data-[icon=inline-end]:pr-1.5 has-data-[icon=inline-start]:pl-1.5 aria-invalid:border-err aria-invalid:ring-err/20 dark:aria-invalid:ring-err/40 [&>svg]:pointer-events-none [&>svg]:size-3!",
  {
    variants: {
      variant: {
        default: "bg-accent text-on-accent [a]:hover:bg-accent/80",
        secondary:
          "bg-sheet-subtle text-primary [a]:hover:bg-sheet-subtle/80",
        destructive:
          "bg-err/10 text-err focus-visible:ring-err/20 dark:bg-err/20 dark:focus-visible:ring-err/40 [a]:hover:bg-err/20",
        outline:
          "border-default text-primary [a]:hover:bg-sheet-subtle [a]:hover:text-muted",
        ghost:
          "hover:bg-sheet-subtle hover:text-muted dark:hover:bg-sheet-subtle/50",
        link: "text-accent underline-offset-4 hover:underline",
      },
    },
    defaultVariants: {
      variant: "default",
    },
  }
)

function Badge({
  className,
  variant = "default",
  render,
  ...props
}: useRender.ComponentProps<"span"> & VariantProps<typeof badgeVariants>) {
  return useRender({
    defaultTagName: "span",
    props: mergeProps<"span">(
      {
        className: cn(badgeVariants({ variant }), className),
      },
      props
    ),
    render,
    state: {
      slot: "badge",
      variant,
    },
  })
}

export { Badge, badgeVariants }
