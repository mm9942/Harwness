import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import type { Slot, SlotProps } from "./slot";
import { validText } from "./Topics";
import { readWork } from "./WorkList";

// Sources the assistant keeps an eye on. A watch reads only state, title and
// times the owner may already see. Every change is previewed by the host and
// then sent once. Titles and ids are foreign text and only ever rendered as
// text. The selector of a work entry is opaque: it is sent back, never shown.
// A draft lives in this view only.

const events = ["waiting", "completed", "failed", "blocked", "stale", "unreachable", "available"] as const;
type Event = (typeof events)[number];
const watched = ["state", "title"] as const;
type Field = (typeof watched)[number];
const statuses = ["active", "expired", "finished", "access_lost"] as const;
type Status = (typeof statuses)[number];
const freshnesses = ["unverified", "fresh", "stale", "unreachable"] as const;
type Freshness = (typeof freshnesses)[number];
const gapReasons = ["cursor_lost", "cursor_reset", "source_unavailable"] as const;
type GapReason = (typeof gapReasons)[number];
const named = ["session", "project", "job", "goal"] as const;
type Named = (typeof named)[number];
type Kind = Named | "approvals" | "work" | "node";

type Source =
  | { kind: "approvals" | "work" }
  | { kind: "node"; id: string }
  | { kind: Named; id: string; node: string | null };
type Predicate =
  | { kind: "events"; on: Event[] }
  | { kind: "change"; fields: Field[]; poll_seconds: number };
type Row = {
  id: string; revision: string; source: Source; predicate: Predicate; label: string | null; status: Status;
  freshness: Freshness; last_verified_at: string | null; gap: { reason: GapReason; since: string } | null;
  events: number; last_event_at: string | null; expires_at: string | null; max_events: number | null;
};
type Change =
  | { kind: "create"; source: Source; predicate: Predicate; expires_at: string; max_events: number | null }
  | { kind: "remove"; id: string; expected: string };
type Listed = {
  status: "watches"; valid_ms: number; writable: boolean; sharing: string; rows: Row[]; next: string | null;
  /** Null means that the host does not know it. */
  total: number | null;
};
type Review = {
  status: "review"; valid_ms: number; sharing: string; change: Change; label: string | null;
  /** Exactly what the bridge sent. The confirmation repeats it unchanged. */
  exact: unknown; review: string; review_until: string;
};
type Answer =
  | Listed
  | Review
  | { status: "created"; row: Row }
  | { status: "removed" | "limit_reached" | "conflict" | "protected" | "uncertain" | "unavailable" };

const SCOPE_BYTES = 192;
const DAYS = [1, 7, 30, 90];
const INTERVALS = [60, 300, 3_600, 86_400];
const MIN_INTERVAL = 60;

const de = {
  tab: "Beobachtungen",
  show: "Beobachtungen anzeigen",
  reload: "Neu laden",
  list: "Zur Liste",
  back: "Zurück",
  next: "Nächste Seite",
  loading: "Wird geladen …",
  saving: "Wird gespeichert …",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  expired: "Der Stand ist nicht mehr aktuell. Lade ihn neu.",
  explained: "Eine Beobachtung liest nur Zustand, Titel und Zeiten, die du bereits sehen darfst. Sie liest keine "
    + "Unterhaltung, sendet nichts an die Quelle und kann nichts freigeben.",
  readOnly: "Dieses Gerät darf die Beobachtungen nur lesen.",
  pending: "Kläre zuerst die offene Nachricht im Chat.",
  empty: "Keine Beobachtungen vorhanden.",
  create: "Neue Beobachtung",
  remove: "Diese Beobachtung beenden",
  accessLost: "Du hast keinen Zugriff mehr auf diese Quelle. Die Beobachtung wurde angehalten.",
  neverChecked: "Noch nie geprüft",
  gapFollows: "Ereignisse seitdem können fehlen.",
  source: "Was soll beobachtet werden?",
  id: "Kennung",
  node: "Kennung des Knotens (leer für den Koordinator)",
  idRule: "Diese Kennung ist ungültig. Übernimm sie ohne Leerzeichen am Anfang oder Ende.",
  choose: "Eintrag auswählen",
  chosen: "Ausgewählt",
  untitled: "Ohne Titel",
  noWork: "Keine Einträge zur Auswahl.",
  workFailed: "Die Aktivitätsliste kann gerade nicht gelesen werden.",
  report: "Was soll gemeldet werden?",
  someEvents: "Bestimmte Ereignisse",
  anyChange: "Jede Änderung, regelmäßig geprüft",
  interval: "Prüfen alle",
  end: "Spätestens beenden nach",
  once: "Einmal melden, dann beenden",
  endless: "Kein Ende. Sie läuft, bis du sie beendest.",
  incomplete: "Vervollständige die Quelle und wähle mindestens ein Ereignis.",
  preview: "Prüfen",
  createTitle: "Diese Beobachtung anlegen?",
  removeTitle: "Diese Beobachtung beenden?",
  confirm: "Bestätigen",
  draftExpired: "Deine Angaben sind noch da. Lade die Liste neu, bevor du fortfährst.",
  discardQuestion: "Ungespeicherte Angaben verwerfen?",
  discard: "Verwerfen",
};

