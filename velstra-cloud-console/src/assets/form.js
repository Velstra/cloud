// Asking for something, with controls that can only produce a legal answer.
//
// Wherever a value is constrained the form chooses: an image is picked from the
// images that exist, a size is a stepper carrying its unit, a boolean is a
// switch. Free text is what is left over, and every one of those is checked as
// it is typed rather than on submit — a form that accepts six fields and then
// rejects the second is a form that wasted somebody's time on purpose.

// ---- the checks ------------------------------------------------------------

const v4 = (s) => /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.test(s) &&
  s.split(".").every((o) => Number(o) <= 255);
const v6 = (s) => /^[0-9a-fA-F:]+$/.test(s) && s.includes(":") && !/:::/.test(s);

const CHECKS = {
  none: () => "",
  id: (s) => /^[a-z0-9][a-z0-9.-]*$/.test(s) ? ""
    : "lowercase letters, digits, '-' and '.' only — an id that has to be quoted is one something downstream will mis-split",
  address: (s) => v4(s) || v6(s) ? "" : "not an address",
  cidr: (s) => {
    const [addr, len, ...rest] = s.split("/");
    if (rest.length || len === undefined || len === "") return "expected address/prefix, like 10.0.0.0/24";
    const max = v4(addr) ? 32 : v6(addr) ? 128 : -1;
    if (max < 0) return "not an address";
    const n = Number(len);
    return Number.isInteger(n) && n >= 0 && n <= max ? "" : "the prefix must be 0–" + max;
  },
  mac: (s) => /^([0-9a-fA-F]{2}:){5}[0-9a-fA-F]{2}$/.test(s) ? "" : "six hex pairs, like 02:1a:4b:00:11:22",
  digest: (s) => /^sha256:[0-9a-f]{64}$/.test(s) || /^sha512:[0-9a-f]{128}$/.test(s) ? ""
    : "sha256: followed by 64 hex characters, or sha512: followed by 128",
  url: (s) => /^[a-z][a-z0-9+.-]*:\/\/.+/i.test(s) ? "" : "expected a URL with a scheme",
  name: (s) => s.split("/").length % 2 === 0 && s.split("/").every(Boolean)
    ? "" : "a resource name is collection/id pairs, like projects/p1/images/x",
};

// A list is checked entry by entry — not as the string it stringifies to. It
// used to be: `[]` became "" (which is not the empty string the shortcut below
// looks for) and failed the id check, and `["a", "b"]` became "a,b" and failed
// it on the comma. So an edit of any guest with no required node labels — which
// is every guest — was stopped at "Fix Required node labels first", with no
// entry on screen to fix.
const check = (kind, value) => {
  if (Array.isArray(value)) return value.map((v) => check(kind, v)).find(Boolean) || "";
  if (value === "" || value === null || value === undefined) return "";
  return (CHECKS[kind] || CHECKS.none)(String(value));
};

/// A number outside the range its own control declares.
///
/// The stepper says "between 1 and 256" while somebody types, and then submit
/// recomputed every field's error from `CHECKS` alone — which knows nothing
/// about ranges — wiped the sentence and posted the value anyway. A bound that
/// is claimed on the way in and not enforced on the way out is worse than no
/// bound: it is the form telling somebody the platform will stop them.
function outOfRange(f, value) {
  if (!f || f.kind !== "number") return "";
  if (value === "" || value === null || value === undefined) return "";
  const n = Number(value);
  if (!Number.isFinite(n)) return "not a number";
  return n < f.min || n > f.max
    ? "between " + f.min.toLocaleString() + " and " + f.max.toLocaleString() : "";
}

/// Checks that need two fields at once. Kept apart from the per-field ones
/// because they can only run when both have been answered, and complaining
/// about a gateway before the range exists is nagging, not validating.
/// Consequences of what is filled in — true, not wrong.
///
/// Distinct from `crossCheck`, which returns *errors* and stops the form. These
/// are things the platform will accept and somebody would rather know before
/// pressing Create than discover afterwards.
///
/// The first one is the one that sent me looking: an instance with no port is
/// legal, is what a new person creates by default because the field sits one
/// disclosure deeper, and produces a guest that cannot be reached, cannot be
/// logged into, and cannot fetch its own metadata. Nothing said so anywhere —
/// the machine simply ran and answered nobody.
function consequences(coll, values) {
  const out = [];
  if (coll.id === "instances") {
    // What this said until the platform grew a default network: "this guest will
    // have no network". That was true then and is false now — an empty list is
    // sent as nothing at all (see `nest`), and nothing at all means the project's
    // default. A warning that has stopped being true is worse than no warning:
    // it teaches people that the sentences beside this button can be ignored.
    const ports = values.ports;
    const nets = values.networks;
    const named = (Array.isArray(ports) && ports.length) || (Array.isArray(nets) && nets.length);
    if (!named) {
      out.push("This guest joins your project's default network, which is made "
        + "the first time somebody needs it. Machines in a project can reach each "
        + "other on it. Name a network under More settings to use another one.");
    }
    if (!values.sshKeys && !values.userData) {
      out.push("No SSH key and no cloud-init. A stock cloud image has no password, "
        + "so the only way in will be the console.");
    }
  }
  // What this move costs if it goes wrong, before it is started — the same
  // sentence the migration's own sheet shows afterwards, from the same place.
  //
  // It was written for the sheet alone, which is one moment too late: the
  // decision is made here. A cold move in particular has a price nothing on this
  // form otherwise says, because the platform accepts it without complaint: the
  // guest is off for the length of a boot.
  if (coll.id === "migrations") {
    const mode = MIGRATION_MODES[values.mode];
    if (mode) {
      out.push(mode.risk({
        from: values.fromNode || "the node it is on",
        to: values.toNode || "the destination",
      }));
    }
  }
  return out;
}

function crossCheck(coll, values) {
  const bad = {};
  if (coll.id === "subnets" && values.cidr && values.gateway) {
    const inside = v4Inside(values.gateway, values.cidr);
    if (inside === false) bad.gateway = "outside " + values.cidr;
  }
  return bad;
}

function v4Inside(addr, cidr) {
  const [net, len] = String(cidr).split("/");
  if (!v4(addr) || !v4(net)) return null;         // v6 is not checked rather than checked wrongly
  const n = (s) => s.split(".").reduce((a, o) => a * 256 + Number(o), 0);
  const bits = Number(len);
  if (!Number.isInteger(bits) || bits < 0 || bits > 32) return null;
  const mask = bits === 0 ? 0 : (0xffffffff << (32 - bits)) >>> 0;
  return (n(addr) & mask) >>> 0 === (n(net) & mask) >>> 0;
}

/// An epoch millisecond as `datetime-local` wants it: the operator's own
/// timezone, and no seconds. Built by hand rather than with `toISOString`,
/// which would hand back UTC and quietly move every window by the offset.
function localMoment(ms) {
  const d = new Date(ms);
  const pad = (n) => String(n).padStart(2, "0");
  return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate()) +
    "T" + pad(d.getHours()) + ":" + pad(d.getMinutes());
}

/// "40 minutes", "3 hours", "2 days" — the granularity somebody is deciding at,
/// not the one the number happens to be in.
function minutesAsWords(m) {
  if (m < 90) return m + (m === 1 ? " minute" : " minutes");
  const h = Math.round(m / 60);
  if (h < 48) return h + (h === 1 ? " hour" : " hours");
  const d = Math.round(h / 24);
  return d + (d === 1 ? " day" : " days");
}

/// A locally administered address, so the console can offer one rather than ask
/// somebody to invent it. The second nibble is 2: unicast, locally assigned.
function generateMac() {
  const b = crypto.getRandomValues(new Uint8Array(6));
  b[0] = (b[0] & 0xfe) | 0x02;
  return [...b].map((x) => x.toString(16).padStart(2, "0")).join(":");
}

// ---- one field's control ---------------------------------------------------

/// Choosing one thing decides another. There is exactly one of these, and it is
/// a real fact about the model rather than a convenience: the node that must
/// open a volume is the node the guest is on, and asking for it twice is asking
/// for two answers that can disagree.
const DERIVE = {
  attachments: {
    instance: {
      values: (obj) => ({ node: at(statusOf(obj), "node") || at(spec(obj), "node") || "" }),
      // An instance the scheduler has not placed has no node to take, and an
      // attachment without one cannot exist — the node is what has to open the
      // volume. Saying so where the choice was made beats a required field the
      // operator is left staring at with nothing legal to put in it.
      //
      // Only an operator is told where a guest is. For anybody else a missing
      // node says nothing, and the API fills it in or says that there is none.
      missing: (obj) => session.who && session.who.cellAdmin
        ? shortName(nameOf(obj)) +
          " has not been placed on a node yet, so there is nothing to attach it to."
        : "",
    },
  },
  // A flavor *is* the size, and the field's own help has always said so:
  // "picking one sets the vCPUs, memory and root disk below". It did not.
  // Choosing `m1-small` left the three controls at 2 / 2048 / 20 and the
  // request carried the flavor and those numbers together; the API applied the
  // flavor, so the guest came up at 1 / 1024 / 5 — a quarter of what the form
  // was showing while somebody pressed Create.
  instances: {
    flavor: {
      values: (obj) => ({
        vcpus: Number(pick(spec(obj), "vcpus")) || "",
        memoryMib: Number(pick(spec(obj), "memoryMib")) || "",
        rootDiskGib: Number(pick(spec(obj), "rootDiskGib")) || "",
      }),
      // A flavor is three numbers and a sentence; one that carries no numbers
      // is not a size this form can apply, and leaving the previous ones on
      // screen under its name is the defect this rule exists to remove.
      missing: (obj) => idOf(obj) + " does not say what size it is.",
    },
  },
};

