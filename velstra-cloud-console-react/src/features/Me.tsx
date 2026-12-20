// Your own account.
//
// `users` is the cell's collection of everybody — a customer neither sees it
// nor should — so there was no route from this console to one's own password
// at all, though the API has permitted a self-service change all along. This is
// that one screen, and it is not a board filtered down to a single row.
//
// The read is best effort. A tenant may not be allowed to read the user object
// (it is an operator collection), and the password change does not need it:
// the PUT is addressed by subject, which the session already knows.

import { cn } from "@/lib/cn";
import * as surface from "@/components/ui/surface";
import { useEffect, useState } from "react";
import { call } from "@/api/transport";
import { useStore } from "@/app/store";
import { Account } from "@/features/Account";
import type { Resource } from "@/lib/model";

export function Me() {
  const who = useStore((s) => s.who);
  const [r, setR] = useState<Resource | null>(null);
  const [looked, setLooked] = useState(false);

  useEffect(() => {
    if (!who) return;
    call("get:users", "GET", `/api/v1/users/${encodeURIComponent(who.subject)}`)
      .then((x) => setR(x))
      .catch(() => setR(null))
      .finally(() => setLooked(true));
  }, [who?.subject]); // eslint-disable-line react-hooks/exhaustive-deps

  if (!who) return null;
  // What the account screen needs when the object itself is out of reach: the
  // subject, and the fact that this is you. Everything the panel draws from the
  // spec then reads as empty, which is honest — it was not read.
  const stand: Resource = r ?? {
    meta: { name: `users/${who.subject}`, labels: {} },
    spec: {},
    status: {},
  } as unknown as Resource;

  return (
    <div className="animate-arrive-up mx-auto grid max-w-3xl gap-5 px-4 py-5 md:px-6 md:py-6">
      <div>
        <p className={cn(surface.crumbs, "mb-1")}>Account</p>
        <h1 className={surface.pageTitle}>{who.displayName || who.subject}</h1>
        <p className="mt-1 text-ui text-secondary">
          Signed in as <span className="font-mono">{who.subject}</span>
          {who.cellAdmin ? " · cell operator" : ""}
        </p>
      </div>
      {looked && !r && (
        <p className={surface.banner({ tone: "info" })}>
          Your account object is not readable from here, which is ordinary for a project member.
          Changing your password below does not need it.
        </p>
      )}
      <section className={surface.sheet} aria-label="Your account"><div className={surface.sheetBody}><Account r={stand} /></div></section>
    </div>
  );
}