const outcomes = {
  created: "Die Beobachtung wurde angelegt.",
  removed: "Die Beobachtung wurde beendet.",
  limit_reached: "Höchstens 32 Beobachtungen sind möglich. Beende zuerst eine.",
  conflict: "Die Beobachtung oder ihre Freigabe hat sich inzwischen geändert. Es wurde nichts geändert. "
    + "Lade die Liste neu.",
  protected: "Das ist für dieses Gerät nicht erlaubt. Es wurde nichts geändert.",
  uncertain: "Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.",
  unavailable: "Diese Ansicht ist auf dem Server nicht freigegeben oder wird nicht unterstützt.",
};
const kindNames: Record<Kind, string> = {
  approvals: "Offene Freigaben dieses Assistenten", work: "Eintrag aus der Aktivitätsliste", session: "Sitzung",
  project: "Projekt", job: "Hintergrundauftrag", goal: "Ziel", node: "Knoten",
};
const eventNames: Record<Event, string> = {
  waiting: "wartet auf Eingabe oder Freigabe", completed: "abgeschlossen", failed: "fehlgeschlagen",
  blocked: "blockiert", stale: "nicht mehr aktuell", unreachable: "nicht erreichbar", available: "wieder erreichbar",
};
const fieldNames: Record<Field, string> = { state: "Zustand", title: "Titel" };
const statusNames: Record<Status, string> = {
  active: "aktiv", expired: "abgelaufen", finished: "beendet", access_lost: "angehalten",
};
const freshnessNames: Record<Freshness, string> = {
  unverified: "noch nicht geprüft", fresh: "aktuell", stale: "veraltet", unreachable: "Quelle nicht erreichbar",
};
const gapNames: Record<GapReason, string> = {
  cursor_lost: "Position verloren", cursor_reset: "Position zurückgesetzt",
  source_unavailable: "Quelle nicht verfügbar",
};
const intervalNames: Record<number, string> = {
  60: "60 Sekunden", 300: "5 Minuten", 3_600: "60 Minuten", 86_400: "24 Stunden",
};
/** Only these entries of the activity list can be watched. */
const workNames: Record<string, string> = { cycle: "Arbeitszyklus", job: "Hintergrundauftrag" };

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function filled(value: unknown): string {
  check(typeof value === "string" && value.trim() !== "");
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, max: number): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= max);
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
// The host sends a revision as text, because JavaScript would round it.
function digits(value: unknown): string {
  const found = filled(value);
  check(/^[1-9]\d{0,19}$/.test(found));
  return found;
}
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
function one<T extends string>(known: readonly T[], value: unknown): T {
  const found = known.find(item => item === value);
  check(found !== undefined);
  return found;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function rows<T>(value: unknown, limit: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= limit);
  return value.map(read);
}

