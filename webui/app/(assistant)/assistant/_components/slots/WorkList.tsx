import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Jobs of the assistant and their state. Titles, summaries, evidence labels and
// party names are foreign text and only ever rendered as text. `work` and
// `next` are opaque selectors of the host: never parse, show or store them.

type Filter = "running" | "waiting" | "finished";
type Row = {
  work: string; kind: string; title?: string; state: string; revision: string;
  started_at?: string; updated_at: string; due_at?: string; attempt?: number;
  cause?: string; waiting?: string; evidence_count?: number;
};
type Party =
  | { kind: "device"; label?: string }
  | { kind: "assistant"; instance?: string; name?: string; node?: string }
  | { kind: "unsupported" };
type Usage = { tokens?: string; cost_micro_usd?: string; wall_seconds?: string; web_requests?: number };
type Open =
  | { kind: "session"; node: string; session: string }
  | { kind: "job"; node: string; job: string }
  | { kind: "unsupported" };
type Detail = {
  row: Row;
  history: { state: string; at: string; attempt?: number }[];
  summary?: string;
  plan?: { target: string; id: string; title?: string };
  evidence: { label: string; digest?: string; recorded_at?: string }[];
  result?: { digest: string; revision: string; requires_owner_acceptance: boolean };
  open?: Open;
  attribution?: {
    executor?: Party; initiator?: Party; purpose?: string; budget?: Usage; usage?: Usage; parent_work?: string;
  };
  gaps: string[];
};
type Page = { kind: "page"; state: Filter | null; older: boolean; rows: Row[]; next: string | null; gaps: string[] };
type Ready = {
  status: "ready"; checked_at: string; valid_ms: number;
  presence: { state: string; since?: string; reason?: string };
  result: Page | { kind: "detail"; detail: Detail };
};
type Work = Ready | { status: "denied" | "unsupported" | "offline" | "busy" };

const unsupported = "Nicht unterstützt";
const unrecorded = "Nicht erfasst";
const unreadable = "Die Antwort konnte nicht gelesen werden.";

const filters: [Filter | null, string][] = [
  [null, "Alle"], ["running", "Läuft"], ["waiting", "Wartet"], ["finished", "Abgeschlossen"],
];
const kinds: Record<string, string> = {
  wake: "Geplanter Lauf", cycle: "Arbeitszyklus", job: "Hintergrundauftrag", goal: "Ziel",
  request: "Anfrage", contribution: "Beitrag", peer_work: "Arbeit mit einer anderen UIA",
};
const states: Record<string, string> = {
  scheduled: "Geplant", pending: "Vorgemerkt", ready: "Bereit", running: "Läuft",
  outcome_unknown: "Ergebnis offen", blocked: "Blockiert", completed: "Abgeschlossen",
  failed: "Fehlgeschlagen", timed_out: "Zeitlimit erreicht", cancelled: "Abgebrochen", skipped: "Ausgelassen",
};
const causes: Record<string, string> = {
  owner: "Eigentümer", message: "Nachricht", schedule: "Zeitplan", watch: "Beobachtung",
  assistant: "Assistent", peer: "Andere UIA",
};
const purposes: Record<string, string> = {
  analysis: "Analyse", review: "Prüfung", verify_artifact: "Prüfsumme prüfen", text_review: "Textprüfung",
};
const waits: Record<string, string> = {
  question: "Antwort auf eine Frage", approval: "Freigabe", budget: "Budget",
  owner_budget: "Budget des Eigentümers", capacity: "Freie Kapazität", paused: "Ende der Pause",
  not_due: "Fälligkeit",
};
const gapTexts: Record<string, string> = {
  scan_limit: "Nicht alle Einträge wurden geprüft.",
  schedules_unreadable: "Zeitpläne konnten nicht gelesen werden.",
  jobs_unreadable: "Hintergrundaufträge konnten nicht gelesen werden.",
  peers_unreadable: "Arbeit mit anderen UIAs konnte nicht gelesen werden.",
  history_incomplete: "Der Verlauf ist unvollständig.",
};
const presences: Record<string, string> = {
  idle: "Bereit", scheduled: "Geplant", observing: "Beobachtet", reasoning: "Denkt nach",
  waiting_for_approval: "Wartet auf Freigabe", delegated: "Arbeit übergeben", blocked: "Blockiert",
  paused: "Pausiert", degraded: "Eingeschränkt",
};
const reasons: Record<string, string> = {
  work: "Laufende Arbeit", schedule: "Zeitplan", question: "Offene Frage", instance_paused: "UIA pausiert",
  work_paused: "Neue Arbeit pausiert", policy_paused: "Durch Richtlinie pausiert",
  budget_used: "Budget aufgebraucht", route_unavailable: "Modellzugang nicht verfügbar",
  records_unreadable: "Aufzeichnungen nicht lesbar",
};
const failures = {
  denied: "Für dieses Gerät ist diese Aktivität nicht freigegeben oder nicht mehr vorhanden.",
  unsupported: "Der Dienst unterstützt die Aktivitätsliste nicht.",
  offline: "Die Aktivität ist gerade nicht erreichbar.",
  busy: "Der Server bearbeitet noch eine Anfrage.",
};