function fieldControl(form, f) {
  const WIDE = ["lines", "refList", "textList", "ruleList", "grantList", "diskList", "poolList", "listenerList"];
  const box = el("div.field" + (WIDE.includes(f.kind) ? ".wide" : ""));
  const id = "f-" + f.key.replace(/\./g, "-");
  form.boxes[f.key] = box;
  // The marker said "required" in colour and in nothing else — no `required` on
  // the control, no `aria-required`, and no legend anywhere saying what a
  // coloured middle dot means. The dot is hidden from a reader and the word is
  // put beside it, so the field is announced as required once rather than as
  // "dot".
  box.appendChild(el("label", { for: id }, f.label, f.required
    ? el("span.req", el("span", { "aria-hidden": "true" }, " ·"),
      el("span.visually-hidden", " required"))
    : null));
  const hintId = id + "-hint";
  const errId = id + "-err";
  const err = el("div.err.hidden", { id: errId });
  // The sentence is attached to the control, not merely placed beside it. A
  // reader that is told "vCPUs, edit, 2" and nothing more has no way to reach
  // the message explaining what was refused, which is the one thing on this
  // page written for the moment something goes wrong. `aria-invalid` says
  // *that* it is wrong; `aria-describedby`, set below, says what.
  const setErr = (m) => {
    err.textContent = m || "";
    err.classList.toggle("hidden", !m);
    const c = box.querySelector("[id='" + id + "']");
    if (!c) return;
    if (m) c.setAttribute("aria-invalid", "true"); else c.removeAttribute("aria-invalid");
  };
  form.errs[f.key] = setErr;

  const commit = (value, control) => {
    form.values[f.key] = value;
    const m = check(f.check || "none", value);
    setErr(m);
    if (control) control.classList.toggle("bad", !!m);
    form.revalidate(f.key);
    // Any answered field can change what another picker offers, not only a
    // reference. The migration mode is the case: it decides which destinations
    // exist, and until this was here a cold move was offered the live answer.
    form.refilter(f.key);
  };

  const current = form.values[f.key];

  switch (f.kind) {
    case "lines": {
      const t = el("textarea", { id, placeholder: f.placeholder || "" });
      t.value = current ?? "";
      t.addEventListener("input", () => commit(t.value, t));
      box.appendChild(t);
      break;
    }
    case "number": {
      const input = el("input", { id, type: "number", min: String(f.min), max: String(f.max), step: String(f.step) });
      input.value = current ?? "";
      const also = el("div.also");
      const reread = () => {
        const n = Number(input.value);
        also.textContent = !input.value ? "" :
          f.scale === "mib" ? mibAlso(n) : f.scale === "bytes" ? bytes(n) : "";
      };
      const nudge = (by) => {
        const n = Number(input.value || f.min || 0) + by;
        input.value = String(Math.min(f.max, Math.max(f.min, n)));
        commit(Number(input.value), input); reread();
      };
      input.addEventListener("input", () => {
        const n = Number(input.value);
        commit(input.value === "" ? "" : n, input);
        setErr(outOfRange(f, input.value));
        reread();
      });
      // How another answer writes into this control. A flavor decides the three
      // sizes, and setting only `form.values` would leave the stepper — and the
      // GiB reading under it — showing the number it had before.
      form.shows[f.key] = (v) => {
        input.value = v === undefined || v === null ? "" : String(v);
        reread();
      };
      box.appendChild(el("div.stepper",
        el("button", { type: "button", tabindex: "-1", "aria-label": "less", onclick: () => nudge(-f.step) }, "−"),
        input,
        el("button", { type: "button", tabindex: "-1", "aria-label": "more", onclick: () => nudge(f.step) }, "+"),
        f.unit ? el("span.unit", f.unit) : null));
      box.appendChild(also);
      reread();
      break;
    }
    case "moment": {
      // A calendar and a clock, in the operator's own timezone. What is stored
      // is milliseconds since the epoch, and a person asked to type one of
      // those either pastes the wrong number or works one out by hand — both
      // of which end with a machine going out of service at the wrong hour.
      const input = el("input", { id, type: "datetime-local" });
      const also = el("div.also");
      // Empty means "in an hour" rather than "never": that is what most
      // windows want, and it is arithmetic somebody would otherwise do.
      const start = typeof current === "number" && current
        ? current
        : Date.now() + (f.defaultInMinutes || 0) * 60_000;
      input.value = localMoment(start);
      commit(start, input);
      const reread = () => {
        const at = input.value ? new Date(input.value).getTime() : NaN;
        if (Number.isNaN(at)) { also.textContent = ""; return; }
        // Said back in plain words, because a datetime box is read as digits
        // and "in 40 minutes" is what somebody is actually deciding about.
        const away = Math.round((at - Date.now()) / 60_000);
        also.textContent = away >= 0 ? "in " + minutesAsWords(away) : minutesAsWords(-away) + " ago";
      };
      input.addEventListener("input", () => {
        const at = input.value ? new Date(input.value).getTime() : NaN;
        commit(Number.isNaN(at) ? "" : at, input);
        setErr(input.value && Number.isNaN(at) ? "not a moment in time" : "");
        reread();
      });
      box.appendChild(input);
      box.appendChild(also);
      reread();
      break;
    }
    case "switch": {
      const b = el("button.switch", { id, type: "button", role: "switch",
        "aria-checked": current ? "true" : "false" });
      b.addEventListener("click", () => {
        const now = b.getAttribute("aria-checked") !== "true";
        b.setAttribute("aria-checked", now ? "true" : "false");
        commit(now, b);
      });
      box.appendChild(b);
      break;
    }
    case "choice": {
      const opts = f.options || [];
      if (opts.length <= 3) {
        const seg = el("div.segmented", { id });
        for (const o of opts) {
          const b = el("button", { type: "button", "data-value": o.value,
            "aria-pressed": String(current === o.value) }, o.label);
          b.addEventListener("click", () => {
            for (const other of seg.children) other.setAttribute("aria-pressed", "false");
            b.setAttribute("aria-pressed", "true");
            commit(o.value, seg);
          });
          seg.appendChild(b);
        }
        box.appendChild(seg);
      } else {
        const s = el("select", { id });
        for (const o of opts) s.appendChild(el("option", { value: o.value, selected: current === o.value ? "" : null }, o.label));
        s.addEventListener("change", () => commit(s.value, s));
        box.appendChild(s);
      }
      break;
    }
    case "choiceList": {
      const values = Array.isArray(current) ? current.slice() : [];
      const list = el("div.choice-list", { id });
      for (const o of f.options || []) {
        const input = el("input", { type: "checkbox", value: o.value,
          checked: values.includes(o.value) ? "" : null });
        input.addEventListener("change", () => {
          const next = new Set(values);
          if (input.checked) next.add(o.value); else next.delete(o.value);
          values.splice(0, values.length, ...next);
          commit(values.slice(), list);
        });
        list.appendChild(el("label.choice-check", input, el("span", {}, o.label)));
      }
      box.appendChild(list);
      break;
    }
    case "ref": {
      const s = el("select", { id });
      s.appendChild(el("option", { value: "" }, f.required ? "Choose…" : "— none —"));
      s.addEventListener("change", () => {
        commit(s.value, s);
        const derive = (DERIVE[form.coll.id] || {})[f.key];
        // Matched by either spelling, because this picker produces both. A
        // flavor's option carries the bare `m1-small` the field is spelled
        // with, so looking it up by `nameOf` alone found nothing and the
        // derivation silently did not happen — which is exactly how the sizes
        // stayed where they were. The other spelling is the kept option: the
        // API stores `spec.flavor` as the full `flavors/m1-small`, so an edit
        // offers that one value under the name that arrived, and a form that
        // only knew the field's own spelling went quiet again the moment
        // somebody picked another size and then picked the original back.
        const chosen = derive && (form.refs[f.collection] || [])
          .find((o) => idOf(o) === s.value || nameOf(o) === s.value);
        if (chosen) {
          for (const [key, value] of Object.entries(derive.values(chosen))) {
            form.setValue(key, value);
            if (!form.errs[key]) continue;
            form.errs[key](value ? "" : derive.missing(chosen));
          }
        }
      });
      box.appendChild(s);
      form.pickers.push({ field: f, select: s });
      break;
    }
    case "refList": {
      const host = el("div.rowlist", { id });
      form.pickers.push({ field: f, list: host, render: () => renderRefList(form, f, host) });
      box.appendChild(host);
      break;
    }
    case "textList": {
      const host = el("div.rowlist", { id });
      renderTextList(form, f, host, setErr);
      box.appendChild(host);
      break;
    }
    case "ruleList": {
      const host = el("div.rowlist", { id });
      // Goes through the picker machinery so the groups a remote can name are
      // fetched the same way every other reference is, rather than this control
      // inventing its own loader.
      form.pickers.push({
        field: { key: f.key, collection: f.remoteCollection, spelling: "name" },
        list: host,
        render: () => renderRuleList(form, f, host, setErr),
      });
      renderRuleList(form, f, host, setErr);
      box.appendChild(host);
      break;
    }
    case "diskList": {
      const host = el("div.disks", { id });
      // Through the picker machinery, like the rule list's remote groups: the
      // nodes whose disks are on offer are fetched exactly the way every other
      // reference is, rather than this control growing a loader of its own.
      form.pickers.push({
        field: { key: f.key, collection: f.collection, spelling: "id" },
        list: host,
        render: () => renderDiskList(form, f, host, setErr),
      });
      renderDiskList(form, f, host, setErr);
      box.appendChild(host);
      break;
    }
    case "poolList": {
      const host = el("div.rowlist", { id });
      renderPoolList(form, f, host, setErr);
      box.appendChild(host);
      break;
    }
    case "listenerList": {
      const host = el("div.rowlist", { id });
      renderListenerList(form, f, host, setErr);
      box.appendChild(host);
      break;
    }
    default: {
      const input = el("input", { id, type: "text", placeholder: f.placeholder || "", spellcheck: "false" });
      input.value = current ?? "";
      input.addEventListener("input", () => commit(input.value, input));
      if (f.check === "mac") {
        box.appendChild(el("div", { style: "display:flex;gap:var(--space-2)" }, input,
          btn("Generate", { onclick: () => { input.value = generateMac(); commit(input.value, input); } })));
      } else {
        box.appendChild(input);
      }
      form.inputs[f.key] = input;
    }
  }

  if (f.help) box.appendChild(el("div.hint", { id: hintId }, f.help));
  box.appendChild(err);
  // The hint that explains the control and the error that refuses it, named
  // rather than merely adjacent. The error node is there from the start — empty
  // and hidden until something is wrong — so it is pointed at once, here,
  // rather than being a description that comes and goes under the reader.
  const main = box.querySelector("[id='" + id + "']");
  if (main) {
    main.setAttribute("aria-describedby", (f.help ? hintId + " " : "") + errId);
    if (f.required && !f.derived) {
      if (/^(INPUT|SELECT|TEXTAREA)$/.test(main.tagName)) {
        main.setAttribute("required", "");
        main.setAttribute("aria-required", "true");
      } else if (main.getAttribute("role")) {
        main.setAttribute("aria-required", "true");
      }
    }
  }
  // Derived: computed by the platform, shown but never asked. Locked: decided
  // before this dialog opened — the guest a migration moves is the object it was
  // started from, and letting it be changed here would leave every answer the
  // platform already gave about the destination attached to a different guest.
  if (f.derived || (form.locked || []).includes(f.key)) {
    for (const c of box.querySelectorAll("input, select, textarea, button.switch")) c.setAttribute("disabled", "");
  }
  return box;
}

function renderTextList(form, f, host, setErr) {
  const values = Array.isArray(form.values[f.key]) ? form.values[f.key] : [];
  clear(host);
  const commit = () => {
    form.values[f.key] = values.filter((x) => x !== "");
    const bad = values.map((x) => check(f.check || "none", x)).find(Boolean);
    setErr(bad || "");
  };
  values.forEach((value, i) => {
    const input = el("input", { type: "text", value, placeholder: f.placeholder || "", spellcheck: "false" });
    input.addEventListener("input", () => { values[i] = input.value; commit(); input.classList.toggle("bad", !!check(f.check || "none", input.value)); });
    host.appendChild(el("div.row", input,
      btn("−", {
    "aria-label": "remove",
    onclick: () => { values.splice(i, 1); renderTextList(form, f, host, setErr); commit(); },
  })));
  });
  host.appendChild(btn("Add" + (values.length ? " another" : ""), {
    onclick: () => { values.push(""); renderTextList(form, f, host, setErr); },
  }));
}

// One rule is direction, protocol, an optional port range and a remote. They
// are rendered together because they only mean anything together: a port range
// on a protocol with no ports is refused by the API, and a remote naming a
// group that is spelled by hand is a rule that silently allows nothing.
const RULE_DIRECTIONS = ["ingress", "egress"];
const RULE_PROTOCOLS = ["any", "tcp", "udp", "icmp"];

