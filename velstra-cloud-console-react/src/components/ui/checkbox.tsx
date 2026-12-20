"use client"

import { Checkbox as CheckboxPrimitive } from "@base-ui/react/checkbox"
import { cn } from "@/lib/cn"
import { CheckIcon, MinusIcon } from "lucide-react"

// 16px box, 3:1 boundary, and a pseudo-element that widens the hit area to
// 40×32 without moving anything around it.
function Checkbox({ className, ...props }: CheckboxPrimitive.Root.Props) {
  return (
    <CheckboxPrimitive.Root
      data-slot="checkbox"
      className={cn(
        "peer relative flex size-4 shrink-0 items-center justify-center rounded-[3px] border border-[var(--border-control)] bg-[var(--input-bg)] transition-colors duration-[var(--dur-fast)] outline-none after:absolute after:-inset-x-3 after:-inset-y-2 focus-visible:outline-2 focus-visible:outline-offset-2 focus-visible:outline-[var(--focus-ring)] disabled:cursor-not-allowed disabled:opacity-50 data-checked:border-[var(--accent)] data-checked:bg-[var(--accent)] data-checked:text-[var(--on-accent)] data-indeterminate:border-[var(--accent)] data-indeterminate:bg-[var(--accent)] data-indeterminate:text-[var(--on-accent)]",
        className
      )}
      {...props}
    >
      <CheckboxPrimitive.Indicator
        data-slot="checkbox-indicator"
        className="grid place-content-center text-current [&>svg]:size-3"
        render={(p, state) => <span {...p}>{state.indeterminate ? <MinusIcon strokeWidth={3} /> : <CheckIcon strokeWidth={3} />}</span>}
      />
    </CheckboxPrimitive.Root>
  )
}

export { Checkbox }