// An unknown word of a newer host is never shown as a known one.
function word(names: Record<string, string>, value: string): string {
  return Object.hasOwn(names, value) ? names[value]! : unsupported;
}

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function text(value: unknown): string {
  check(typeof value === "string");
  return value;
}
function filled(value: unknown): string {
  const found = text(value);
  check(found !== "");
  return found;
}
function date(value: unknown): string {
  const found = text(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
function count(value: unknown): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0);
  return value;
}
// The host sends large numbers as text, because JavaScript would round them.
function digits(value: unknown): string {
  const found = text(value);
  check(/^(?:0|[1-9]\d{0,19})$/.test(found));
  return found;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function list<T>(value: unknown, limit: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= limit);
  return value.map(item => read(item));
}
// An absent value stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | undefined {
  return value === undefined ? undefined : read(value);
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    work: filled(row.work), kind: text(row.kind), title: maybe(row.title, text), state: text(row.state),
    revision: digits(row.revision), started_at: maybe(row.started_at, date), updated_at: date(row.updated_at),
    due_at: maybe(row.due_at, date), attempt: maybe(row.attempt, count), cause: maybe(row.cause, text),
    waiting: maybe(row.waiting, text), evidence_count: maybe(row.evidence_count, count),
  };
}

function readParty(value: unknown): Party {
  const party = fields(value);
  switch (text(party.kind)) {
    case "device": return { kind: "device", label: maybe(party.label, text) };
    case "assistant": return {
      kind: "assistant", instance: maybe(party.instance, text), name: maybe(party.name, text), node: maybe(party.node, text),
    };
    default: return { kind: "unsupported" };
  }
}

function readUsage(value: unknown): Usage {
  const usage = fields(value);
  return {
    tokens: maybe(usage.tokens, digits), cost_micro_usd: maybe(usage.cost_micro_usd, digits),
    wall_seconds: maybe(usage.wall_seconds, digits), web_requests: maybe(usage.web_requests, count),
  };
}

function readOpen(value: unknown): Open {
  const open = fields(value);
  switch (text(open.kind)) {
    case "session": return { kind: "session", node: filled(open.node), session: filled(open.session) };
    case "job": return { kind: "job", node: filled(open.node), job: filled(open.job) };
    default: return { kind: "unsupported" };
  }
}

function readDetail(value: unknown): Detail {
  const detail = fields(value);
  return {
    row: readRow(detail.row),
    history: list(detail.history, 32, item => {
      const step = fields(item);
      return { state: text(step.state), at: date(step.at), attempt: maybe(step.attempt, count) };
    }),
    summary: maybe(detail.summary, text),
    plan: maybe(detail.plan, item => {
      const plan = fields(item);
      return { target: text(plan.target), id: filled(plan.id), title: maybe(plan.title, text) };
    }),
    evidence: list(detail.evidence, 16, item => {
      const entry = fields(item);
      return { label: text(entry.label), digest: maybe(entry.digest, text), recorded_at: maybe(entry.recorded_at, date) };
    }),
    result: maybe(detail.result, item => {
      const result = fields(item);
      return {
        digest: text(result.digest), revision: digits(result.revision),
        requires_owner_acceptance: flag(result.requires_owner_acceptance),
      };
    }),
    open: maybe(detail.open, readOpen),
    attribution: maybe(detail.attribution, item => {
      const found = fields(item);
      return {
        executor: maybe(found.executor, readParty), initiator: maybe(found.initiator, readParty),
        purpose: maybe(found.purpose, text), budget: maybe(found.budget, readUsage), usage: maybe(found.usage, readUsage),
        parent_work: maybe(found.parent_work, filled),
      };
    }),
    gaps: list(detail.gaps, 16, text),
  };
}