function blankRule() {
  return { direction: "ingress", protocol: "tcp", ports: { from: 443, to: 443 }, remote: { cidr: "0.0.0.0/0" } };
}

function ruleRemoteKind(rule) {
  return rule && rule.remote && Object.prototype.hasOwnProperty.call(rule.remote, "group") ? "group" : "cidr";
}

/// What a role grants: rows of `{verb, collections}`.
///
/// A verb means nothing without the collections it applies to, so it is one
/// control and not two — the same argument `renderRuleList` makes about a
/// security rule. Two lists side by side would let somebody assemble "write"
/// from one row and "networks" from another and get a permission neither of them
/// meant.
///
/// The collections are checkboxes over the ones this cell actually serves, read
/// from the schema the page was built with. Not a text field: a collection typed
/// slightly wrong is a permission nobody will ever hold, which on screen is
/// indistinguishable from a permission that was never granted. And no "all" box,
/// because a role that meant everything would be a second spelling of `admin`.
function renderGrantList(form, f, host, setErr) {
  if (!Array.isArray(form.values[f.key])) form.values[f.key] = [];
  const grants = form.values[f.key];
  clear(host);

  const commit = () => {
    form.values[f.key] = grants;
    let bad = "";
    if (!grants.length) bad = "a role grants something";
    for (const g of grants) {
      if (!Array.isArray(g.collections) || !g.collections.length) {
        bad = "each grant names at least one collection";
      }
    }
    setErr(bad);
  };
  const redraw = () => { renderGrantList(form, f, host, setErr); commit(); };

  grants.forEach((grant, i) => {
    const verb = el("select");
    for (const v of GRANT_VERBS) {
      verb.appendChild(el("option", { value: v.id, selected: grant.verb === v.id ? "" : null }, v.label));
    }
    verb.addEventListener("change", () => { grant.verb = verb.value; commit(); });

    const boxes = el("div.checks");
    if (!Array.isArray(grant.collections)) grant.collections = [];
    for (const c of grantableCollections()) {
      const on = grant.collections.includes(c.id);
      const tick = el("input", { type: "checkbox", checked: on ? "" : null });
      tick.addEventListener("change", () => {
        if (tick.checked) {
          if (!grant.collections.includes(c.id)) grant.collections.push(c.id);
        } else {
          grant.collections = grant.collections.filter((x) => x !== c.id);
        }
        commit();
      });
      boxes.appendChild(el("label.check", {}, tick, c.title));
    }

    host.appendChild(el("div.grant",
      el("div.grantverb", verb),
      boxes,
      btn("Remove", { onclick: () => { grants.splice(i, 1); redraw(); } }),
    ));
  });

  host.appendChild(btn("Add a grant", {
    onclick: () => { grants.push({ verb: "operate", collections: [] }); redraw(); },
  }));

  // Said under the control rather than in the help text, because it is the thing
  // people get wrong: they grant `operate` and expect the screen to be readable.
  host.appendChild(el("p.hint", {},
    "Being able to act on something carries being able to see it. "
    + "Reading everything is what `viewer` is for."));
}

/// The verbs a role may grant, and what each one means.
///
/// `administer` is deliberately absent. It is about *who may*, not about
/// objects, so a role claiming to grant it on one collection would be a lie
/// about what it does — and the one escalation a role system has to be closed
/// against is somebody granting themselves the ability to grant.
const GRANT_VERBS = [
  { id: "read", label: "Read — look at them" },
  { id: "operate", label: "Operate — start, stop, resize, attach, open a console" },
  { id: "write", label: "Write — create and delete" },
];

/// The collections a grant may name.
///
/// From the schema this page was built with, so a cell that serves one more
/// collection offers it here without anybody editing a list. The cell's own
/// machinery — nodes, pools, roles themselves — is left out: those are a cell
/// operator's, and a role granting them would be a role that cannot be honoured.
function grantableCollections() {
  return (SCHEMA || []).filter((c) => c.scope === "project");
}

function renderRuleList(form, f, host, setErr) {
  // The array lives in the form, not in this closure: the control redraws
  // itself after every change, and a rule pushed into a local copy would be
  // gone by the time the redraw read the values back.
  if (!Array.isArray(form.values[f.key])) form.values[f.key] = [];
  const rules = form.values[f.key];
  // The picker fills this in a moment later; the control is drawn once before
  // that, so it must not assume the fetch has happened.
  const groups = (form.refs || {})[f.remoteCollection] || [];
  clear(host);

  const commit = () => {
    form.values[f.key] = rules;
    // Only what the API would refuse. A rule that is merely broad is the
    // operator's business.
    let bad = "";
    for (const r of rules) {
      const kind = ruleRemoteKind(r);
      if (kind === "cidr" && check("cidr", r.remote.cidr || "")) bad = "a remote prefix is address/length";
      if (kind === "group" && !r.remote.group) bad = "choose a group for the remote";
      if (r.ports && r.ports.from > r.ports.to) bad = "a port range runs from the lower number to the higher one";
    }
    setErr(bad);
  };

  const redraw = () => { renderRuleList(form, f, host, setErr); commit(); };

  rules.forEach((rule, i) => {
    const direction = el("select");
    for (const d of RULE_DIRECTIONS) direction.appendChild(el("option", { value: d, selected: rule.direction === d ? "" : null }, d));
    direction.addEventListener("change", () => { rule.direction = direction.value; commit(); });

    const protocol = el("select");
    for (const p of RULE_PROTOCOLS) protocol.appendChild(el("option", { value: p, selected: rule.protocol === p ? "" : null }, p));
    protocol.addEventListener("change", () => {
      rule.protocol = protocol.value;
      // Dropped rather than hidden: a range kept out of sight would be sent
      // with the rule and refused, and the operator would be looking at a form
      // that shows no range at all.
      if (rule.protocol !== "tcp" && rule.protocol !== "udp") delete rule.ports;
      else if (!rule.ports) rule.ports = { from: 1, to: 65535 };
      redraw();
    });

    const row = el("div.row", direction, protocol);

    if (rule.protocol === "tcp" || rule.protocol === "udp") {
      const from = el("input", { type: "number", min: "1", max: "65535", value: String(rule.ports.from), "aria-label": "from port" });
      const to = el("input", { type: "number", min: "1", max: "65535", value: String(rule.ports.to), "aria-label": "to port" });
      from.addEventListener("input", () => { rule.ports.from = Number(from.value); commit(); });
      to.addEventListener("input", () => { rule.ports.to = Number(to.value); commit(); });
      row.appendChild(el("span.idx", "ports"));
      row.appendChild(from);
      row.appendChild(el("span.idx", "to"));
      row.appendChild(to);
    }

    const kind = el("select");
    for (const k of ["cidr", "group"]) kind.appendChild(el("option", { value: k, selected: ruleRemoteKind(rule) === k ? "" : null }, k === "cidr" ? "from prefix" : "from group"));
    kind.addEventListener("change", () => {
      rule.remote = kind.value === "cidr" ? { cidr: "0.0.0.0/0" } : { group: "" };
      redraw();
    });
    row.appendChild(kind);

    if (ruleRemoteKind(rule) === "cidr") {
      const cidr = el("input", { type: "text", value: rule.remote.cidr || "", placeholder: "0.0.0.0/0", spellcheck: "false", "aria-label": "remote prefix" });
      cidr.addEventListener("input", () => { rule.remote.cidr = cidr.value; cidr.classList.toggle("bad", !!check("cidr", cidr.value)); commit(); });
      row.appendChild(cidr);
    } else {
      const pick = el("select", { "aria-label": "remote group" });
      pick.appendChild(el("option", { value: "" }, groups.length ? "Choose…" : "none exist yet"));
      for (const g of groups) {
        const wire = nameOf(g);
        pick.appendChild(el("option", { value: wire, selected: wire === rule.remote.group ? "" : null }, shortName(wire)));
      }
      pick.addEventListener("change", () => { rule.remote.group = pick.value; commit(); });
      row.appendChild(pick);
    }

    row.appendChild(btn("\u2212", { "aria-label": "remove", onclick: () => { rules.splice(i, 1); redraw(); } }));
    host.appendChild(row);
  });

  host.appendChild(btn("Add" + (rules.length ? " another" : " a rule"), {
    id: "addrule",
    onclick: () => { rules.push(blankRule()); redraw(); },
  }));
}

// One listener is a protocol, the port the address answers on, and the port
// the members answer on. Rendered together, like a rule, because three
// parallel list fields would let somebody assemble a listener out of rows that
// do not line up. TCP and UDP only: the fabric's datapath balances no others,
// and a wider choice is a control that produces an error.
const LISTENER_PROTOCOLS = ["Tcp", "Udp"];

function blankListener() {
  return { protocol: "Tcp", port: 443, memberPort: 0 };
}

function renderListenerList(form, f, host, setErr) {
  if (!Array.isArray(form.values[f.key])) form.values[f.key] = [];
  const listeners = form.values[f.key];
  clear(host);

  const commit = () => {
    form.values[f.key] = listeners;
    // Only what the API would refuse: a port of zero, or one address
    // answering one port twice.
    let bad = "";
    const seen = new Set();
    for (const l of listeners) {
      if (!l.port) bad = "say which port the address answers on";
      const claim = l.protocol + "/" + l.port;
      if (seen.has(claim)) bad = "two listeners claim " + claim;
      seen.add(claim);
    }
    setErr(bad);
    form.revalidate(f.key);
  };

  const redraw = () => { renderListenerList(form, f, host, setErr); commit(); };

  listeners.forEach((listener, i) => {
    const protocol = el("select", { "aria-label": "protocol" });
    for (const p of LISTENER_PROTOCOLS) {
      protocol.appendChild(el("option", { value: p, selected: listener.protocol === p ? "" : null }, p.toUpperCase()));
    }
    protocol.addEventListener("change", () => { listener.protocol = protocol.value; commit(); });

    const port = el("input", { type: "number", min: "1", max: "65535", value: String(listener.port || ""), "aria-label": "port" });
    port.addEventListener("input", () => { listener.port = Number(port.value); commit(); });

    // Zero keeps the client's own destination port, which is what forwarding
    // 443 to 443 wants and what the placeholder says.
    const member = el("input", { type: "number", min: "0", max: "65535", placeholder: "same",
      value: listener.memberPort ? String(listener.memberPort) : "", "aria-label": "member port" });
    member.addEventListener("input", () => { listener.memberPort = Number(member.value || 0); commit(); });

    host.appendChild(el("div.row",
      protocol,
      el("span.idx", "port"),
      port,
      el("span.idx", "members on"),
      member,
      btn("−", { "aria-label": "remove", onclick: () => { listeners.splice(i, 1); redraw(); } })));
  });

  host.appendChild(btn("Add" + (listeners.length ? " another" : " a listener"), {
    id: "addlistener",
    onclick: () => { listeners.push(blankListener()); redraw(); },
  }));
}

// Picking disks for Ceph, which is the one control on this page that destroys
// something.
//
// It is inverted from every other picker here. The rest offer what exists and
// let the API refuse the rest; this one lists *everything* each node can see,
// offers only what is provably empty, and prints the reason beside every row it
// will not take. Greying a row out answers "why can I not select this disk" with
// silence, and silence is what sends somebody to a terminal to find out
// something the platform already knew.

