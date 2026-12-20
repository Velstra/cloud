import { cn } from "@/lib/cn"
import * as ResizablePrimitive from "react-resizable-panels"

function ResizablePanelGroup({
  className,
  ...props
}: ResizablePrimitive.GroupProps) {
  return (
    <ResizablePrimitive.Group
      data-slot="resizable-panel-group"
      className={cn(
        "flex h-full w-full aria-[orientation=vertical]:flex-col",
        className
      )}
      {...props}
    />
  )
}

function ResizablePanel({ ...props }: ResizablePrimitive.PanelProps) {
  return <ResizablePrimitive.Panel data-slot="resizable-panel" {...props} />
}

function ResizableHandle({
  withHandle,
  className,
  ...props
}: ResizablePrimitive.SeparatorProps & {
  withHandle?: boolean
}) {
  return (
    <ResizablePrimitive.Separator
      data-slot="resizable-handle"
      className={cn(
        // A 1px line with a 10px hit area. On hover, while dragging and on
        // keyboard focus the line takes the accent and the grip shows, so the
        // split is discoverable without a permanent handle. Arrow keys, Home
        // and End move it (react-resizable-panels' separator role).
        "group/handle relative flex w-px shrink-0 items-center justify-center bg-[var(--border-subtle)] outline-none transition-colors duration-[var(--dur-fast)] after:absolute after:inset-y-0 after:left-1/2 after:w-2.5 after:-translate-x-1/2 hover:bg-[var(--accent)] focus-visible:bg-[var(--accent)] data-[separator=active]:bg-[var(--accent)] aria-[orientation=horizontal]:h-px aria-[orientation=horizontal]:w-full aria-[orientation=horizontal]:after:left-0 aria-[orientation=horizontal]:after:h-2.5 aria-[orientation=horizontal]:after:w-full aria-[orientation=horizontal]:after:translate-x-0 aria-[orientation=horizontal]:after:-translate-y-1/2 [&[aria-orientation=horizontal]>div]:rotate-90",
        className
      )}
      {...props}
    >
      {withHandle && (
        <div aria-hidden="true" className="z-10 h-8 w-1.5 shrink-0 rounded-full border border-[var(--border-strong)] bg-[var(--sheet)] opacity-0 shadow-[var(--elevation-raised)] transition-opacity duration-[var(--dur-fast)] group-hover/handle:opacity-100 group-focus-visible/handle:opacity-100 group-focus-visible/handle:outline-2 group-focus-visible/handle:outline-offset-2 group-focus-visible/handle:outline-[var(--focus-ring)] group-data-[separator=active]/handle:opacity-100" />
      )}
    </ResizablePrimitive.Separator>
  )
}

export { ResizableHandle, ResizablePanel, ResizablePanelGroup }