function readSource(value: unknown): Source {
  const source = fields(value);
  switch (source.kind) {
    case "approvals":
    case "work":
      return { kind: source.kind };
    case "node": return { kind: "node", id: filled(source.node) };
    default: {
      const kind = one(named, source.kind);
      // The wire form leaves out the node of the coordinator.
      return { kind, id: filled(source[kind]), node: maybe(source.node ?? null, filled) };
    }
  }
}

/** A rule that does not fit its source is unreadable. */
function readPredicate(value: unknown, kind: Kind): Predicate {
  const predicate = fields(value);
  if (predicate.kind === "events") {
    const on = rows(predicate.on, events.length, item => one(events, item));
    check(on.length > 0 && new Set(on).size === on.length && on.every(event => eventsOf(kind).includes(event)));
    return { kind: "events", on };
  }
  check(predicate.kind === "change" && comparable(kind));
  const found = rows(predicate.fields, watched.length, item => one(watched, item));
  check(found.length > 0 && new Set(found).size === found.length);
  const poll_seconds = count(predicate.poll_seconds, 86_400);
  check(poll_seconds >= MIN_INTERVAL);
  return { kind: "change", fields: found, poll_seconds };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const source = readSource(row.source);
  return {
    id: filled(row.id), revision: digits(row.revision), source,
    predicate: readPredicate(row.predicate, source.kind), label: maybe(row.label, filled),
    status: one(statuses, row.status), freshness: one(freshnesses, row.freshness),
    last_verified_at: maybe(row.last_verified_at, date),
    gap: maybe(row.gap, item => {
      const gap = fields(item);
      return { reason: one(gapReasons, gap.reason), since: date(gap.since) };
    }),
    events: count(row.events, 4_294_967_295), last_event_at: maybe(row.last_event_at, date),
    expires_at: maybe(row.expires_at, date), max_events: maybe(row.max_events, item => count(item, 65_535)),
  };
}

function readChange(value: unknown): Change {
  const change = fields(value);
  if (change.kind === "remove") {
    return { kind: "remove", id: filled(change.id), expected: digits(change.expected) };
  }
  check(change.kind === "create");
  filled(change.id);
  const source = readSource(change.source);
  return {
    kind: "create", source, predicate: readPredicate(change.predicate, source.kind),
    expires_at: date(change.expires_at), max_events: maybe(change.max_events, item => count(item, 65_535)),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readWatches(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "removed":
      case "limit_reached":
      case "conflict":
      case "protected":
      case "uncertain":
      case "unavailable":
        return { status: answer.status };
      case "created": return { status: "created", row: readRow(answer.row) };
      case "watches": {
        const list = rows(answer.rows, 16, readRow);
        check(new Set(list.map(row => row.id)).size === list.length);
        return {
          status: "watches", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), rows: list, next: maybe(answer.next, filled),
          total: maybe(answer.total, item => count(item, 32)),
        };
      }
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), sharing: digits(answer.sharing),
        change: readChange(answer.change), label: maybe(answer.label, filled), exact: answer.change,
        review: token(answer.review), review_until: date(answer.review_until),
      };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

type Picked = { work: string; title: string | undefined };
type Draft = {
  kind: Kind; id: string; node: string; work: Picked | null; on: Event[]; polling: boolean; fields: Field[];
  poll_seconds: number; days: number; once: boolean;
};

/** What the host accepts for this source. */
function eventsOf(kind: Kind): Event[] {
  if (kind === "approvals") return ["waiting"];
  if (kind === "node") return ["unreachable", "available"];
  return events.filter(event => event !== "available");
}

/** Only these sources have a state to compare. */
function comparable(kind: Kind): boolean {
  return kind !== "approvals" && kind !== "node";
}

/** The host reads a title only from a session or project. */
function fieldsOf(kind: Kind): Field[] {
  return watched.filter(field => field === "state" || kind === "session" || kind === "project");
}