/// The refusal for one device, in the model's own words, or "" if it may be had.
///
/// None of the wording is written here. It arrives in the schema, word for word
/// from `ceph::may_consume`, pinned to it by a test in the API crate — so the
/// script does substitution and nothing else, and there is no second opinion in
/// JavaScript about what a filesystem on a disk means.
function diskRefusal(f, device) {
  const state = pick(device, "state") || { kind: "Free" };
  const kind = pick(state, "kind") || "Free";
  const say = (text) => String(text).replace(/\{(\w+)\}/g, (_, key) => {
    const v = key === "minGib" ? f.minGib
      : key === "sizeGib" ? pick(device, "sizeGib")
        : pick(state, key);
    return v === undefined || v === null ? "?" : String(v);
  });
  const template = (f.refusals || []).find((r) => r.kind === kind);
  if (template) return say(template.text);
  // Not free, and nothing here has a sentence for it: a node running a newer
  // agent than this page. Refused rather than offered, because the safe
  // direction when the answer is unknown is the conservative one and this is
  // the one control where being wrong erases somebody's data.
  if (kind !== "Free") return say(f.unknown);
  if (Number(pick(device, "sizeGib") || 0) < Number(f.minGib)) return say(f.tooSmall);
  return "";
}

/// What tells two disks apart at a glance. Spinning versus solid state is here
/// because mixing them in one pool is a decision rather than an accident, and
/// the kernel name because that is what an operator is holding an `lsblk`
/// against.
function diskNote(device) {
  return [
    (pick(device, "sizeGib") || 0) + " GiB",
    pick(device, "rotational") ? "spinning" : "solid state",
    pick(device, "model") || null,
    pick(device, "kernelName") || null,
  ].filter(Boolean).join(" · ");
}

function renderDiskList(form, f, host, setErr) {
  // The array lives on the form for the same reason the rule list's does: this
  // control redraws itself after every change, and a disk pushed into a local
  // copy would be gone by the time the redraw read the values back.
  if (!Array.isArray(form.values[f.key])) form.values[f.key] = [];
  const chosen = form.values[f.key];
  // Filled in a moment later by the picker; the control is drawn once before
  // that, so it must not assume the fetch has happened.
  const nodes = (form.refs || {})[f.collection] || [];
  clear(host);

  const where = (node, device) =>
    chosen.findIndex((o) => pick(o, "node") === node && pick(o, "device") === device);
  const commit = () => {
    form.values[f.key] = chosen;
    // Only what the platform could not carry out. Two OSDs cannot be made from
    // one disk, and a spec that asks for it is one the second step fails on
    // with an error about a device that is already in use.
    const seen = new Set();
    let bad = "";
    for (const o of chosen) {
      const key = pick(o, "node") + "\u0000" + pick(o, "device");
      if (seen.has(key)) bad = pick(o, "device") + " on " + pick(o, "node") + " is listed twice, and one disk makes one OSD";
      seen.add(key);
    }
    setErr(bad);
  };
  const redraw = () => { renderDiskList(form, f, host, setErr); commit(); };
  const add = (node, device) => { chosen.push({ node, device }); redraw(); };
  const drop = (node, device) => {
    const i = where(node, device);
    if (i >= 0) chosen.splice(i, 1);
    redraw();
  };

  // Above the list, not under it. A warning below a list of buttons is a
  // warning read after the click.
  host.appendChild(el("p.warn", f.warning));

  for (const n of nodes) {
    const node = idOf(n);
    const devices = at(statusOf(n), "devices") || [];
    const rows = el("div.diskrows");
    for (const d of devices) {
      const device = pick(d, "path") || "";
      const taken = where(node, device) >= 0;
      // A disk already in the spec reads as taken whatever it reports now.
      // Ceph reports its own disks as OSDs, which `may_consume` refuses — and a
      // control that believed the refusal would render every disk of a working
      // cluster as unavailable, with no way left to remove one.
      const why = taken ? "" : diskRefusal(f, d);
      const row = el("div.disk" + (taken ? ".chosen" : why ? ".refused" : ""),
        { "data-node": node, "data-device": device });
      row.appendChild(el("span.mono", device));
      row.appendChild(el("span.note", diskNote(d)));
      row.appendChild(why
        ? el("span.why", "Not offered: " + why)
        : btn(taken ? "Remove" : "Add", {
          primary: !taken, "data-disk": taken ? "remove" : "add",
          onclick: () => (taken ? drop(node, device) : add(node, device)),
        }));
      rows.appendChild(row);
    }
    host.appendChild(el("div.disknode",
      el("div.diskhost", node,
        devices.length ? null : el("span.note", "reports no disks")),
      rows));
  }

  // Chosen, and no node is reporting it. A node that is down looks exactly like
  // this, and dropping these rows from the screen would let an edit that never
  // touched them silently look like it had removed them.
  const stray = chosen.filter((o) => !nodes.some((n) => idOf(n) === pick(o, "node") &&
    (at(statusOf(n), "devices") || []).some((d) => pick(d, "path") === pick(o, "device"))));
  if (stray.length) {
    host.appendChild(el("div.disknode",
      el("div.diskhost", "Not reported",
        el("span.note", "asked for, and no node is reporting the disk — a node that is down looks like this")),
      el("div.diskrows", stray.map((o) => {
        const node = pick(o, "node"), device = pick(o, "device");
        return el("div.disk.chosen", { "data-node": node, "data-device": device },
          el("span.mono", device),
          el("span.note", "on " + node),
          btn("Remove", { "data-disk": "remove", onclick: () => drop(node, device) }));
      }))));
  }

  if (!nodes.length) host.appendChild(el("div.note", "No node has reported its disks yet."));
}

/// A pool is a name and the two numbers that decide what it survives, and they
/// are rendered together because the second only means anything against the
/// first: a floor equal to the copies is a pool that stops taking writes the
/// moment any node reboots.
function blankPool(f) {
  return { pool: "", size: Number(f.defaultSize), minSize: Number(f.defaultMinSize) };
}

function renderPoolList(form, f, host, setErr) {
  if (!Array.isArray(form.values[f.key])) form.values[f.key] = [];
  const pools = form.values[f.key];
  for (const pool of pools) {
    if (!("__existing" in pool)) {
      Object.defineProperty(pool, "__existing", { value: true, enumerable: false });
    }
  }
  clear(host);

  const commit = () => {
    form.values[f.key] = pools;
    let bad = "";
    for (const p of pools) {
      if (p.delete) continue;
      if (!p.pool) bad = "a pool needs a name";
      else if (CHECKS.id(p.pool)) bad = "a pool's name is " + CHECKS.id(p.pool);
      else if (Number(p.size) < 1 || Number(p.minSize) < 1) bad = "a pool keeps at least one copy and writes at least one";
      else if (Number(p.minSize) > Number(p.size)) {
        bad = "the floor is higher than the number of copies, so nothing could ever be written to " + p.pool;
      }
    }
    setErr(bad);
  };
  const redraw = () => { renderPoolList(form, f, host, setErr); commit(); };

  pools.forEach((p, i) => {
    const name = el("input", { type: "text", value: p.pool || "", placeholder: "volumes",
      spellcheck: "false", "aria-label": "pool name", disabled: p.delete ? "" : null });
    name.addEventListener("input", () => {
      p.pool = name.value;
      name.classList.toggle("bad", !!(name.value && CHECKS.id(name.value)));
      commit();
    });
    const copies = el("input", { type: "number", min: "1", max: "10", value: String(p.size),
      "aria-label": "copies", disabled: p.delete ? "" : null });
    copies.addEventListener("input", () => { p.size = Number(copies.value); commit(); });
    const floor = el("input", { type: "number", min: "1", max: "10", value: String(p.minSize),
      "aria-label": "write floor", disabled: p.delete ? "" : null });
    floor.addEventListener("input", () => { p.minSize = Number(floor.value); commit(); });
    host.appendChild(el("div.row", name,
      el("span.lab", "copies"), copies,
      el("span.lab", "floor"), floor,
      p.delete ? el("span.state.drifting", mark("drifting"), "will be removed") : null,
      btn(p.delete ? "Undo" : "Remove", {
        "aria-label": p.delete ? "keep pool" : "remove pool",
        onclick: () => {
          if (p.__existing) p.delete = !p.delete;
          else pools.splice(i, 1);
          redraw();
        },
      })));
  });

  host.appendChild(btn("Add" + (pools.length ? " another" : " a pool"), {
    id: "addpool",
    onclick: () => {
      const pool = blankPool(f);
      Object.defineProperty(pool, "__existing", { value: false, enumerable: false });
      pools.push(pool);
      redraw();
    },
  }));
}

/// What a reference list offers, in the order it offers it.
///
/// Usually one collection. Where the field has an `also`, a second one whose
/// objects are a *more precise* answer to the same question is offered beneath
/// each of the first's — and only where the imprecise answer has stopped being
/// one. A network with a single subnet is a complete answer and naming that
/// subnet adds nothing but a longer name; a network with two does not say which
/// range an address comes out of, and the platform refuses it rather than
/// choosing. So the control offers exactly what the platform accepts.
function refListOptions(form, f) {
  const first = form.refs[f.collection] || [];
  if (!f.also) return first.map((o) => ({ o, under: false }));
  const more = form.refs[f.also] || [];
  const out = [];
  for (const o of first) {
    const name = nameOf(o);
    const mine = more.filter((m) => at(spec(m), singularOf(f.collection)) === name);
    out.push({ o, under: false, vague: mine.length > 1 });
    if (mine.length > 1) for (const m of mine) out.push({ o: m, under: true });
  }
  return out;
}

/// `networks` → `network`, the field a subnet uses to name the one it slices.
const singularOf = (collection) => collection.replace(/s$/, "");

