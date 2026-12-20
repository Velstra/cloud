"use client"

import { Toaster as Sonner, type ToasterProps } from "sonner"
import { CircleCheckIcon, InfoIcon, TriangleAlertIcon, OctagonXIcon, Loader2Icon } from "lucide-react"
import { useStore } from "@/app/store"

// Toasts take the console's own theme — the store's, not a second theme
// provider's — and its overlay tokens. Sonner's own transitions run on
// transform and opacity, and the reduced-motion switches in index.css make
// them instant like everything else.
const Toaster = ({ ...props }: ToasterProps) => {
  const theme = useStore((s) => s.theme)

  return (
    <Sonner
      theme={theme as ToasterProps["theme"]}
      className="toaster group"
      icons={{
        success: <CircleCheckIcon className="size-4 text-[var(--ok)]" />,
        info: <InfoIcon className="size-4 text-[var(--accent-text)]" />,
        warning: <TriangleAlertIcon className="size-4 text-[var(--warn)]" />,
        error: <OctagonXIcon className="size-4 text-[var(--err)]" />,
        loading: <Loader2Icon className="size-4 animate-spin" />,
      }}
      style={
        {
          "--normal-bg": "var(--overlay)",
          "--normal-text": "var(--text-primary)",
          "--normal-border": "transparent",
          "--border-radius": "6px",
          "--width": "360px",
          fontFamily: "var(--font-sans)",
        } as React.CSSProperties
      }
      toastOptions={{
        classNames: {
          toast: "!shadow-[var(--elevation-overlay)] !text-[13px] !gap-2.5 !py-3 !px-4",
          description: "!text-[var(--text-secondary)] !text-[12.5px] whitespace-pre-line",
          title: "!font-medium",
        },
      }}
      {...props}
    />
  )
}

export { Toaster }
