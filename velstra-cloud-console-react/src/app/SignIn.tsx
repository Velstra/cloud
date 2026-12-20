// The two screens before the console: signing in, and the moment between a
// stored token and the session it names. Both sit on the canvas with the
// strata mark above them — the console's own face, not a generic one.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { useState } from "react";
import { Eye, EyeOff } from "lucide-react";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Skeleton } from "@/components/ui/skeleton";
import { Mark } from "@/components/brand/Mark";
import { call, setToken } from "@/api/transport";
import { Pressed } from "@/features/Pressed";

function Frame({ children }: { children: React.ReactNode }) {
  return (
    <div className="grid h-full place-items-center overflow-y-auto bg-canvas px-4 py-10">
      <div className="animate-arrive-up w-full max-w-[25rem]">
        <div className="mb-6 flex items-center justify-center gap-2.5 text-primary">
          <Mark className="size-8 text-primary" />
          <span className="text-heading tracking-wordmark"><span className="font-semibold">Velstra</span> <span className="text-secondary">Cloud</span></span>
        </div>
        <div className={cn(surface.sheet, "px-7 py-7 shadow-raised")}>{children}</div>
      </div>
    </div>
  );
}

export function SessionGate({ checking, error, retry, useAnotherAccount }: { checking: boolean; error: string; retry: () => void; useAnotherAccount: () => void }) {
  return (
    <Frame>
      <h1 className="text-lead font-semibold" aria-live="polite">{checking ? "Checking your session…" : "Session unavailable"}</h1>
      {checking
        ? <div className="mt-4 grid gap-2" aria-hidden="true"><Skeleton className="h-3 rounded-xs" /><Skeleton className="h-3 w-2/3 rounded-xs" /></div>
        : <>
          <p role="alert" className="mt-2 text-sm text-secondary">{error || "The session could not be loaded."}</p>
          <div className="mt-5 flex gap-2"><Button onClick={retry}>Retry</Button><Button variant="ghost" onClick={useAnotherAccount}>Use another account</Button></div>
        </>}
    </Frame>
  );
}

export function SignIn({ onSignedIn }: { onSignedIn: () => void }) {
  const [u, setU] = useState("");
  const [p, setP] = useState("");
  const [err, setErr] = useState("");
  const [visible, setVisible] = useState(false);
  return (
    <Frame>
      <form noValidate onSubmit={(e) => e.preventDefault()}>
        <h1 className="text-heading font-semibold tracking-title">Sign in</h1>
        <p className="mt-1 mb-6 text-sm text-secondary">Use the account your cell operator gave you.</p>
        <div className="grid gap-4">
          <div className="grid gap-1.5"><Label htmlFor="u">Username</Label><Input id="u" autoComplete="username" value={u} onChange={(e) => setU(e.target.value)} autoFocus aria-invalid={!!err || undefined} /></div>
          <div className="grid gap-1.5">
            <Label htmlFor="p">Password</Label>
            <div className="relative">
              <Input id="p" autoComplete="current-password" type={visible ? "text" : "password"} value={p} onChange={(e) => setP(e.target.value)} className="pr-10" aria-invalid={!!err || undefined} aria-describedby={err ? "signin-error" : undefined} />
              <Button type="button" variant="ghost" size="icon-sm" className="absolute top-1/2 right-0.5 -translate-y-1/2" aria-label={visible ? "Hide password" : "Show password"} onClick={() => setVisible(!visible)}>{visible ? <EyeOff /> : <Eye />}</Button>
            </div>
          </div>
          {err && <p id="signin-error" className={surface.banner({ tone: "failing" })} role="alert">{err}</p>}
          <Pressed type="submit" className="mt-1 h-9 w-full" onPress={async () => {
            setErr("");
            try {
              const s = await call("signIn", "POST", "/api/v1/sessions", undefined, { username: u, password: p });
              setToken(s.token);
              onSignedIn();
            } catch (e) { setErr((e as Error).message || "That was not accepted."); }
          }}>Sign in</Pressed>
        </div>
      </form>
    </Frame>
  );
}