function renderRefList(form, f, host) {
  const values = Array.isArray(form.values[f.key]) ? form.values[f.key] : [];
  const choices = refListOptions(form, f);
  const offered = choices.map((c) => c.o);
  clear(host);
  // The consequences beside the button are computed from the values, so a
  // control that changes them and says nothing leaves a sentence on screen that
  // has stopped being true — "this guest will have no network", still there
  // after somebody attached one.
  const commit = () => {
    form.values[f.key] = values.filter(Boolean);
    form.revalidate();
  };
  values.forEach((value, i) => {
    const s = el("select");
    s.appendChild(el("option", { value: "" }, "— remove —"));
    for (const c of choices) {
      const wire = f.spelling === "id" ? idOf(c.o) : nameOf(c.o);
      // A network the platform will not take on its own is offered greyed, with
      // its subnets under it: the choice is still visible, and so is the reason
      // it is not the one to make.
      const label = c.under
        ? "    " + shortName(nameOf(c.o)) + " · " + (at(spec(c.o), "cidr") || "")
        : shortName(nameOf(c.o)) + (c.vague ? " — name a subnet below" : "");
      s.appendChild(el("option", { value: wire, disabled: c.vague ? "" : null,
        selected: wire === value ? "" : null }, label));
    }
    s.addEventListener("change", () => {
      if (!s.value) values.splice(i, 1); else values[i] = s.value;
      renderRefList(form, f, host); commit();
    });
    // The order is the order they are attached in, so it has to be changeable.
    host.appendChild(el("div.row", el("span.idx", String(i + 1)), s,
      btn("↑", {
    "aria-label": "up",
    disabled: i === 0 ? "" : null,
    onclick: () => { [values[i - 1], values[i]] = [values[i], values[i - 1]]; renderRefList(form, f, host); commit(); },
  }),
      btn("↓", {
    "aria-label": "down",
    disabled: i === values.length - 1 ? "" : null,
    onclick: () => { [values[i + 1], values[i]] = [values[i], values[i + 1]]; renderRefList(form, f, host); commit(); },
  })));
  });
  host.appendChild(btn(offered.length ? "Add" + (values.length ? " another" : "") : "Nothing to attach yet", {
    disabled: offered.length ? null : "",
    onclick: () => {
        // The first thing that can actually be chosen, which is not always the
        // first thing on offer: a network with two subnets is shown and refused.
        const usable = choices.find((c) => !c.vague);
        const first = usable ? (f.spelling === "id" ? idOf(usable.o) : nameOf(usable.o)) : "";
        values.push(first); form.values[f.key] = values; renderRefList(form, f, host);
        form.revalidate();
      },
  }));
  // "Nothing to attach yet" is true and useless on its own, and now that the
  // button it sits on is genuinely disabled it is a dead end. A project that
  // has never had a network reaches this on its very first guest, and what it
  // needs is the order to do things in.
  //
  // The schema's own sentence where the field carries one. Where it does not —
  // `networks` carries none, because the field was written for a platform where
  // it could not be empty — the collection's own title is at least where to go.
  if (!offered.length) {
    const from = collection(f.collection);
    host.appendChild(el("p.muted", f.whenEmpty ||
      "Nothing under " + ((from && from.title) || f.collection) +
      " to attach yet. Make one there first."));
  }
}

// ---- the dialog ------------------------------------------------------------

function closeDialog() {
  const d = $("dialog"), s = $("dialogscrim");
  if (d) d.remove();
  if (s) s.remove();
}

/// The flat answers as the spec's own shape, dropping what was never answered.
///
/// `clear` is the set of keys the operator **emptied**, and it is only ever
/// non-empty on an edit. Both halves are load-bearing:
///
///  * On a **create**, an empty list has to be left out. This API reads
///    `ports: []` as "a guest on no network" — a different request from saying
///    nothing, which gets the project's default network. Sending the form's
///    untouched empty list would quietly make every new guest unreachable.
///  * On an **edit**, leaving it out is the bug. Taking the last volume off the
///    list, or emptying a text field, sent nothing at all; a patch is an RFC
///    7386 merge, so a key that is absent is a key that keeps the value it had
///    — and the toast said the change had been asked for.
///
/// A cleared scalar goes as `null`, which is how that merge spells "remove
/// this": `""` would be *a value*, and this platform has been bitten by one
/// already — an empty pool on a volume matched no pool agent's filter and left
/// the volume unprovisioned for ever with nothing saying why. A cleared list
/// goes as `[]`, because the merge replaces an array whole.
function nest(flat, clear) {
  const out = {};
  for (const [path, value] of Object.entries(flat)) {
    const blank = value === "" || value === undefined || value === null ||
      (Array.isArray(value) && !value.length);
    if (blank && !(clear && clear.has(path))) continue;
    const send = blank ? (Array.isArray(value) ? [] : null) : value;
    const segs = path.split(".");
    let here = out;
    for (const seg of segs.slice(0, -1)) here = here[seg] || (here[seg] = {});
    here[segs[segs.length - 1]] = send;
  }
  return out;
}

/// The keys this edit **unset**: they arrived with a value and have none now.
///
/// "Cleared" and "never filled in" look identical in `form.values` — both are
/// `""` or `[]` — so the difference is the object the form opened on. Only that
/// comparison can tell a removal from an unanswered question.
///
/// Numbers, switches and moments are left out on purpose. An empty stepper is
/// an unanswered stepper, not a request to unset a size — nobody clears the
/// vCPUs of a machine — and a switch and a moment are never empty in the first
/// place. Asking to remove `vcpus` from a spec that has to have one would be a
/// refusal earned by the form rather than by the operator.
function cleared(coll, before, values) {
  const held = (v) => (Array.isArray(v) ? v.length > 0 : v !== "" && v !== undefined && v !== null);
  const out = new Set();
  for (const f of coll.fields) {
    if (f.derived || f.kind === "number" || f.kind === "switch" || f.kind === "moment") continue;
    if (held(before[f.key]) && !held(values[f.key])) out.add(f.key);
  }
  return out;
}

function flatten(obj, fields) {
  const out = {};
  for (const f of fields) {
    const v = at(obj, f.key);
    if (v !== undefined && v !== null) out[f.key] = v;
  }
  return out;
}

/// The same, with the lists copied.
///
/// `flatten` hands back the very array that is on the resource, and every list
/// control edits its array in place — so removing a row removed it from the
/// object the sheet was still showing, and there was nothing left to compare an
/// edit against. `cleared` needs a copy of what *arrived* to tell a removal
/// from a question nobody answered.
function arrived(obj, fields) {
  const out = flatten(obj, fields);
  for (const [key, v] of Object.entries(out)) if (Array.isArray(v)) out[key] = v.slice();
  return out;
}

/// The body a create takes. The contract says "id in the body" and no more, so
/// the exact shape is decided in one place — if the API wants another, this is
/// the function that changes and nothing else does.
const createBody = (id, specValues) => ({ id, spec: specValues });

/// Whether this account could answer this question at all.
///
/// A picker over a collection the API refuses this account can only ever say
/// "none exist yet". A tenant was offered "Pinned to node" — nodes are the
/// cell's, and 403 to them — and "Passed-through devices", and both were empty
/// controls with no way to find out why. An empty control is not neutral: it
/// reads as "this cell has none", which is a claim about the platform rather
/// than about what this token may see.
///
/// Only where the field is optional. A **required** one nobody can fill is a
/// form that cannot be submitted, and hiding it would turn a dead end somebody
/// can read into one they cannot. Derived fields stay for the same reason they
/// are rendered at all: they are shown, not asked — an attachment's node is the
/// answer the platform is going to give, said where the choice that decides it
/// is being made.
function askable(f, candidates) {
  if (f.required || f.derived) return true;
  // A field the platform answers for is answerable whatever the collection
  // behind it may be listed by: `:explainMigration` names the destinations and
  // the picker never lists `nodes` at all.
  if ((candidates || {})[f.key]) return true;
  const of = f.kind === "ref" || f.kind === "refList" ? f.collection : null;
  if (!of || !CELL_ONLY.includes(of)) return true;
  return !!(session.who && session.who.cellAdmin);
}

/// Fields that come out from behind the disclosure for one collection.
///
/// The size of the machine is the machine. vCPUs, memory and root disk sat
/// behind "More settings (18)", pre-seeded to 2 / 2048 / 20 — so the single
/// most important fact about the thing being made was off screen, and a flavor
/// that rewrites all three rewrote nothing anybody could see.
///
/// The schema still calls them `advanced`, and that is right where it is read
/// from: on the sheet they are three details of a machine somebody is looking
/// over. On the form they are the subject — of the create, and of the resize
/// that is the commonest edit an instance ever gets.
const BROUGHT_UP = { instances: ["vcpus", "memoryMib", "rootDiskGib"] };

const deeper = (coll, f) => f.advanced && !(BROUGHT_UP[coll.id] || []).includes(f.key);

