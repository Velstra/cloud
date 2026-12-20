// The palette, over cmdk directly: the base-nova shadcn set has no command
// component, and cmdk is the primitive it would have wrapped anyway. The
// vessel is a Base UI dialog, so focus, Escape and the scroll lock are its.

import { Command as Cmdk } from "cmdk";
import { Dialog as DialogPrimitive } from "@base-ui/react/dialog";
import { Search } from "lucide-react";

export function CommandDialog({ open, onOpenChange, title, description, children }: {
  open: boolean; onOpenChange: (o: boolean) => void; title: string; description: string; children: React.ReactNode;
}) {
  return (
    <DialogPrimitive.Root open={open} onOpenChange={onOpenChange}>
      <DialogPrimitive.Portal>
        <DialogPrimitive.Backdrop className="overlay-scrim fixed inset-0 z-50 bg-[var(--scrim)]" />
        <DialogPrimitive.Popup data-slot="dialog-content"
          className="overlay-palette fixed top-[max(1rem,12vh)] left-1/2 z-50 w-[min(560px,calc(100vw-2rem))] -translate-x-1/2 overflow-hidden rounded-[8px] border border-transparent bg-[var(--overlay)] text-[var(--text-primary)] shadow-[var(--elevation-overlay)] outline-none">
          <DialogPrimitive.Title className="sr-only">{title}</DialogPrimitive.Title>
          <DialogPrimitive.Description className="sr-only">{description}</DialogPrimitive.Description>
          <Cmdk label={title} className="flex flex-col">{children}</Cmdk>
          <div className="flex items-center gap-4 border-t border-[var(--border-subtle)] bg-[var(--sheet-subtle)] px-3.5 py-2 text-xs text-[var(--text-muted)]" aria-hidden="true">
            <span><Key>↑</Key><Key>↓</Key> move</span><span><Key>↵</Key> open</span><span><Key>esc</Key> close</span>
          </div>
        </DialogPrimitive.Popup>
      </DialogPrimitive.Portal>
    </DialogPrimitive.Root>
  );
}

const Key = ({ children }: { children: React.ReactNode }) =>
  <kbd className="mr-1 inline-grid min-w-[18px] place-items-center rounded-[3px] border border-[var(--border)] bg-[var(--sheet)] px-1 font-mono text-[10.5px] leading-[16px] text-[var(--text-secondary)]">{children}</kbd>;

export function CommandInput(props: React.ComponentProps<typeof Cmdk.Input>) {
  return (
    <div className="flex items-center gap-2.5 border-b border-[var(--border-subtle)] px-3.5">
      <Search className="size-4 shrink-0 text-[var(--text-muted)]" aria-hidden="true" />
      <Cmdk.Input {...props} className="h-12 w-full bg-transparent text-base text-[var(--text-primary)] caret-[var(--accent)] outline-none placeholder:text-[var(--text-muted)] focus-visible:outline-none md:text-[14px]" />
    </div>
  );
}
export const CommandList = (p: React.ComponentProps<typeof Cmdk.List>) =>
  <Cmdk.List {...p} className="max-h-[min(24rem,60dvh)] overflow-y-auto overscroll-contain p-1.5 [scroll-padding-block:6px]" />;
export const CommandEmpty = (p: React.ComponentProps<typeof Cmdk.Empty>) =>
  <Cmdk.Empty {...p} className="px-3 py-8 text-center text-[13px] text-[var(--text-muted)]" />;
export const CommandGroup = (p: React.ComponentProps<typeof Cmdk.Group>) =>
  <Cmdk.Group {...p} className="px-0.5 pb-1 [&_[cmdk-group-heading]]:px-2 [&_[cmdk-group-heading]]:pt-2 [&_[cmdk-group-heading]]:pb-1 [&_[cmdk-group-heading]]:text-xs [&_[cmdk-group-heading]]:font-medium [&_[cmdk-group-heading]]:text-[var(--text-muted)]" />;
export const CommandSeparator = (p: React.ComponentProps<typeof Cmdk.Separator>) =>
  <Cmdk.Separator {...p} className="-mx-1.5 my-1 h-px bg-[var(--border-subtle)]" />;
export const CommandItem = (p: React.ComponentProps<typeof Cmdk.Item>) =>
  <Cmdk.Item {...p} className="flex min-h-9 cursor-pointer select-none items-center gap-2.5 rounded-[4px] px-2 py-1.5 text-[13px] text-[var(--text-primary)] transition-colors duration-[var(--dur-fast)] data-[selected=true]:bg-[var(--sheet-hover)] [&_svg]:size-4 [&_svg]:shrink-0 [&_svg]:text-[var(--text-muted)]" />;