/** Another source also has other events and another kind of id. */
export function startWatch(kind: Kind, draft?: Draft): Draft {
  return {
    kind, id: "", node: "", work: null, on: comparable(kind) ? ["waiting", "completed", "failed"] : eventsOf(kind),
    polling: false, fields: ["state"], poll_seconds: draft?.poll_seconds ?? 300, days: draft?.days ?? 7,
    once: draft?.once ?? true,
  };
}

function scope(id: string): boolean {
  return validText(id, SCOPE_BYTES, false) && id === id.trim();
}

function validId(kind: Kind, id: string): boolean {
  if (kind === "job") return /^[A-Za-z0-9_-]{1,128}$/.test(id);
  if (kind === "goal") return /^[A-Za-z0-9][A-Za-z0-9_-]{0,79}$/.test(id);
  return scope(id);
}

function sourceOf({ kind, id, node, work }: Draft): Fields | undefined {
  if (kind === "approvals") return { kind };
  if (kind === "work") return work ? { kind, work: work.work } : undefined;
  if (!validId(kind, id)) return undefined;
  if (kind === "node") return { kind, node: id };
  if (node !== "" && !scope(node)) return undefined;
  return { kind, [kind]: id, ...(node === "" ? {} : { node }) };
}

/** The new watch, or undefined while an entry is missing or not valid. */
export function wantedWatch(draft: Draft): Fields | undefined {
  const source = sourceOf(draft);
  const polling = draft.polling && comparable(draft.kind);
  const on = eventsOf(draft.kind).filter(event => draft.on.includes(event));
  const changed = fieldsOf(draft.kind).filter(field => draft.fields.includes(field));
  if (!source || (polling ? changed : on).length === 0) return undefined;
  return {
    kind: "create", source,
    predicate: polling ? { kind: "change", fields: changed, poll_seconds: draft.poll_seconds } : { kind: "events", on },
    days: draft.days, max_events: draft.once ? 1 : null,
  };
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function SourceWords({ source }: { source: Source }) {
  return <>
    {kindNames[source.kind]}
    {"id" in source && <>: <bdi>{source.id}</bdi></>}
    {"node" in source && source.node !== null && <>, Knoten <bdi>{source.node}</bdi></>}
  </>;
}

function intervalText(seconds: number): string {
  return intervalNames[seconds] ?? `${seconds} Sekunden`;
}

function reportText(predicate: Predicate): string {
  return predicate.kind === "events" ? predicate.on.map(event => eventNames[event]).join(", ")
    : `Änderung von: ${predicate.fields.map(field => fieldNames[field]).join(", ")}. `
      + `Prüfung alle ${intervalText(predicate.poll_seconds)}.`;
}

function EndFacts({ expires_at, max_events }: { expires_at: string | null; max_events: number | null }) {
  return <>
    {expires_at === null && max_events === null && <div><dt>Ende</dt><dd>{de.endless}</dd></div>}
    {expires_at !== null && <div><dt>Endet</dt><dd><Time value={expires_at} /></dd></div>}
    {max_events !== null && <div><dt>Umfang</dt><dd>
      {max_events === 1 ? de.once : `Endet nach ${max_events} Ereignissen`}
    </dd></div>}
  </>;
}

function RowView({ row }: { row: Row }) {
  return <>
    <h3>{row.label === null ? <SourceWords source={row.source} /> : <bdi>{row.label}</bdi>}</h3>
    {row.status === "access_lost" && <p>{de.accessLost}</p>}
    {row.gap && <p>{gapNames[row.gap.reason]} seit <Time value={row.gap.since} />. {de.gapFollows}</p>}
    <dl className="assistant-facts">
      {row.label !== null && <div><dt>Quelle</dt><dd><SourceWords source={row.source} /></dd></div>}
      <div><dt>Meldet</dt><dd>{reportText(row.predicate)}</dd></div>
      <div><dt>Zustand</dt><dd>{statusNames[row.status]}</dd></div>
      <div><dt>Daten</dt><dd>{freshnessNames[row.freshness]}</dd></div>
      <div><dt>Letzte Prüfung</dt><dd>
        {row.last_verified_at === null ? de.neverChecked : <Time value={row.last_verified_at} />}
      </dd></div>
      <div><dt>Gemeldete Ereignisse</dt><dd>{row.events}</dd></div>
      {row.last_event_at !== null && <div><dt>Letztes Ereignis</dt><dd><Time value={row.last_event_at} /></dd></div>}
      <EndFacts expires_at={row.expires_at} max_events={row.max_events} />
    </dl>
  </>;
}

/** The whole change in words. Undefined if an ended watch is not the one of
 * the last list: then nobody can judge it and it is not offered. */
function describe({ change, label }: Review, listed: Listed | undefined): ReactNode | undefined {
  if (change.kind === "remove") {
    const row = listed?.rows.find(item => item.id === change.id && item.revision === change.expected);
    // The title may have changed or the access may be lost since the list.
    return row && <RowView row={{ ...row, label }} />;
  }
  return <>
    {label !== null && <h3><bdi>{label}</bdi></h3>}
    <dl className="assistant-facts">
      <div><dt>Quelle</dt><dd><SourceWords source={change.source} /></dd></div>
      <div><dt>Meldet</dt><dd>{reportText(change.predicate)}</dd></div>
      <EndFacts expires_at={change.expires_at} max_events={change.max_events} />
    </dl>
  </>;
}

function toggled<T>(list: T[], item: T, on: boolean): T[] {
  return on ? [...list, item] : list.filter(other => other !== item);
}

function IdField({ label, value, valid, onValue }: {
  label: string; value: string; valid: boolean; onValue: (value: string) => void;
}) {
  return <>
    <label>{label}
      <input value={value} autoComplete="off" spellCheck={false} onChange={event => onValue(event.target.value)} />
    </label>
    {!valid && value !== "" && <p role="status">{de.idRule}</p>}
  </>;
}

/** Entries of the activity list. Only an answer to the question of this view
 * counts: an earlier one may be old. */
function WorkPicker({ picked, state, wait, run, onPick }: {
  picked: Picked | null; state: SlotProps["state"]; wait: boolean; run: SlotProps["run"];
  onPick: (picked: Picked) => void;
}) {
  const data = state.domains?.work_list;
  const [asked, setAsked] = useState<{ before: unknown }>();
  const [expired, setExpired] = useState<unknown>();
  const mine = !!asked && data !== undefined && data !== asked.before;
  const work = useMemo(() => mine ? readWork(data) : undefined, [mine, data]);
  const valid = work?.status === "ready" ? work.valid_ms : undefined;
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid);
    return () => window.clearTimeout(timer);
  }, [valid, data]);
  const read = (after: string | null) => {
    setAsked({ before: data });
    void run({ action: "domain", domain: "work_list", operation: { op: "page", ...(after === null ? {} : { after }) } });
  };
  const page = mine && data !== expired && work?.status === "ready" && work.result.kind === "page"
    ? work.result : undefined;
  const entries = page?.rows.filter(row => Object.hasOwn(workNames, row.kind)) ?? [];
  return <>
    {picked && <p>{de.chosen}: <bdi>{picked.title ?? de.untitled}</bdi></p>}
    <button type="button" disabled={wait} onClick={() => read(null)}>{de.choose}</button>
    {mine && !page && data !== expired && <p role="status">{de.workFailed}</p>}
    {page && <fieldset>
      <legend>{de.choose}</legend>
      {entries.length === 0 && <p>{de.noWork}</p>}
      {entries.map(row => <label key={row.work} className="assistant-recovery">
        <input type="radio" name="watch-work" checked={picked?.work === row.work}
          onChange={() => onPick({ work: row.work, title: row.title })} />
        {`${workNames[row.kind]}: `}
        <bdi>{row.title ?? de.untitled}</bdi> · <Time value={row.updated_at} />
      </label>)}
      {page.next !== null && <button type="button" disabled={wait} onClick={() => read(page.next)}>{de.next}</button>}
    </fieldset>}
  </>;
}