function openForm({ coll, title, blurb, values, submitLabel, onSubmit, candidates, locked }) {
  closeDialog();
  const form = {
    coll, values: { ...values },
    errs: {}, inputs: {}, shows: {}, pickers: [], refs: {}, boxes: {},
    // Collections this form has already asked twice for. See `fillPicker`.
    reasked: new Set(),
    // A picker the platform answers for, and the fields this dialog was opened
    // about rather than opened to ask.
    candidates: candidates || null, locked: locked || [],
    setValue(key, value) {
      form.values[key] = value;
      const input = form.inputs[key];
      if (input) input.value = value ?? "";
      // A control that draws more than an input's value — a stepper and the
      // second reading under it — redraws itself from the value it was handed.
      const show = form.shows[key];
      if (show) show(value);
      // A picker is set through the same path that fills it, so a value derived
      // from another object is matched exactly as one read off the wire is.
      // Assigning straight to the select silently clears anything it has no
      // option for — which is every bare id.
      const picker = form.pickers.find((p) => p.field.key === key);
      if (picker) fillPicker(form, picker);
    },
    revalidate() { /* replaced below, once the whole form exists */ },
    refilter() {},
  };

  // A modal task dims what it covers. It does not dismiss on a click outside:
  // that is the easiest gesture to make by accident and it would throw away
  // everything typed. Cancel and Escape both say so deliberately.
  const scrim = el("div", { id: "dialogscrim" });
  const dialog = el("div", { id: "dialog", role: "dialog", "aria-label": title });
  const common = el("div.fields"), advanced = el("div.fields.hidden");
  const problems = el("p.err.hidden");

  // Said beside the button, not on a field: these are not mistakes, and
  // marking a field bad for one would refuse a thing the platform accepts.
  const notes = el("div.consequences");
  form.revalidate = () => {
    const bad = crossCheck(coll, form.values);
    for (const [key, setErr] of Object.entries(form.errs)) {
      const f = coll.fields.find((x) => x.key === key);
      if (!f) continue;
      const own = check(f.check || "none", form.values[key] ?? "");
      setErr(own || outOfRange(f, form.values[key]) || bad[key] || "");
    }
    clear(notes);
    for (const line of consequences(coll, form.values)) {
      notes.appendChild(el("p.note", line));
    }
  };
  form.refilter = (changed) => {
    for (const p of form.pickers) {
      if (p.field.filterBy === changed) { fillPicker(form, p); continue; }
      // A picker whose options are *the platform's answer* is asked again on
      // any other change, because the answer is computed from the whole form.
      // Migration is the case: `:explainMigration` refuses different things per
      // mode — a cold move crosses processors a live one cannot — so a picker
      // filled once, live, greys out every destination a mixed fleet has.
      const asks = (form.candidates || {})[p.field.key];
      if (asks && changed !== p.field.key) fillPicker(form, p);
    }
  };

  for (const f of coll.fields) {
    // Derived fields are rendered, never asked: a value the platform computes
    // is worth showing before the request — which node will open the volume,
    // which VNI was assigned — and the control is disabled below.
    if (!askable(f, form.candidates)) continue;
    (deeper(coll, f) ? advanced : common).appendChild(fieldControl(form, f));
  }

  dialog.appendChild(el("h2", title));
  dialog.appendChild(el("p.prose", blurb || coll.blurb));
  dialog.appendChild(el("div", { style: "height:var(--space-6)" }));
  dialog.appendChild(common);
  // Replaced below where there is a deeper level to open. A form with none is
  // a form where nothing can be hidden, and this stays the no-op it looks like.
  let reveal = () => {};
  if (advanced.childElementCount) {
    // The common path first, the rest one level deeper. Not hidden — one click
    // away, and the click says how many are behind it.
    const n = advanced.childElementCount;
    const toggle = el("button.disclose", { type: "button", id: "moresettings",
      "aria-expanded": "false", "aria-controls": "moresettingsfields" },
      "More settings (" + n + ")");
    // The deeper level is a level: what it opens sits inside its own inset
    // surface, so the rest of the form reads as *behind* the common path rather
    // than as more of it. Without the container the disclosure is a button
    // floating between two identical field grids, which is the same crowding
    // one click later.
    advanced.id = "moresettingsfields";
    advanced.classList.add("deeper");
    toggle.addEventListener("click", () => {
      const shown = !advanced.classList.toggle("hidden");
      toggle.setAttribute("aria-expanded", String(shown));
      toggle.classList.toggle("open", shown);
      toggle.textContent = (shown ? "Fewer settings" : "More settings (" + n + ")");
    });
    // Through the button rather than past it, so the label and `aria-expanded`
    // say the same thing afterwards as they would have if it had been pressed.
    reveal = () => { if (advanced.classList.contains("hidden")) toggle.click(); };
    dialog.appendChild(toggle);
    dialog.appendChild(advanced);
  }
  dialog.appendChild(notes);
  dialog.appendChild(problems);

  // Put the field that stopped the form in front of whoever has to fix it.
  //
  // A refusal or a failed check on a field behind "More settings" was written
  // into a hidden container, and the banner said "Fix Memory first." about a
  // control that was not on the screen — the one sentence explaining what
  // happened, written where nobody could read it. The disclosure opens itself
  // when what failed is inside it.
  const point = (key) => {
    const box = form.boxes[key];
    if (!box) return;
    if (advanced.contains(box)) reveal();
    // Guarded: this is the one call here that depends on the view rather than
    // on the document, and a form that cannot scroll must still report.
    try { box.scrollIntoView({ block: "center" }); } catch (e) { /* not scrollable */ }
  };

  const submit = btn(submitLabel, { primary: true, id: "submitform" });
  submit.addEventListener("click", async () => {
    form.revalidate();
    const missing = coll.fields.filter((f) => f.required && !f.derived &&
      (form.values[f.key] === undefined || form.values[f.key] === ""));
    // The same three judgements the field controls make, in the same order, so
    // submit cannot pass something a control has already refused. `outOfRange`
    // is here because it was the one that got away: the stepper said "between
    // 1 and 256" and the post went out with 300 in it.
    const bad = Object.entries(form.errs).find(([key]) => {
      const f = coll.fields.find((x) => x.key === key);
      return f && (check(f.check || "none", form.values[key] ?? "") ||
        outOfRange(f, form.values[key]) || crossCheck(coll, form.values)[key]);
    });
    if (missing.length || bad) {
      point(missing.length ? missing[0].key : bad[0]);
      fill(problems, missing.length
        ? "Still needed: " + missing.map((f) => f.label).join(", ")
        : "Fix " + (coll.fields.find((f) => f.key === bad[0]) || {}).label + " first.");
      problems.classList.remove("hidden");
      return;
    }
    problems.classList.add("hidden");
    working(submit);
    try {
      await onSubmit(form);
      closeDialog();
    } catch (e) {
      settled(submit);
      // The API points at the offending path when there is one, so the message
      // lands on the control rather than in a banner nobody can act on. When it
      // does not, one refusal is still placeable without guessing: the only
      // thing that can already exist is the name.
      const named = e.field || (e.code === "ALREADY_EXISTS" ? "id" : "");
      const key = named.replace(/^spec\./, "");
      if (key && form.errs[key]) {
        form.errs[key](e.message);
        point(key);
        fill(problems, "The API refused " + key + ".");
      } else {
        fill(problems, e.message);
      }
      problems.classList.remove("hidden");
    }
  });

  dialog.appendChild(el("div.dialogacts",
    el("span.grow"),
    btn("Cancel", { id: "cancelform", onclick: closeDialog }),
    submit));

  document.body.appendChild(scrim);
  document.body.appendChild(dialog);

  // The pickers are filled after the form is on screen: a select that waits for
  // a round trip before anything renders is a dialog that appears late.
  for (const p of form.pickers) fillPicker(form, p);
  // Once, on open. The consequences of what is *already* filled in are the ones
  // that matter most — a form that only spoke after somebody typed said nothing
  // at all to the person who pressed Create straight away, which is exactly the
  // person it was written for.
  form.revalidate();
  return form;
}

async function fillPicker(form, p) {
  const f = p.field;
  // Some choices are not "everything that exists": they are what the platform
  // has already said it would accept for this particular object. Where there is
  // such an answer it is the picker, because offering the rest and letting the
  // API refuse them is making somebody find out the hard way.
  const ask = (form.candidates || {})[f.key];
  if (ask) return fillFromAnswer(form, p, await ask(form));
  let offered = await options(f.collection);
  // Nothing on offer is the one answer worth asking for twice.
  //
  // The picker cache is filled by whichever screen needed a collection first
  // and kept until a write or a project switch clears it, so an answer that
  // was empty when it was taken is still the answer this form gets. On a board
  // that reads as "nothing here yet"; on a form it reads as "this project has
  // none", which is how the new-instance Networks list offered nothing to a
  // project that had a network. Asked once more, past the cache, and only where
  // there was nothing to show anyway — so the healthy path costs nothing.
  if (!offered.length && form.reasked && !form.reasked.has(f.collection)) {
    form.reasked.add(f.collection);
    forgetOptions(f.collection);
    offered = await options(f.collection);
  }
  // The cell's public pools, beside the project's own ranges. A floating IP
  // draws from an external network the operator declared at cell scope; a
  // picker that only knew the project's subnets could never offer the one
  // thing the form exists to hand out.
  if (form.coll.id === "floatingips" && f.key === "subnet") {
    try {
      const [nets, subs] = await Promise.all([
        request("GET", "/api/v1/networks").then((r) => itemsOf(r.body, collection("networks"))),
        request("GET", "/api/v1/subnets").then((r) => itemsOf(r.body, collection("subnets"))),
      ]);
      const external = new Set(nets.filter((n) => at(spec(n), "external") === true).map(nameOf));
      const pools = subs.filter((sn) => external.has(String(at(spec(sn), "network"))));
      const known = new Set(offered.map(nameOf));
      offered = [...pools.filter((sn) => !known.has(nameOf(sn))), ...offered];
    } catch (e) { /* a cell with no pools offers what the project has */ }
  }
  if (f.filterBy) {
    const want = form.values[f.filterBy];
    // Only what belongs: a subnet picker on a chosen network offers that
    // network's subnets, and nothing at all before one is chosen.
    offered = want ? offered.filter((o) => at(spec(o), f.filterBy) === want) : [];
  }
  form.refs[f.collection] = offered;
  // The second collection a field offers a more precise answer from — fetched
  // here so the control has both before it draws, rather than drawing once
  // without and again with.
  if (f.also) form.refs[f.also] = await options(f.also).catch(() => []);
  if (p.render) { p.render(); return; }

  const s = p.select;
  const keep = form.values[f.key] ?? "";
  clear(s);
  s.appendChild(el("option", { value: "" },
    f.filterBy && !form.values[f.filterBy] ? "Choose a " + f.filterBy + " first" :
      offered.length ? (f.required ? "Choose…" : "— none —") : "none exist yet"));
  // One sentence, not one per fill. A narrowed picker is refilled every time
  // the field it follows changes, and each empty answer appended another copy
  // of the same paragraph under the control.
  const already = form.boxes[f.key] && form.boxes[f.key].querySelector("p.muted");
  if (already) already.remove();
  if (!offered.length && f.whenEmpty && form.boxes[f.key]) {
    form.boxes[f.key].appendChild(el("p.muted", f.whenEmpty));
  }
  // How the platform spells this reference. A node is a bare id — that is what
  // the scheduler writes and what ownership is decided by — and everything else
  // is a full resource name. The API refuses the wrong one at the door, so the
  // picker has to produce the right one rather than a plausible one.
  const wire = (o) => (f.spelling === "id" ? idOf(o) : nameOf(o));
  // A family first, where images declare one: `families/debian-13` asks the
  // platform for the newest and is what most people mean — the concrete builds
  // below it are for pinning. Resolved once at create and written down, so a
  // guest never changes its operating system on a restart.
  if (f.collection === "images") {
    const families = [...new Set(offered.map((o) => String(pick(spec(o), "family") || "").trim()).filter(Boolean))];
    for (const fam of families.sort()) {
      s.appendChild(el("option", { value: "families/" + fam }, fam + " — always the newest"));
    }
  }
  for (const o of offered) {
    // An image leads with what it *is*; a flavor leads with the name it is
    // chosen by, which is the bare id the form sends — `shortName` of a
    // cell-wide object keeps the collection in front of it, so the menu read
    // `flavors/m1-small` and `flavors/m1-medium` and said nothing at all about
    // the two sizes. Everything else leads with its name, which for everything
    // else is already the readable thing.
    const label = f.collection === "images"
      ? imageTitle(o) + optionNote(f.collection, o)
      : f.collection === "flavors"
        ? idOf(o) + optionNote(f.collection, o)
        : shortName(nameOf(o)) + optionNote(f.collection, o);
    s.appendChild(el("option", { value: wire(o) }, label));
  }
  if (offered.some((o) => wire(o) === keep)) { s.value = keep; return; }
  if (!keep) return;
  // Something already on the object is spelled the other way. Keep the spelling
  // that arrived rather than rewriting a field this edit never touched — a form
  // that silently normalises somebody's value changes what the object says
  // without anybody asking. If the API refuses it, it says so, loudly.
  const same = offered.find((o) => nameOf(o) === keep || idOf(o) === keep);
  const option = same && [...s.options].find((o) => o.value === wire(same));
  if (option) { option.value = keep; s.value = keep; return; }
  // Narrowed by another field, and what is kept is not among what that field's
  // *current* answer admits: it belongs to the one before it. Choosing network
  // A, then a subnet of A, then network B left A's subnet selected and
  // labelled "— as it is", and the create was refused, because a port's subnet
  // has to be on the port's network. The question has been asked again, so the
  // previous answer goes rather than being carried over as something the
  // object says.
  if (f.filterBy) {
    form.values[f.key] = "";
    s.value = "";
    form.revalidate();
    return;
  }
  // Not offered at all — and still what the object says. A guest's image is
  // the case: the picker offers families, the object carries the build the
  // family resolved to when it was made, and the two never match. Clearing
  // the field here made every edit of an existing guest stop at "Still needed:
  // Image", so nobody could change its size or power without pretending to
  // choose an operating system. The value stays, shown as itself; whether it
  // may change is the API's call, and the schema locks it where it may not.
  s.appendChild(el("option", { value: keep }, await keptLabel(form, f, keep)));
  s.value = keep;
}

/// What to call a value the picker did not offer: an image by its title, when
/// it can be found; anything else by its short name.
async function keptLabel(form, f, keep) {
  if (f.collection === "families" || f.collection === "images") {
    const images = form.refs.images || await options("images").catch(() => []);
    const image = images.find((o) => nameOf(o) === keep);
    if (image) return imageTitle(image) + " — as built";
  }
  return shortName(keep) + " — as it is";
}

