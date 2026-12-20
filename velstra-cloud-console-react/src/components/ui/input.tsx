import * as React from "react"
import { Input as InputPrimitive } from "@base-ui/react/input"
import { cn } from "@/lib/cn"

// The control boundary is 3:1 against its sheet (`--border-control`), so the
// field is findable without its placeholder. 16px text below `md` stops iOS
// from zooming the page on focus.
const fieldClass =
  "w-full min-w-0 rounded-[4px] border border-[var(--border-control)] bg-[var(--input-bg)] text-base text-[var(--text-primary)] transition-[border-color,box-shadow] duration-[var(--dur-fast)] outline-none placeholder:text-[var(--text-muted)] focus-visible:border-[var(--accent)] focus-visible:ring-3 focus-visible:ring-[color-mix(in_srgb,var(--accent)_22%,transparent)] disabled:cursor-not-allowed disabled:opacity-50 aria-invalid:border-[var(--err)] aria-invalid:ring-3 aria-invalid:ring-[color-mix(in_srgb,var(--err)_18%,transparent)] md:text-[13px]"

function Input({ className, type, ...props }: React.ComponentProps<"input">) {
  return (
    <InputPrimitive
      type={type}
      data-slot="input"
      className={cn(
        fieldClass,
        "h-8 px-2.5 py-1 file:inline-flex file:h-6 file:border-0 file:bg-transparent file:text-sm file:font-medium file:text-[var(--text-primary)]",
        className
      )}
      {...props}
    />
  )
}

export { Input, fieldClass }
