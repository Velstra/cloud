import * as React from "react"
import { Input as InputPrimitive } from "@base-ui/react/input"
import { cn } from "@/lib/cn"

// The control boundary is 3:1 against its sheet (`--border-control`), so the
// field is findable without its placeholder. 16px text below `md` stops iOS
// from zooming the page on focus.
const fieldClass =
  "w-full min-w-0 rounded-sm border border-control bg-input text-base text-primary transition-[border-color,box-shadow] duration-fast outline-none placeholder:text-muted focus-visible:border-accent focus-visible:ring-3 focus-visible:ring-accent/22 disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-err aria-invalid:ring-3 aria-invalid:ring-err/18 md:text-ui"

function Input({ className, type, ...props }: React.ComponentProps<"input">) {
  return (
    <InputPrimitive
      type={type}
      data-slot="input"
      className={cn(
        fieldClass,
        "h-8 px-2.5 py-1 file:inline-flex file:h-6 file:border-0 file:bg-transparent file:text-sm file:font-medium file:text-primary",
        className
      )}
      {...props}
    />
  )
}

export { Input, fieldClass }