/// An answer of the shape `{ candidates: [{ id, ok, why, detail }], trouble }`,
/// rendered as a picker that can only produce something the platform has said
/// yes to.
///
/// What cannot be chosen is still *shown*, disabled and with the sentence
/// beside it. Leaving it out would answer "why can I not send it there" with
/// silence, and silence is what sends somebody to a log file.
function fillFromAnswer(form, p, answer) {
  const f = p.field, s = p.select;
  const list = (answer && answer.candidates) || [];
  const keep = form.values[f.key] ?? "";
  const usable = list.filter((c) => c.ok);

  clear(s);
  s.appendChild(el("option", { value: "" },
    !list.length ? "nothing to choose from"
      : usable.length ? (f.required ? "Choose…" : "— none —")
        : "none of them can take it"));
  for (const c of list) {
    s.appendChild(el("option", { value: c.id, disabled: c.ok ? null : "" },
      c.ok ? c.id + (c.detail ? "  " + c.detail : "") : c.id + " — cannot take it"));
  }
  if (usable.some((c) => c.id === keep)) s.value = keep;
  else { form.values[f.key] = ""; s.value = ""; }

  // The reasons, under the control, where the choice is being made.
  const host = p.host || (p.host = el("div.candidates"));
  if (!host.parentNode) s.parentNode.insertBefore(host, s.nextSibling);
  const refused = list.filter((c) => !c.ok);
  // A field carrying an answer needs the row: squeezed into a column of the
  // fields grid, the sentence explaining a refusal wraps one word per line,
  // which is a sentence nobody reads.
  const box = form.boxes[f.key];
  if (box && refused.length) box.classList.add("wide");
  fill(host,
    answer && answer.trouble ? el("p.err", answer.trouble) : null,
    refused.length
      ? el("table.reject",
          el("thead", el("tr",
            el("th", { style: "width:120px" }, "Cannot take it"),
            el("th", { style: "width:150px" }, "Because"),
            el("th", ""))),
          el("tbody", refused.map((c) => el("tr",
            el("td.mono", String(c.id)),
            el("td.mono", String(c.why || "—")),
            el("td.muted", String(c.detail || ""))))))
      : null);
}

/// What tells two options apart, beside the name. A list of digests is not a
/// choice anybody can make.
/// What to call an image, for somebody who has not memorised its digest.
///
/// An image's *name* carries its digest, because that is what makes fetching
/// one verifiable — and it is unreadable. A picker that offered
/// `images/sha256-cbf3e1f5…` and nothing else asked a person to choose an
/// operating system from a hash, and two images built from the same bytes in
/// two projects rendered identically.
///
/// So: the file it came from, or the guest it was captured from, and then the
/// facts that tell two similar ones apart.
/// What to call an image in front of a person.
///
/// Its *name* is its digest, because that is what makes fetching one verifiable
/// — and `images/sha256-cbf3e1f588f02f8d738dbecb…` is not an answer to "which
/// operating system is this". So: the family it belongs to, and which one in the
/// family, both of which somebody chose and typed.
///
/// The two fallbacks are for images published before a family could be declared.
/// A capture says which guest it came from; anything else is guessed out of the
/// source URL's last path segment, which is a guess and is why declaring a
/// family exists.
function imageTitle(o) {
  const sp = spec(o);
  const family = String(pick(sp, "family") || "").trim();
  if (family) {
    const version = String(pick(sp, "version") || "").trim();
    return version ? family + " " + version : family;
  }
  const from = pick(sp, "sourceInstance");
  if (from) return "from " + shortName(from);
  const url = String(pick(sp, "sourceUrl") || "");
  const file = url.split("?")[0].split("/").filter(Boolean).pop() || "";
  const base = file.replace(/\.(qcow2|raw|img|iso)$/i, "");
  return base || "image";
}

function optionNote(collectionId, o) {
  const st = statusOf(o), sp = spec(o);
  if (collectionId === "images") {
    // Where it lives, because two projects may hold the same bytes and a
    // catalogue image is not the same offer as one of your own.
    const name = nameOf(o);
    const where = name.startsWith("projects/")
      ? name.split("/")[1]
      : "catalogue";
    const digest = (idOf(o) || "").replace(/^sha(256|512)-/, "").slice(0, 8);
    // A size nobody has measured yet is left out. It is reported by whoever
    // fetches the bytes, so a freshly published catalogue entry has none — and
    // rendering that as "0" reads as an empty image rather than an unknown one.
    const size = Number(pick(sp, "sizeBytes")) || 0;
    return "  " + (pick(sp, "format") || "") + (size ? " " + bytes(size) : "")
      + "  ·  " + where + "  ·  " + digest;
  }
  if (collectionId === "nodes") {
    const free = Number(pick(pick(st, "capacity") || {}, "vcpus") || 0) -
      Number(pick(pick(st, "allocated") || {}, "vcpus") || 0);
    return "  " + (pick(sp, "schedulable") === false ? "draining" : free + " vCPU free");
  }
  if (collectionId === "flavors") {
    // What a flavor *is*, because the name is a code. `m1-small` is not an
    // answer to "how big a machine do I want" — the three numbers are, and the
    // sentence an operator wrote beside them says which job it was bought for.
    const vcpus = Number(pick(sp, "vcpus")) || 0;
    const memory = Number(pick(sp, "memoryMib")) || 0;
    const said = String(pick(sp, "description") || "").trim();
    return " — " + [
      vcpus + (vcpus === 1 ? " vCPU" : " vCPUs"),
      mibAlso(memory) || memory + " MiB",
      (Number(pick(sp, "rootDiskGib")) || 0) + " GiB disk",
      said || null,
    ].filter(Boolean).join(" · ");
  }
  if (collectionId === "volumes") return "  " + (pick(sp, "sizeGib") || 0) + " GiB";
  if (collectionId === "subnets") return "  " + (pick(sp, "cidr") || "");
  if (collectionId === "instances") return "  " + (pick(st, "state") || "Unknown");
  return "";
}

/// What a create starts with.
///
/// One rule, and the seed that broke it is gone: a default belongs here only if
/// it is **visible in a control** and does not contradict what the platform
/// would have done on its own. `out.mtu = 1500` was neither. The field is one
/// disclosure deeper, so nobody saw it, and its own help says the opposite —
/// "1450 when left empty: a VXLAN header is 50 bytes, and a tenant network
/// handed the wire's own 1500 black-holes every large packet in a way that
/// looks like an application bug for a week". The form was quietly asking for
/// the one number the documentation warns against.
///
/// What is left is seeded into a control somebody can see and change before
/// pressing Create: a switch shows its position, a segmented choice shows which
/// option is chosen, a stepper shows its number.
function defaults(coll) {
  const out = {};
  for (const f of coll.fields) {
    if (f.kind === "switch") out[f.key] = f.key === "schedulable";
    else if (f.kind === "choice" && f.options.length) out[f.key] = f.options[0].value;
    else if (f.kind === "choiceList" && f.options.length) out[f.key] = [f.options[1] ? f.options[1].value : f.options[0].value];
    else if (f.kind === "number" && !f.advanced) out[f.key] = f.min;
  }
  if (coll.id === "volumes") out.sizeGib = 10;
  // On the common path now — see `BROUGHT_UP` — so these are three numbers on
  // the screen rather than three behind a disclosure, and a flavor that
  // rewrites them rewrites something visible.
  if (coll.id === "instances") { out.vcpus = 2; out.memoryMib = 2048; out.rootDiskGib = 20; }
  return out;
}

function poolRequestError(values) {
  const backend = String(values.backend || "External");
  if (backend !== "External" && !String(values.backendTarget || "").trim()) {
    return "Choose the " + (backend === "Ceph" ? "Ceph pool" : backend === "Lvm" ? "volume group" : "directory") + ".";
  }
  if (String(values.scope || "Global") === "Machine" && !String(values.node || "").trim()) {
    return "Choose the machine that holds this pool.";
  }
  if (["Directory", "Lvm"].includes(backend) && String(values.scope || "Global") !== "Machine") {
    return backend + " storage is local to one machine. Set Reach to Machine.";
  }
  return "";
}

/// `opts` is how one create differs from another — a title, values decided
/// before the dialog opened, a picker the platform answers for. Everything else
/// about creating is the same for every collection, which is why there is one
/// of these rather than a screen per type.
function openCreate(coll, opts = {}) {
  const form = openForm({
    coll,
    title: opts.title || "New " + coll.singular,
    blurb: opts.blurb,
    values: {
      ...defaults(coll),
      // Where it goes, for the collections that have two answers. The project
      // leads, because that is what most creates are and what a tenant sees when
      // there is no choice at all.
      ...(offersBothScopes(coll) && session.project ? { __scope: "project" } : {}),
      ...(opts.values || {}),
    },
    submitLabel: opts.submitLabel || "Create",
    candidates: opts.candidates,
    locked: opts.locked,
    async onSubmit(f) {
      if (coll.id === "pools") {
        const problem = poolRequestError(f.values);
        if (problem) throw new Error(problem);
      }
      const id = f.values.__id;
      // `__scope` is the form's, not the object's: it decides the address the
      // create goes to and must not travel in the body as if it were a field.
      const scope = f.values.__scope;
      const values = { ...f.values };
      delete values.__scope;
      const body = createBody(id, nest(settable(coll, values)));
      const answer = await create(coll, body, scope);
      forgetOptions(coll.id);
      // A registration token comes back exactly once — the platform keeps a
      // hash and cannot show it again — so it gets a panel of its own rather
      // than a toast that scrolls away, with the one command it is for.
      const minted = answer && (answer.nodeToken || answer.poolToken);
      if (minted) {
        await show(coll.id);
        // After the form's own dialog is gone, which the caller closes the
        // moment this returns. `queueMicrotask` is not enough — the close is
        // in the caller's next statement, not in a task — so the panel is
        // opened from a timer that runs after it.
        const kind = answer.nodeToken ? "node" : "pool";
        setTimeout(() => showAgentToken(id, minted, kind, body.spec || {}), 0);
        return;
      }
      toast(answer && answer.operation
        ? "Asked for. Operation " + shortName(answer.operation) + " is following it."
        : "Asked for. Watch it converge below.");
      await show(coll.id);
      const made = view.items.find((r) => idOf(r) === id);
      if (made) openSheet(coll, made);
    },
  });

  // The id is asked for first and separately: it is the one thing that cannot
  // be changed afterwards, and it is not part of the spec.
  const dialog = $("dialog");
  // No required marker: the id is **optional**, and it was carrying the same
  // coloured dot as a field the form will refuse to submit without. Left empty
  // the API mints a readable one — `project-85ad6cd4` — so the dot was telling
  // everybody who meets this platform that they have to invent an identifier
  // before they may have anything, which is the one thing the minting exists to
  // avoid.
  const idField = el("div.field",
    el("label", { for: "f-id" }, "Id"),
    el("input", { id: "f-id", type: "text", spellcheck: "false",
      placeholder: coll.singular + "-1", "aria-describedby": "f-id-hint f-id-err" }),
    el("div.hint", { id: "f-id-hint" },
      "Lowercase, and permanent — it is how everything else will refer to this "
      + coll.singular + ". Left empty, the platform names it."),
    el("div.err.hidden", { id: "f-id-err" }));
  const input = idField.querySelector("input");
  // Suggested, not imposed: a migration proposed from an instance can name
  // itself after the guest, and an operator who wants another name types one.
  if (opts.id) { input.value = opts.id; form.values.__id = opts.id; }
  input.addEventListener("input", () => {
    form.values.__id = input.value;
    const m = input.value ? CHECKS.id(input.value) : "";
    const box = $("f-id-err");
    box.textContent = m; box.classList.toggle("hidden", !m);
    input.classList.toggle("bad", !!m);
    if (m) input.setAttribute("aria-invalid", "true"); else input.removeAttribute("aria-invalid");
  });
  // Under both names: the form knows it as `__id` because it is not part of the
  // spec, and the API refuses it as `id`. A refusal that cannot find its
  // control ends up in a banner, which is the one place it cannot be acted on.
  form.errs.__id = form.errs.id = (m) => {
    const box = $("f-id-err");
    box.textContent = m || ""; box.classList.toggle("hidden", !m);
    input.classList.toggle("bad", !!m);
    if (m) input.setAttribute("aria-invalid", "true"); else input.removeAttribute("aria-invalid");
  };
  // Where it goes, before what it is: an image published to the cell and one
  // published to a project are different offers, and the second question reads
  // differently once the first is answered.
  const first = [];
  if (offersBothScopes(coll) && session.project) {
    const pick = el("select", { id: "f-scope" },
      el("option", { value: "project" }, "This project — " + session.project),
      el("option", { value: "global" }, "The whole cell — everybody can boot it"));
    pick.value = form.values.__scope || "project";
    pick.addEventListener("change", () => { form.values.__scope = pick.value; });
    first.push(el("div.field",
      el("label", { for: "f-scope" }, "Where"),
      pick,
      el("div.hint",
        "A cell image is the catalogue: every project may boot it, and only a cell "
        + "operator may publish one. A project image belongs to " + session.project
        + " and is invisible to everybody else.")));
  }
  first.push(idField);
  dialog.insertBefore(el("div.fields", ...first), dialog.querySelector(".fields"));
  input.focus();
  return form;
}