function WatchEditor({ draft, sources, ready, picker, onDraft, onPreview }: {
  draft: Draft; sources: Kind[]; ready: boolean; picker: ReactNode; onDraft: (draft: Draft) => void;
  onPreview: (change: Fields) => void;
}) {
  const { kind } = draft;
  const wanted = wantedWatch(draft);
  const change = (part: Partial<Draft>) => onDraft({ ...draft, ...part });
  const possible = eventsOf(kind);
  return <>
    <label>{de.source}
      <select value={kind} onChange={event => {
        const next = sources.find(item => item === event.target.value);
        if (next) onDraft(startWatch(next, draft));
      }}>
        {sources.map(item => <option key={item} value={item}>{kindNames[item]}</option>)}
      </select>
    </label>
    {kind === "work" && picker}
    {kind !== "work" && kind !== "approvals" && <>
      <IdField label={de.id} value={draft.id} valid={validId(kind, draft.id)} onValue={id => change({ id })} />
      {kind !== "node" && <IdField label={de.node} value={draft.node} valid={scope(draft.node)}
        onValue={node => change({ node })} />}
    </>}
    <fieldset>
      <legend>{de.report}</legend>
      {comparable(kind) && [false, true].map(polling => <label key={String(polling)} className="assistant-recovery">
        <input type="radio" name="watch-report" checked={draft.polling === polling} onChange={() => change({ polling })} />
        {polling ? de.anyChange : de.someEvents}
      </label>)}
      {comparable(kind) && draft.polling ? <>
        {fieldsOf(kind).map(field => <label key={field} className="assistant-recovery">
          <input type="checkbox" checked={draft.fields.includes(field)}
            onChange={event => change({ fields: toggled(draft.fields, field, event.target.checked) })} />
          {fieldNames[field]}
        </label>)}
        <label>{de.interval}
          <select value={draft.poll_seconds} onChange={event => change({ poll_seconds: Number(event.target.value) })}>
            {INTERVALS.map(seconds => <option key={seconds} value={seconds}>{intervalText(seconds)}</option>)}
          </select>
        </label>
      </> : possible.map(item => <label key={item} className="assistant-recovery">
        {/* The approvals have only this one event. */}
        <input type="checkbox" checked={draft.on.includes(item)} disabled={possible.length === 1}
          onChange={event => change({ on: toggled(draft.on, item, event.target.checked) })} />
        {eventNames[item]}
      </label>)}
    </fieldset>
    <label>{de.end}
      <select value={draft.days} onChange={event => change({ days: Number(event.target.value) })}>
        {DAYS.map(days => <option key={days} value={days}>{days === 1 ? "1 Tag" : `${days} Tagen`}</option>)}
      </select>
    </label>
    <label className="assistant-recovery">
      <input type="checkbox" checked={draft.once} onChange={event => change({ once: event.target.checked })} />
      {de.once}
    </label>
    <p>{de.explained}</p>
    {!wanted && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={!ready || !wanted}
      onClick={() => { if (wanted) onPreview(wanted); }}>{de.preview}</button>
  </>;
}

function changed(draft: Draft): boolean {
  return JSON.stringify(draft) !== JSON.stringify(startWatch("approvals"));
}

function WatchesView({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.watches;
  const answer = useMemo(() => readWatches(data), [data]);
  // Each belongs to exactly one answer and ends with it.
  const [expired, setExpired] = useState<unknown>();
  const [spent, setSpent] = useState<unknown>();
  // The list behind the preview of an end.
  const [listed, setListed] = useState<Listed>();
  const [draft, setDraft] = useState<Draft>();
  const [leaving, setLeaving] = useState(false);
  if (answer?.status === "watches" && listed !== answer) setListed(answer);
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid);
    return () => window.clearTimeout(timer);
  }, [valid, data]);

  const wait = busy || session.pending;
  const fresh = data !== undefined && data !== expired;
  const send = (operation: Fields) => {
    void run({ action: "domain", domain: "watches", operation });
  };
  const toList = (label: string) => <button disabled={wait}
    onClick={() => send({ op: "page", sharing: null, after: null })}>{label}</button>;

  const shown = (content: ReactNode) => <section className="assistant-details">
    <h2>{de.tab}</h2>
    {session.pending && <p role="status">{de.pending}</p>}
    {content}
  </section>;
  const notice = (text: string) => shown(<>
    <p role="status">{text}</p>
    <div className="assistant-bar">{toList(de.list)}</div>
  </>);

  if (leaving) return shown(<div role="group" aria-label={de.discardQuestion}>
    <p>{de.discardQuestion}</p>
    <div className="assistant-bar">
      <button onClick={() => {
        setLeaving(false);
        setDraft(undefined);
      }}>{de.discard}</button>
      <button onClick={() => setLeaving(false)}>{de.back}</button>
    </div>
  </div>);

  // The entries wait here while their list expired or was lost.
  const open = fresh && answer?.status === "watches" && answer.writable ? answer : undefined;
  if (draft && data !== spent && (open || !fresh || !answer)) {
    const sources = (["approvals", "work", ...named, "node"] as const)
      .filter(kind => kind !== "work" || session.domains?.includes("work_list"));
    return shown(<>
      {!open && <>
        <p role="status">{de.draftExpired}</p>
        {toList(de.reload)}
      </>}
      <WatchEditor draft={draft} sources={sources} ready={!!open && !wait} onDraft={setDraft}
        picker={<WorkPicker picked={draft.work} state={state} wait={wait} run={run}
          onPick={work => setDraft({ ...draft, work })} />}
        onPreview={change => { if (open) send({ op: "preview", sharing: open.sharing, change }); }} />
      <button onClick={() => changed(draft) ? setLeaving(true) : setDraft(undefined)}>{de.back}</button>
    </>);
  }

  if (data === undefined) return shown(busy ? <p role="status">{de.loading}</p> : toList(de.show));
  if (!answer) return notice(de.unreadable);
  // A confirmation is sent once. Whatever happened to its answer, only a new
  // read may follow.
  if (data === spent) return busy ? shown(<p role="status">{de.saving}</p>) : notice(outcomes.uncertain);
  if (answer.status === "created") return shown(<>
    <p role="status">{outcomes.created}</p>
    <RowView row={answer.row} />
    <div className="assistant-bar">{toList(de.list)}</div>
  </>);
  if (answer.status !== "watches" && answer.status !== "review") return notice(outcomes[answer.status]);
  if (!fresh) return notice(de.expired);

  if (answer.status === "review") {
    const words = describe(answer, listed);
    const { sharing, exact, review, review_until } = answer;
    if (words === undefined) return notice(de.unreadable);
    const title = answer.change.kind === "create" ? de.createTitle : de.removeTitle;
    return shown(<div role="group" aria-label={title}>
      <h3>{title}</h3>
      {words}
      <p>{de.explained}</p>
      <div className="assistant-bar">
        <button className="primary" disabled={wait} onClick={() => {
          setSpent(data);
          // A watch that may already exist is not offered for creation again.
          setDraft(undefined);
          send({ op: "apply", sharing, change: exact, review, review_until });
        }}>{de.confirm}</button>
        {toList(de.back)}
      </div>
    </div>);
  }

  return shown(<>
    <p>{de.explained}{!answer.writable && ` ${de.readOnly}`}</p>
    {answer.total !== null && <p>Insgesamt: {answer.total}</p>}
    {answer.rows.length === 0 && <p>{de.empty}</p>}
    {answer.rows.map(row => <article key={row.id}>
      <RowView row={row} />
      {answer.writable && <button disabled={wait} onClick={() => send({
        op: "preview", sharing: answer.sharing, change: { kind: "remove", id: row.id, expected: row.revision },
      })}>{de.remove}</button>}
    </article>)}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => send({
        op: "page", sharing: answer.sharing, after: answer.next,
      })}>{de.next}</button>}
      {answer.writable && <button disabled={wait}
        onClick={() => setDraft(startWatch("approvals"))}>{de.create}</button>}
      {toList(de.reload)}
    </div>
  </>);
}

export const watches: Slot = { tab: { label: de.tab, View: WatchesView } };