function readResult(value: unknown): Ready["result"] {
  const result = fields(value);
  if (result.kind === "detail") return { kind: "detail", detail: readDetail(result.detail) };
  const { state } = result;
  check(result.kind === "page");
  check(state === null || state === "running" || state === "waiting" || state === "finished");
  const rows = list(result.rows, 20, readRow);
  check(new Set(rows.map(row => row.work)).size === rows.length);
  return {
    kind: "page", state, older: flag(result.older), rows,
    next: result.next === null ? null : filled(result.next), gaps: list(result.gaps, 16, text),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readWork(data: unknown): Work | undefined {
  try {
    const work = fields(data);
    const { status } = work;
    switch (status) {
      case "denied":
      case "unsupported":
      case "offline":
      case "busy":
        return { status };
      case "ready": {
        const presence = fields(work.presence);
        const valid = count(work.valid_ms);
        check(valid <= 90_000);
        return {
          status, checked_at: date(work.checked_at), valid_ms: valid,
          presence: {
            state: text(presence.state), since: maybe(presence.since, date), reason: maybe(presence.reason, text),
          },
          result: readResult(work.result),
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

// The header is always mounted and sees each answer first. A view opened later
// must not restart the clock of that answer.
const seen = new WeakMap<object, number>();

function remaining(data: unknown, work: Work | undefined): number {
  if (work?.status !== "ready" || typeof data !== "object" || data === null) return 0;
  const now = performance.now();
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return work.valid_ms - (now - since);
}

function useWork(data: unknown): { work: Work | undefined; fresh: boolean } {
  const work = useMemo(() => readWork(data), [data]);
  const [expired, setExpired] = useState<unknown>();
  const fresh = expired !== data && remaining(data, work) > 0;
  useEffect(() => {
    if (work?.status !== "ready") return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, work)));
    return () => window.clearTimeout(timer);
  }, [data, work]);
  return { work, fresh };
}

function answer(state: SlotProps["state"]): unknown {
  return state.domains?.work_list;
}

function readPage(run: SlotProps["run"], state: Filter | null, after?: string) {
  void run({
    action: "domain", domain: "work_list",
    operation: { op: "page", ...(state ? { state } : {}), ...(after ? { after } : {}) },
  });
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" })}</time>;
}

function Presence({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const data = answer(state);
  const { work, fresh } = useWork(data);
  const asked = useRef(false);
  // Every read of this kind closes these views, here and in the bridge.
  const open = !!(state.notebook || state.management || state.setup || state.incidents);
  const wait = busy || session.pending || open || data !== undefined
    || !!(state.settings || state.lifecycle || state.cycle);
  useEffect(() => {
    if (asked.current || wait) return;
    asked.current = true;
    readPage(run, null);
  }, [wait, run]);
  const button = !open && <button disabled={busy} onClick={() => readPage(run, null)}>Aktivität prüfen</button>;
  if (data === undefined) return button || null;
  if (!work) return <><span>{unreadable}</span>{button}</>;
  switch (work.status) {
    case "unsupported": return null;
    case "denied": return <span>Aktivität nicht freigegeben</span>;
    case "offline":
    case "busy": return <><span>Aktivität nicht abrufbar</span>{button}</>;
    case "ready": {
      if (!fresh) return <><span>Aktivität nicht mehr aktuell</span>{button}</>;
      const { state: current, reason, since } = work.presence;
      return <span>
        Aktivität: {word(presences, current)}
        {reason !== undefined && " · " + word(reasons, reason)}
        {since !== undefined && <> · seit <Time value={since} /></>}
      </span>;
    }
  }
}

function Facts({ row }: { row: Row }) {
  const evidence = row.evidence_count === undefined ? "Belege nicht gezählt"
    : row.evidence_count === 0 ? "Keine Belege" : String(row.evidence_count);
  return <>
    <h3>{row.title === undefined ? "Ohne Titel" : <bdi>{row.title}</bdi>}</h3>
    <dl className="assistant-facts">
      <div><dt>Art</dt><dd>{word(kinds, row.kind)}</dd></div>
      <div><dt>Status</dt><dd>{word(states, row.state)}</dd></div>
      {row.due_at !== undefined && <div><dt>Fällig</dt><dd><Time value={row.due_at} /></dd></div>}
      {row.started_at !== undefined && <div><dt>Begonnen</dt><dd><Time value={row.started_at} /></dd></div>}
      <div><dt>Aktualisiert</dt><dd><Time value={row.updated_at} /></dd></div>
      {row.attempt !== undefined && <div><dt>Versuch</dt><dd>{row.attempt}</dd></div>}
      {row.cause !== undefined && <div><dt>Anlass</dt><dd>{word(causes, row.cause)}</dd></div>}
      {row.waiting !== undefined && <div><dt>Wartet auf</dt><dd>{word(waits, row.waiting)}</dd></div>}
      <div><dt>Belege</dt><dd>{evidence}</dd></div>
    </dl>
  </>;
}

function Gaps({ gaps }: { gaps: string[] }) {
  return <>{[...new Set(gaps)].map(gap => <p key={gap} role="note">
    {Object.hasOwn(gapTexts, gap) ? gapTexts[gap] : "Ein Teil der Antwort fehlt."}
  </p>)}</>;
}

function PartyName({ value }: { value?: Party }) {
  if (!value) return <>{unrecorded}</>;
  if (value.kind === "unsupported") return <>{unsupported}</>;
  const names = value.kind === "device" ? [value.label] : [value.name, value.instance, value.node];
  return <>
    {value.kind === "device" ? "Gerät" : "Assistent"}
    {names.map((name, index) => name !== undefined && <span key={index}> · <bdi>{name}</bdi></span>)}
  </>;
}

/** Exact to the last recorded digit. A small price must not read as free. */
function dollars(micro: string): string {
  const padded = micro.padStart(7, "0");
  const fraction = padded.slice(-6).replace(/0+$/, "");
  return padded.slice(0, -6) + (fraction && "," + fraction) + " USD";
}

function UsageFacts({ label, value }: { label: string; value?: Usage }) {
  if (!value) return <div><dt>{label}</dt><dd>{unrecorded}</dd></div>;
  const known = (found: string | undefined) => found ?? "Unbekannt";
  return <>
    <div><dt>{label}: Tokens</dt><dd>{known(value.tokens)}</dd></div>
    <div><dt>{label}: Kosten</dt><dd>{known(value.cost_micro_usd && dollars(value.cost_micro_usd))}</dd></div>
    <div><dt>{label}: Dauer</dt><dd>{known(value.wall_seconds && value.wall_seconds + " s")}</dd></div>
    <div><dt>{label}: Webanfragen</dt><dd>{known(value.web_requests?.toString())}</dd></div>
  </>;
}

// A name only. The target lives on the server of the assistant, while links of
// this page belong to the local one.
function Target({ value }: { value: Open }) {
  switch (value.kind) {
    case "session": return <p>Sitzung <bdi>{value.session}</bdi> auf <bdi>{value.node}</bdi></p>;
    case "job": return <p>Auftrag <bdi>{value.job}</bdi> auf <bdi>{value.node}</bdi></p>;
    case "unsupported": return <p>{unsupported}</p>;
  }
}

/** A word that this page does not know is shown as it is. */
function Purpose({ value }: { value?: string }) {
  if (value === undefined) return <>{unrecorded}</>;
  return Object.hasOwn(purposes, value) ? <>{purposes[value]}</> : <bdi>{value}</bdi>;
}

function DetailView({ value, busy, run }: { value: Detail; busy: boolean; run: SlotProps["run"] }) {
  const { plan, result, attribution } = value;
  const parent = attribution?.parent_work;
  return <article>
    <Facts row={value.row} />
    <Gaps gaps={value.gaps} />
    {value.open && <Target value={value.open} />}
    {plan && <p>{plan.target === "goal" ? "Ziel" : plan.target === "plan" ? "Plan" : unsupported}
      {" · "}<bdi>{plan.title ?? plan.id}</bdi></p>}
    {value.summary !== undefined && <>
      <h4>Zusammenfassung</h4>
      <pre className="assistant-note-body">{value.summary}</pre>
    </>}
    {result && <>
      <h4>Ergebnis</h4>
      <p>Prüfsumme <code>{result.digest}</code> · Revision {result.revision}</p>
      {result.requires_owner_acceptance && <p>Abnahme durch den Eigentümer erforderlich</p>}
    </>}
    {value.history.length > 0 && <>
      <h4>Verlauf</h4>
      <ol>{value.history.map((step, index) => <li key={index}>
        {word(states, step.state)} · <Time value={step.at} />
        {step.attempt !== undefined && " · Versuch " + step.attempt}
      </li>)}</ol>
    </>}
    {value.evidence.length > 0 && <>
      <h4>Belege</h4>
      <ul>{value.evidence.map((entry, index) => <li key={index}>
        <bdi>{entry.label}</bdi>
        {entry.digest !== undefined && <> · <code>{entry.digest}</code></>}
        {entry.recorded_at !== undefined && <> · <Time value={entry.recorded_at} /></>}
      </li>)}</ul>
    </>}
    <h4>Herkunft und Verbrauch</h4>
    {attribution ? <dl className="assistant-facts">
      <div><dt>Ausgeführt von</dt><dd><PartyName value={attribution.executor} /></dd></div>
      <div><dt>Veranlasst von</dt><dd><PartyName value={attribution.initiator} /></dd></div>
      <div><dt>Zweck</dt><dd><Purpose value={attribution.purpose} /></dd></div>
      <UsageFacts label="Budget" value={attribution.budget} />
      <UsageFacts label="Verbrauch" value={attribution.usage} />
    </dl> : <p>{unrecorded}</p>}
    {parent !== undefined && <>
      <p>Teil einer anderen Arbeit</p>
      <button disabled={busy} onClick={() => void run({
        action: "domain", domain: "work_list", operation: { op: "detail", work: parent },
      })}>Übergeordnete Arbeit öffnen</button>
    </>}
  </article>;
}

function PageView({ page, busy, run }: { page: Page; busy: boolean; run: SlotProps["run"] }) {
  return <>
    <Gaps gaps={page.gaps} />
    {page.rows.length === 0 && <p>{page.gaps.length
      ? "Keine Einträge gefunden. Die Liste ist unvollständig." : "Keine Einträge"}</p>}
    {page.rows.map(row => <article key={row.work}>
      <Facts row={row} />
      <button disabled={busy} onClick={() => void run({
        action: "domain", domain: "work_list", operation: { op: "detail", work: row.work },
      })}>Details</button>
    </article>)}
    {page.next !== null && <button disabled={busy}
      onClick={() => readPage(run, page.state, page.next!)}>Ältere anzeigen</button>}
  </>;
}

function pageOf(work: Work | undefined): Page | undefined {
  return work?.status === "ready" && work.result.kind === "page" ? work.result : undefined;
}

function ActivityView({ state, busy, run }: SlotProps): JSX.Element {
  const data = answer(state);
  const { work, fresh } = useWork(data);
  // The last page, kept behind an opened detail with its own clock.
  const [kept, setKept] = useState<unknown>();
  if (kept !== data && pageOf(work)) setKept(data);
  const last = useWork(kept);
  const page = last.fresh ? pageOf(last.work) : undefined;
  const [filter, setFilter] = useState<Filter | null>(() => pageOf(work)?.state ?? null);
  // A detail of an earlier visit to this view does not open again.
  const [closed, setClosed] = useState<unknown>(data);
  const result = work?.status === "ready" ? work.result : undefined;
  const opened = closed !== data && result?.kind === "detail" ? result.detail : undefined;
  const asked = useRef(false);
  useEffect(() => {
    if (asked.current || busy) return;
    asked.current = true;
    if (!page) readPage(run, filter);
  }, [busy, page, filter, run]);

  function choose(next: Filter | null) {
    setFilter(next);
    setClosed(data);
    readPage(run, next);
  }
  const failure = work && work.status !== "ready" ? work.status : undefined;
  const withdrawn = failure === "denied" || failure === "unsupported";
  const listed = !withdrawn && page?.state === filter ? page : undefined;
  const outdated = opened ? !fresh : !failure && !listed && !busy && kept !== undefined && !last.fresh;
  return <section className="assistant-details">
    <h2>Aktivität</h2>
    <div className="assistant-bar">
      {filters.map(([value, label]) => <button key={label} disabled={busy} aria-pressed={filter === value}
        onClick={() => choose(value)}>{label}</button>)}
      <button disabled={busy} onClick={() => choose(filter)}>Aktualisieren</button>
    </div>
    {data !== undefined && !work && <p role="alert">{unreadable}</p>}
    {failure && <p role="status">{failures[failure]}</p>}
    {outdated && <p role="status">Der Stand ist nicht mehr aktuell. Rufe ihn erneut ab.</p>}
    {opened ? <>
      <button disabled={busy} onClick={() => {
        if (listed) setClosed(data);
        else choose(filter);
      }}>Zurück</button>
      {fresh && <DetailView value={opened} busy={busy} run={run} />}
    </> : listed && <PageView page={listed} busy={busy} run={run} />}
  </section>;
}

export const workList: Slot = { header: Presence, tab: { label: "Aktivität", View: ActivityView } };