/// The one-time registration token, and what to do with it.
///
/// Shown once and never again: the platform keeps a hash of it, so a dialog
/// that could be reopened would be a dialog that lies. That is also why this is
/// a panel somebody has to dismiss rather than a toast — a credential that
/// scrolls away while an operator is looking at the board is a node that has to
/// be deleted and made again.
///
/// The command is here rather than in a document because this is the moment it
/// is needed: the token is on the screen, the node id is known, and the URL is
/// the one this console is talking to.
function showAgentToken(id, token, kind, requested = {}) {
  // Two agents, two ways in. A node's token is what the setup wizard is asked
  // for; a pool's is a file its agent reads, because a pool is not a machine
  // being installed — it is a store on one that already exists, and the
  // machine may not be this cell's at all.
  const backend = String(pick(requested, "backend") || "External").toLowerCase();
  const target = String(pick(requested, "backendTarget") || "");
  const thin = String(pick(requested, "thinPool") || "");
  const backendEnv = backend === "ceph"
    ? "VELSTRA_POOL_BACKEND=ceph\nVELSTRA_CEPH_POOL=" + target
    : backend === "lvm"
      ? "VELSTRA_POOL_BACKEND=lvm\nVELSTRA_LVM_GROUP=" + target + (thin ? "\nVELSTRA_LVM_THIN_POOL=" + thin : "")
      : backend === "directory"
        ? "VELSTRA_POOL_BACKEND=directory\nVELSTRA_POOL_DIR=" + target
        : "# Keep the backend already configured for this agent";
  const line = kind === "node"
    ? "sudo velstra-cloud-node setup   # node id: " + id + ", control plane: " + location.origin
    : "# /etc/velstra/pool.env\nVELSTRA_POOL=" + id + "\n" + backendEnv + "\n\n" +
      "sudo install -m 600 /dev/stdin /etc/velstra/pool-token   # paste it, then Ctrl-D\n" +
      "sudo systemctl restart velstra-cloud-poolagent";
  // Its own dialog, opened after the form's has closed — the form closes on a
  // successful submit, so filling that one would put a credential into a panel
  // that is about to be removed. The scrim has no `onclick`: a mis-click
  // outside must not be how a once-only token disappears.
  const scrim = el("div", { id: "dialogscrim" });
  const dialog = el("div", { id: "dialog", role: "dialog", "aria-label": "Registration token" });
  document.body.appendChild(scrim);
  document.body.appendChild(dialog);
  fill(dialog,
    el("h2", "Registration token for " + id),
    el("p.prose",
      "Shown once. The platform keeps a hash of it and cannot show it again — " +
      "if it is lost, delete this node and add it back."),
    el("pre.logblock", { id: "agenttoken" }, token),
    el("p.prose", "On the machine, with the token to hand:"),
    el("pre.logblock", line),
    el("p.prose", kind === "node"
      ? "The wizard asks which cell and as what — control plane, hypervisor, pool, " +
        "or several. Whether this machine carries external traffic is not its own " +
        "answer: set it here, on the node, once it has registered."
      : "The agent needs the machine's environment too: which cell it is talking " +
        "to, in /etc/velstra/pool.env. The setup wizard writes it when the pool " +
        "role is answered there; a pool added here is being pointed at a machine " +
        "that already runs one."),
    el("div.formacts",
      btn("Copy the token", {
    id: "copytoken",
    onclick: () => navigator.clipboard && navigator.clipboard.writeText(token),
  }),
      btn("I have written it down", { primary: true, id: "tokendone", onclick: () => closeDialog() })));
}

/// What the form may send: not the id, which is not part of the spec, and not
/// anything the platform derives. A client that echoes a derived value back is
/// a client that can disagree with it — and the disagreement would be about a
/// copy that went stale between the form opening and Create being pressed.
const settable = (coll, values) => {
  const out = { ...values };
  delete out.__id;
  for (const f of coll.fields) if (f.derived) delete out[f.key];
  return out;
};

function openEdit(coll, r) {
  // What the object said when this form opened, as this form's own copy. Read
  // once here rather than again at submit: by then the list controls have
  // edited their arrays and `spec(r)` is the answer being proposed, not the one
  // that arrived.
  const before = arrived(spec(r), coll.fields);
  return openForm({
    coll,
    title: "Edit " + idOf(r),
    values: arrived(spec(r), coll.fields),
    submitLabel: "Save",
    // Answered once, when the object was made. Offering a control here would
    // be offering an edit whose only outcome is a refusal — or, before the API
    // refused it, something worse: changing a volume's pool was accepted and
    // moved no bytes, and the volume quietly stopped converging because one
    // agent had let go and the other would not take it.
    locked: coll.fields.filter((f) => f.atCreation).map((f) => f.key),
    async onSubmit(f) {
      if (coll.id === "pools") {
        const problem = poolRequestError(f.values);
        if (problem) throw new Error(problem);
      }
      // The whole spec, merged over what was read, so a field this console does
      // not know about is not dropped by an edit that never touched it. The
      // clear set is this edit's answer to the other half of that: a field the
      // operator emptied has to be *sent* empty, or the merge quietly puts the
      // old value back while the toast says the change was asked for.
      const merged = {
        ...spec(r),
        ...nest(settable(coll, f.values), cleared(coll, before, f.values)),
      };
      // By its own name: `pathFor` takes one as it is, and an edit built out
      // of the project currently selected addressed the wrong object on the one
      // board that merges the cell's images with a project's.
      await patch(coll, nameOf(r), { spec: merged }, revision(r));
      forgetOptions(coll.id);
      toast("Asked for. The generation moves; watch the observation catch up.");
      const fresh = await get(coll, nameOf(r)).catch(() => null);
      if (fresh) { openSheet(coll, fresh); }
      show(coll.id);
    },
  });
}

// ---- setting a password -----------------------------------------------------

/// Ask for a new password, twice, and put it.
///
/// Deliberately **not** built from the schema form. That form writes `spec`, and
/// a password is not on a spec — it lives in a collection the API never serves,
/// which is the whole reason it cannot leak through a listing. A dialog that
/// went through the same path would be one refactor away from putting it there.
///
/// Two fields rather than one: a password nobody can read back cannot be
/// corrected later, so a typo here is an account its owner cannot sign into and
/// an operator cannot diagnose.
///
/// Changing your **own** password asks for the current one as well, because the
/// API refuses a self-change that does not carry it: a stolen session that could
/// set a new password with no proof of the old one would be a permanent account
/// takeover. An operator resetting *someone else's* is the deliberate exception
/// — the whole point of a reset is that nobody has the old password — so that
/// field is only there when it is your own account.
function openPasswordDialog(user) {
  const own = !!(session.who && session.who.subject === user);
  // No scrim `onclick`: a mis-click outside must not discard a half-typed
  // password. Escape still leaves (handled once, globally, in app.js), and
  // Cancel is right there.
  const scrim = el("div", { id: "dialogscrim" });
  const dialog = el("div", { id: "dialog", role: "dialog", "aria-label": "Set password" });
  const problems = el("p.err.hidden", { role: "alert" });

  const current = el("input", {
    type: "password", id: "currentpassword", autocomplete: "current-password", required: "",
  });
  const first = el("input", {
    type: "password", id: "newpassword", autocomplete: "new-password", required: "",
  });
  const again = el("input", {
    type: "password", id: "newpasswordagain", autocomplete: "new-password", required: "",
  });

  dialog.appendChild(el("h2", "Set password"));
  dialog.appendChild(el("p.prose", own
    ? "Changing your own password ends your other sessions, not this one. Confirm "
      + "the current password to make the change."
    : "For " + user + ". Every session this account holds ends when the password "
      + "changes, which is the point of changing it."));
  dialog.appendChild(el("div", { style: "height:var(--space-6)" }));
  dialog.appendChild(el("div.fields",
    own ? el("div.field", el("label", { for: "currentpassword" }, "Current password"), current) : null,
    el("div.field", el("label", { for: "newpassword" }, "New password"), first),
    el("div.field", el("label", { for: "newpasswordagain" }, "Again"), again)));
  dialog.appendChild(problems);

  const stop = (message) => {
    fill(problems, message);
    problems.classList.remove("hidden");
  };

  const submit = btn("Set password", { primary: true, id: "submitpassword" });
  submit.addEventListener("click", async () => {
    if (own && !current.value) return stop("Enter your current password to confirm the change.");
    if (first.value !== again.value) return stop("The two entries do not match.");
    problems.classList.add("hidden");
    submit.setAttribute("disabled", "");
    try {
      // The current password rides along only for a self-change — that is the
      // one the API demands it for, and the one where the field exists.
      const body = own
        ? { currentPassword: current.value, password: first.value }
        : { password: first.value };
      await request("PUT", "/api/v1/users/" + encodeURIComponent(user) + "/password", { body });
      // Cleared before the dialog closes rather than left for the removal to
      // take with it: the node lives until the next frame either way.
      current.value = ""; first.value = ""; again.value = "";
      closeDialog();
      toast(own ? "Your password was changed." : "Password set for " + user + ".");
    } catch (e) {
      submit.removeAttribute("disabled");
      // The API's own words — a wrong current password, or a length rule that is
      // public anyway. Shown in the dialog rather than swallowed, so the operator
      // learns why and can try again.
      stop(e.message);
    }
  });

  dialog.appendChild(el("div.dialogacts",
    el("span.grow"),
    btn("Cancel", { id: "cancelpassword", onclick: closeDialog }),
    submit));

  document.body.appendChild(scrim);
  document.body.appendChild(dialog);
  (own ? current : first).focus();
}
