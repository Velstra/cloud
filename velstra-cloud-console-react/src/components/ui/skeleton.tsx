import { cn } from "@/lib/cn"
import { shimmer } from "@/components/ui/surface"

function Skeleton({ className, ...props }: React.ComponentProps<"div">) {
  return (
    <div
      data-slot="skeleton"
      aria-hidden="true"
      className={cn(shimmer, "rounded-sm", className)}
      {...props}
    />
  )
}

export { Skeleton }
