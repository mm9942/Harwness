import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Rules for the background work. A stop applies at once. All other changes are
// collected in a draft on this page, previewed together and confirmed once on
// the enrolled device. A change without an answer is never sent again. The
// draft lives only here and nowhere in the browser storage.

// Null adds no restriction and an empty list allows nothing.
type Rows = string[] | null;
const limitKeys = [
  "model_calls", "tokens", "cost_micro_usd", "wall_seconds", "web_requests", "wakes", "concurrent",
] as const;
type LimitKey = (typeof limitKeys)[number];
// Decimal text, because JavaScript would round it. Null is no own limit.
type Limits = Record<LimitKey, string | null>;
const listKeys = ["topics", "sources", "projects", "sessions"] as const;
type ListKey = (typeof listKeys)[number];
type Settings = Record<ListKey, Rows> & {
  background: string; memory_capture: boolean; research: string; budget: Limits;
  research_days: number | null; notice_days: number | null; quiet_notices: string[];
};
export type Draft = { base: Settings; wanted: Settings };
// Null is no limit in the first and unknown in the last three members.
type Usage = {
  resource: string; limit: string | null; limit_source: string | null; used: string | null;
  reserved: string | null; remaining: string | null;
};
type View = {
  status: "view"; valid_ms: number; writable: boolean; instance: string; sharing: string; expected: string | null;
  state: string; paused: boolean; work_paused: boolean | null; settings: Settings | null; memory_days: number | null;
  background: string; background_source: string | null; usage: Usage[]; time_zone: string | null;
  resets_at: string | null;
};
// The bridge gets this back unchanged.
type Confirm = { raw: Record<string, unknown>; handle: string };
type Review = {
  status: "review"; valid_ms: number; lines: string[]; step_up_text: string | null; confirm: Confirm;
};
const plain = [
  "paused", "already_paused", "applied", "unchanged", "invalid", "conflict", "protected", "expired", "too_large",
  "uncertain", "not_released", "unavailable",
] as const;
type Plain = (typeof plain)[number];
type Answer = View | Review | { status: Plain };

const unsupported = "Nicht unterstützt";
const unknown = "nicht bekannt";
const U64 = BigInt("18446744073709551615");

const modes: Record<string, string> = {
  off: "Aus", observe: "Nur Prüfungen und Gesprächsanstöße", approved_work: "Auch freigegebene Aufträge",
};
const researches: Record<string, string> = { suggest_only: "Nur vorschlagen", authorized: "Erlaubt" };
const sources: Record<string, string> = {
  policy: "diese Regeln", built_in: "feste Obergrenze", grant: "Freigabe des Eigentümers",
  owner_pool: "gemeinsames Budget des Eigentümers",
};
const resources: Record<LimitKey, { label: string; max: bigint }> = {
  model_calls: { label: "Modellaufrufe pro Tag", max: BigInt(4_294_967_295) },
  tokens: { label: "Token pro Tag", max: U64 },
  cost_micro_usd: { label: "Kosten pro Tag in US-Dollar", max: U64 },
  wall_seconds: { label: "Laufzeit pro Tag in Sekunden", max: U64 },
  web_requests: { label: "Webabrufe pro Tag", max: BigInt(4_294_967_295) },
  wakes: { label: "Automatische Starts pro Tag", max: BigInt(4_294_967_295) },
  concurrent: { label: "Gleichzeitige Arbeiten", max: BigInt(65_535) },
};
const lists: Record<ListKey, { label: string; entry: string; rows: number; bytes: number }> = {
  topics: { label: "Themen", entry: "Thema", rows: 32, bytes: 64 },
  sources: { label: "Webquellen", entry: "Genauer Rechnername", rows: 32, bytes: 253 },
  projects: { label: "Projekte", entry: "Projekt-ID", rows: 16, bytes: 192 },
  sessions: { label: "Sitzungen", entry: "Sitzungs-ID", rows: 32, bytes: 192 },
};
// A security alert always arrives, so it is no choice.
const notices: Record<string, string> = {
  reminder: "Erinnerungen", research: "Recherchen", outreach: "Nachrichten", watch: "Beobachtungen",
  briefing: "Überblicke", proposal: "Vorschläge", work: "Arbeit", approval: "Freigaben",
};
const notes = [
  "Deine eigenen Gespräche zählen nicht zu diesen Grenzen.",
  "Beim Pausieren geht keine Arbeit verloren. Es hält auch Erinnerungen zurück.",
  "Themen begrenzen Recherchen und Gesprächsanstöße, keine Aufträge.",
  "Projekte und Sitzungen begrenzen Aufträge.",
  "Hinweise ohne Meldung bleiben im Posteingang. Sicherheitsmeldungen kommen immer an.",
  "Diese Regeln gelten, bis du sie änderst.",
  "Eine Altersgrenze für Erinnerungen gibt es noch nicht.",
];
const outcomes: Record<Plain, string> = {
  paused: "Der Server hat alle Hintergrundarbeit pausiert.",
  already_paused: "Die Hintergrundarbeit war bereits angehalten.",
  applied: "Der Server hat die Änderung gespeichert.",
  unchanged: "Das gilt bereits. Es wurde nichts geändert.",
  invalid: "Eine Angabe ist nicht gültig. Es wurde nichts geändert.",
  conflict: "Die Regeln haben sich auf dem Server inzwischen geändert. Es wurde nichts gespeichert. Deine nicht "
    + "gesendeten Änderungen bleiben erhalten, prüfe sie erneut.",
  protected: "Der Server hat das abgelehnt. Es wurde nichts geändert.",
  expired: "Die Zeit für diese Bestätigung ist abgelaufen. Es wurde nichts gespeichert.",
  too_large: "Diese Änderung ist zu groß für eine Bestätigung auf dem eingerichteten Gerät. Teile sie auf.",
  uncertain: "Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein. Lade den aktuellen Stand, bevor du "
    + "weitermachst.",
  not_released: "Die Regeln sind für dieses Gerät nicht freigegeben. Der Eigentümer gibt sie auf dem Server frei:",
  unavailable: "Der Server bietet diese Ansicht gerade nicht an.",
};
// After these the stored rules may differ from the ones on the page.
const settled: readonly Plain[] = ["paused", "already_paused", "applied", "conflict", "protected"];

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
function filled(value: unknown): string {
  check(typeof value === "string" && value !== "");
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
function digits(value: unknown): string {
  const found = filled(value);
  check(/^(0|[1-9]\d{0,19})$/.test(found));
  return found;
}
// An unknown value arrives as null and stays unknown. A missing one is wrong.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function list<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(read);
}

function readSettings(value: unknown): Settings {
  const found = fields(value);
  const budget = fields(found.budget);
  const rows = (key: ListKey) => maybe(found[key], item => list(item, lists[key].rows, filled));
  const limit = (key: LimitKey) => maybe(budget[key], digits);
  return {
    background: filled(found.background), memory_capture: flag(found.memory_capture), research: filled(found.research),
    topics: rows("topics"), sources: rows("sources"), projects: rows("projects"), sessions: rows("sessions"),
    budget: {
      model_calls: limit("model_calls"), tokens: limit("tokens"), cost_micro_usd: limit("cost_micro_usd"),
      wall_seconds: limit("wall_seconds"), web_requests: limit("web_requests"), wakes: limit("wakes"),
      concurrent: limit("concurrent"),
    },
    research_days: maybe(found.research_days, item => count(item, 3650)),
    notice_days: maybe(found.notice_days, item => count(item, 3650)),
    quiet_notices: list(found.quiet_notices, 16, filled),
  };
}

function readUsage(value: unknown): Usage {
  const row = fields(value);
  const found: Usage = {
    resource: filled(row.resource), limit: maybe(row.limit, digits), limit_source: maybe(row.limit_source, filled),
    used: maybe(row.used, digits), reserved: maybe(row.reserved, digits), remaining: maybe(row.remaining, digits),
  };
  // A remainder of unknown parts would be a guess.
  check(found.remaining === null || (found.limit !== null && found.used !== null && found.reserved !== null));
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readPolicy(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    switch (answer.status) {
      case "view": {
        const usage = list(answer.usage, 16, readUsage);
        check(new Set(usage.map(row => row.resource)).size === usage.length);
        const view: View = {
          status: "view", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          instance: filled(answer.instance), sharing: digits(answer.sharing), expected: maybe(answer.expected, digits),
          state: filled(answer.state), paused: flag(answer.paused), work_paused: maybe(answer.work_paused, flag),
          settings: maybe(answer.settings, readSettings),
          memory_days: maybe(answer.memory_days, item => count(item, 3650)),
          background: filled(answer.background), background_source: maybe(answer.background_source, filled), usage,
          time_zone: maybe(answer.time_zone, filled), resets_at: maybe(answer.resets_at, date),
        };
        // Only unreadable rules have neither a revision nor settings.
        check((view.settings === null) === (view.state === "unreadable"));
        check((view.settings === null) === (view.expected === null));
        return view;
      }
      case "review": {
        const raw = fields(answer.confirm);
        const { handle } = raw;
        check(isToken(handle));
        const lines = list(answer.lines, 64, filled);
        check(lines.length > 0);
        return {
          status: "review", valid_ms: count(answer.valid_ms, 90_000), lines,
          step_up_text: maybe(answer.step_up_text, filled), confirm: { raw, handle },
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

// Every settings object here has the same order of members.
const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

/** The order of a list means nothing, so the same rows are no change. */
function tidy(base: Settings, wanted: Settings): Settings {
  const rows = <T extends Rows>(next: T, old: T): T =>
    next && old && next.length === old.length && next.every(row => old.includes(row))
      && old.every(row => next.includes(row)) ? old : next;
  return {
    ...wanted, topics: rows(wanted.topics, base.topics), sources: rows(wanted.sources, base.sources),
    projects: rows(wanted.projects, base.projects), sessions: rows(wanted.sessions, base.sessions),
    quiet_notices: rows(wanted.quiet_notices, base.quiet_notices),
  };
}

/** A field the owner did not touch takes the new value, an edited one stays. */
export function rebase(draft: Draft | undefined, next: Settings): Draft {
  if (!draft) return { base: next, wanted: next };
  const { base, wanted } = draft;
  const pick = <T,>(of: (settings: Settings) => T): T => same(of(wanted), of(base)) ? of(next) : of(wanted);
  const limit = (key: LimitKey) => pick(settings => settings.budget[key]);
  return {
    base: next,
    wanted: tidy(next, {
      background: pick(item => item.background), memory_capture: pick(item => item.memory_capture),
      research: pick(item => item.research), topics: pick(item => item.topics), sources: pick(item => item.sources),
      projects: pick(item => item.projects), sessions: pick(item => item.sessions),
      budget: {
        model_calls: limit("model_calls"), tokens: limit("tokens"), cost_micro_usd: limit("cost_micro_usd"),
        wall_seconds: limit("wall_seconds"), web_requests: limit("web_requests"), wakes: limit("wakes"),
        concurrent: limit("concurrent"),
      },
      research_days: pick(item => item.research_days), notice_days: pick(item => item.notice_days),
      quiet_notices: pick(item => item.quiet_notices),
    }),
  };
}

/** `undefined` is a wrong input and never becomes zero or no limit. */
export function readLimit(key: LimitKey, input: string): string | null | undefined {
  const text = input.trim();
  if (text === "") return null;
  const match = key === "cost_micro_usd" ? /^(\d{1,14})(?:[.,](\d{1,6}))?$/.exec(text) : /^(\d{1,20})$/.exec(text);
  if (!match) return undefined;
  const value = BigInt(key === "cost_micro_usd" ? match[1]! + (match[2] ?? "").padEnd(6, "0") : match[1]!);
  return value <= resources[key].max ? value.toString() : undefined;
}

function readDays(input: string): number | null | undefined {
  const text = input.trim();
  if (text === "") return null;
  const value = /^\d{1,4}$/.test(text) ? Number(text) : 0;
  return value >= 1 && value <= 3650 ? value : undefined;
}

function readRow(key: ListKey, input: string, rows: string[]): string | undefined {
  const text = key === "sources" ? input.trim().toLowerCase() : input.trim();
  const { rows: max, bytes } = lists[key];
  const valid = text !== "" && new TextEncoder().encode(text).length <= bytes && !/\p{Cc}/u.test(text)
    && !rows.includes(text) && rows.length < max
    && (key !== "sources" || (/^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$/.test(text) && !text.includes("..")));
  return valid ? text : undefined;
}

/** Works on the text only, so that a large amount keeps every digit. */
function dollars(value: string): string {
  const padded = value.padStart(7, "0");
  return `${padded.slice(0, -6)},${padded.slice(-6).replace(/0+$/, "").padEnd(2, "0")}`;
}

function amount(resource: string, value: string | null, none: string): string {
  if (value === null) return none;
  if (resource === "cost_micro_usd") return `${dollars(value)} US-Dollar`;
  return resource === "wall_seconds" ? `${value} s` : value;
}

// A view that is opened again must not restart the clock of its answer.
const seen = new WeakMap<object, number>();

function remaining(data: unknown, valid: number): number {
  if (typeof data !== "object" || data === null) return 0;
  const now = performance.now();
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return valid - (now - since);
}

function useFresh(data: unknown, valid: number | undefined): boolean {
  const [expired, setExpired] = useState<unknown>();
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), Math.max(0, remaining(data, valid)));
    return () => window.clearTimeout(timer);
  }, [data, valid]);
  return valid === undefined || (expired !== data && remaining(data, valid) > 0);
}

/** The enrolled device is not named here, because this page does not know it. */
function Command({ instance, rest }: { instance?: string; rest: string }) {
  return <pre><code>harw uia policy --device {"<DEVICE>"} --instance {instance ?? "<INSTANCE>"} {rest}</code></pre>;
}

function Facts({ view }: { view: View }) {
  const stored = view.settings?.background;
  return <>
    {view.settings === null && <>
      <p role="alert">Die gespeicherten Regeln sind nicht lesbar. Hintergrundarbeit steht still. Der Eigentümer setzt
        sie auf dem Server zurück:</p>
      <Command instance={view.instance} rest="set --reset-unreadable" />
    </>}
    <dl className="assistant-facts">
      <div><dt>Neue Arbeit</dt>
        <dd>{view.work_paused === null ? unknown
          : view.work_paused ? "zusätzlich pausiert" : "nicht gesondert pausiert"}</dd>
        <dd>Das änderst du im Betriebszustand, nicht hier.</dd></div>
      <div><dt>Es gilt</dt>
        <dd>{word(modes, view.background)}</dd>
        {view.background_source !== null && <dd>Bestimmt durch: {word(sources, view.background_source)}</dd>}
        {stored !== undefined && stored !== view.background
          && <dd>In diesen Regeln gespeichert: {word(modes, stored)}</dd>}</div>
    </dl>
    {view.state === "default" && <p>Noch nie festgelegt. Das bisherige Verhalten gilt weiter.</p>}
    <h4>Grenzen und Verbrauch heute</h4>
    {view.usage.length === 0 && <p>Der Server hat keinen Verbrauch gemeldet.</p>}
    <dl className="assistant-facts">
      {view.usage.map(row => <div key={row.resource}>
        <dt>{Object.hasOwn(resources, row.resource) ? resources[row.resource as LimitKey].label : unsupported}</dt>
        <dd>{row.limit === null ? "Keine Grenze" : `Grenze ${amount(row.resource, row.limit, unknown)}`}
          {row.limit_source !== null && ` (${word(sources, row.limit_source)})`}</dd>
        <dd>Verbraucht: {amount(row.resource, row.used, unknown)}</dd>
        <dd>Reserviert: {amount(row.resource, row.reserved, unknown)}</dd>
        {row.limit !== null && <dd>Übrig: {amount(row.resource, row.remaining, unknown)}</dd>}
      </div>)}
      <div><dt>Zeitzone des Tages</dt><dd>{view.time_zone === null ? unknown : <bdi>{view.time_zone}</bdi>}</dd></div>
      <div><dt>Nächster Tag</dt><dd>{view.resets_at === null ? unknown : <time dateTime={view.resets_at}>
        {new Date(view.resets_at).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
      </time>}</dd></div>
    </dl>
  </>;
}

/** One text field. Only a valid entry reaches the draft, a wrong one stays here. */
function Entry<T>({ label, start, hint, action, disabled, read, onSet }: {
  label: string; start: string; hint: string; action: string; disabled: boolean;
  read: (text: string) => T | undefined; onSet: (value: T) => void;
}) {
  const [text, setText] = useState(start);
  const value = read(text);
  const wrong = value === undefined && text.trim() !== "";
  return <form autoComplete="off" onSubmit={event => {
    event.preventDefault();
    if (disabled || value === undefined) return;
    onSet(value);
  }}>
    <label>{label} <input value={text} disabled={disabled} aria-invalid={wrong} spellCheck={false}
      onChange={event => setText(event.currentTarget.value)} /></label>
    <button type="submit" disabled={disabled || value === undefined}>{action}</button>
    <small> {wrong ? "Diese Eingabe ist nicht gültig." : hint}</small>
  </form>;
}

function Choice({ label, value, names, disabled, onSet }: {
  label: string; value: string; names: Record<string, string>; disabled?: boolean; onSet?: (value: string) => void;
}) {
  return <div>
    <dt>{label}</dt>
    <dd>{!onSet ? word(names, value) : <select aria-label={label} value={value} disabled={disabled}
      onChange={event => onSet(event.currentTarget.value)}>
      {!Object.hasOwn(names, value) && <option value={value}>{unsupported}</option>}
      {Object.entries(names).map(([key, name]) => <option key={key} value={key}>{name}</option>)}
    </select>}</dd>
  </div>;
}

function List({ name, rows, disabled, onSet }: {
  name: ListKey; rows: Rows; disabled: boolean; onSet?: (rows: Rows) => void;
}) {
  const { label, entry, rows: max } = lists[name];
  return <div>
    <dt>{label}</dt>
    {rows === null && <dd>Keine Einschränkung</dd>}
    {rows?.length === 0 && <dd>Nichts erlaubt</dd>}
    {rows?.map(row => <dd key={row}><bdi>{row}</bdi>
      {onSet && <button disabled={disabled} aria-label={`${row} entfernen`}
        onClick={() => onSet(rows.filter(item => item !== row))}>Entfernen</button>}</dd>)}
    {onSet && <>
      {rows?.length === 1 && <dd>Entfernst du den letzten Eintrag, ist nichts mehr erlaubt.</dd>}
      {(rows?.length ?? 0) < max && <dd><Entry key={JSON.stringify(rows)} label={entry} start="" action="Hinzufügen"
        hint={rows === null ? "Bisher ohne Einschränkung. Mit einem Eintrag sind nur noch die genannten erlaubt." : ""}
        disabled={disabled} read={text => readRow(name, text, rows ?? [])}
        onSet={row => onSet([...(rows ?? []), row])} /></dd>}
      <dd>
        {rows !== null && <button disabled={disabled} onClick={() => onSet(null)}>Keine Einschränkung</button>}
        {rows?.length !== 0 && <button disabled={disabled} onClick={() => onSet([])}>Nichts erlauben</button>}
      </dd>
    </>}
  </div>;
}

/** The rules. Without `onEdit` they are only shown. */
function Rules({ settings, disabled, onEdit }: {
  settings: Settings; disabled: boolean; onEdit?: (settings: Settings) => void;
}) {
  const edit = onEdit && ((change: Partial<Settings>) => onEdit({ ...settings, ...change }));
  const days = (label: string, value: number | null, set: (days: number | null) => void) => <div>
    <dt>{label}</dt>
    <dd>{value === null ? "bis zum Löschen" : `${value} Tage`}</dd>
    {edit && <dd><Entry key={String(value)} label="Tage" start={value === null ? "" : String(value)} action="Übernehmen"
      hint="1 bis 3650. Leer heißt bis zum Löschen." disabled={disabled} read={readDays} onSet={set} /></dd>}
  </div>;
  return <>
    <dl className="assistant-facts">
      <Choice label="Hintergrundarbeit" value={settings.background} names={modes} disabled={disabled}
        onSet={edit && (background => edit({ background }))} />
      <Choice label="Wiederkehrende Recherche" value={settings.research} names={researches} disabled={disabled}
        onSet={edit && (research => edit({ research }))} />
      <Choice label="Vorlieben aus Gesprächen lernen" value={settings.memory_capture ? "on" : "off"}
        names={{ on: "An", off: "Aus" }} disabled={disabled}
        onSet={edit && (value => edit({ memory_capture: value === "on" }))} />
      {listKeys.map(name => <List key={name} name={name} rows={settings[name]} disabled={disabled}
        onSet={edit && (rows => edit({ ...settings, [name]: rows }))} />)}
    </dl>
    <h4>Eigene Grenzen</h4>
    <dl className="assistant-facts">
      {limitKeys.map(key => {
        const value = settings.budget[key];
        const start = value === null ? "" : key === "cost_micro_usd" ? dollars(value) : value;
        return <div key={key}>
          <dt>{resources[key].label}</dt>
          <dd>{amount(key, value, "keine eigene Grenze")}</dd>
          {edit && <dd><Entry key={String(value)} label="Grenze" start={start} action="Übernehmen"
            hint="Leer heißt keine eigene Grenze." disabled={disabled} read={text => readLimit(key, text)}
            onSet={next => edit({ budget: { ...settings.budget, [key]: next } })} /></dd>}
        </div>;
      })}
    </dl>
    <h4>Aufbewahrung</h4>
    <dl className="assistant-facts">
      {days("Beendete Recherchen", settings.research_days, research_days => edit?.({ research_days }))}
      {days("Hinweise", settings.notice_days, notice_days => edit?.({ notice_days }))}
    </dl>
    <h4>Hinweise ohne Meldung</h4>
    {Object.entries(notices).map(([kind, name]) => {
      const quiet = settings.quiet_notices.includes(kind);
      return <label key={kind}><input type="checkbox" checked={quiet} disabled={disabled || !edit}
        onChange={() => edit?.({
          quiet_notices: quiet ? settings.quiet_notices.filter(item => item !== kind)
            : [...settings.quiet_notices, kind],
        })} /> {name}</label>;
    })}
  </>;
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.policy;
  const answer = useMemo(() => readPolicy(data), [data]);
  // The last view, its draft and what became of the last step. All of them
  // survive an answer without a view.
  const [handled, setHandled] = useState<unknown>();
  const [shown, setShown] = useState<{ data: unknown; view: View }>();
  const [draft, setDraft] = useState<Draft>();
  const [outcome, setOutcome] = useState<Plain>();
  const [stopping, setStopping] = useState(false);
  if (answer && handled !== data) {
    setHandled(data);
    if (answer.status === "view") {
      const { settings } = answer;
      setShown({ data, view: answer });
      if (settings) setDraft(current => rebase(current, settings));
    } else if (answer.status !== "review") {
      setOutcome(answer.status);
      // Without a release nothing that was read before may stay.
      if (answer.status === "not_released") setShown(undefined);
    }
  }
  const view = shown?.view;
  const current = useFresh(shown?.data, view?.valid_ms);
  const fresh = useFresh(data, answer?.status === "review" ? answer.valid_ms : undefined);
  // A confirmation belongs to exactly one answer and ends with it.
  const [sent, setSent] = useState<unknown>();
  // Only the first result of a sent confirmation tells what became of it. Later
  // background reads change the notice.
  const [result, setResult] = useState<{ data: unknown; refused: boolean }>();
  if (sent !== undefined && sent === data && !busy && result?.data !== data) {
    setResult({ data, refused: state.notice === "review" });
  }
  const disabled = busy || session.pending;

  function send(operation: Fields, code?: string) {
    void run({ action: "domain", domain: "policy", operation }, code);
  }
  function act(operation: Fields, code?: string) {
    setOutcome(undefined);
    setStopping(operation.op === "pause");
    send(operation, code);
  }
  // Reads the stored rules once after a step that was answered. Nothing is sent again.
  const [followed, setFollowed] = useState<unknown>();
  const follow = !!answer && answer.status !== "view" && answer.status !== "review" && settled.includes(answer.status)
    && !busy && followed !== data;
  useEffect(() => {
    if (!follow) return;
    setFollowed(data);
    void run({ action: "domain", domain: "policy", operation: { op: "open" } });
  }, [follow, data, run]);

  const load = (label: string) => <div className="assistant-bar">
    <button disabled={disabled} onClick={() => act({ op: "open" })}>{label}</button>
  </div>;
  if (data === undefined) return load("Regeln anzeigen");

  const said: ReactNode = <>
    {!answer && <p role="alert">Die Antwort konnte nicht gelesen werden.</p>}
    {outcome && <p role="status">{outcomes[outcome]}</p>}
    {outcome === "not_released" && <Command rest="share --access restrict" />}
    {outcome === "protected" && <>
      <p>{stopping ? "Das ist für dieses Gerät nicht erlaubt. Der Eigentümer gibt es auf dem Server frei:"
        : "Dieses Gerät darf nur einschränken. Zum Lockern und Fortsetzen gibt der Eigentümer es auf dem Server frei:"}</p>
      <Command instance={view?.instance} rest={`share --access ${stopping ? "restrict" : "manage"}`} />
    </>}
  </>;
  // Stopping needs no current view. The server checks the release itself.
  const stop = view?.writable && view.settings && !view.paused && <button disabled={disabled}
    onClick={() => act({ op: "pause", sharing: view.sharing })}>Alles pausieren</button>;

  if (sent === data) return busy && result?.data !== data
    ? <p role="status">Die Änderung wird gesendet …</p> : <>
      <p role="alert">{result?.refused
        ? "Der Code wurde nicht angenommen. Es wurde nichts gesendet. Lade neu und prüfe die Änderung noch einmal."
        : outcomes.uncertain}</p>
      {load("Aktuellen Stand laden")}
    </>;

  if (answer?.status === "review") return !fresh ? <>
    <p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gespeichert.</p>
    {stop}{load("Neu laden")}
  </> : <>
    <div role="group" aria-label="Änderung bestätigen">
      <h4>Vorschau</h4>
      <ul>{answer.lines.map(line => <li key={line}><bdi>{line}</bdi></li>)}</ul>
      {answer.step_up_text !== null && <>
        <p>Diese Änderung erlaubt mehr als bisher. Du bestätigst genau diesen Text des Servers:</p>
        <pre>{answer.step_up_text}</pre>
      </>}
      <p>Prüfsumme <code>{answer.confirm.handle}</code></p>
      <CodeForm review={answer.confirm.handle} host={session.host} label="Speichern" disabled={disabled}
        onCode={code => {
          // One confirmation per answer, whatever becomes of it.
          setSent(data);
          act({ op: "apply", confirm: answer.confirm.raw }, code);
        }} />
    </div>
    {stop}{load("Abbrechen")}
  </>;

  if (!view) return <>{said}{load("Neu laden")}</>;
  const { sharing, expected, settings } = view;
  const editable = view.writable && settings !== null;
  const wanted = editable ? draft?.wanted ?? settings : settings;
  const changed = editable && !!draft && !same(draft.wanted, draft.base);
  const uncertain = outcome === "uncertain";
  // Edits stay on this page, so they do not need a current view. A preview does.
  const ready = current && !uncertain;
  const preview = (change: Fields) => act({ op: "preview", sharing, expected, change });
  return <>
    {said}
    {!uncertain && settings !== null && <p>
      <strong>{view.paused ? "Alles pausiert" : "Hintergrundarbeit läuft"}</strong>
    </p>}
    {!current && <p role="status">Dieser Stand ist nicht mehr aktuell. Lade ihn vor einer Änderung neu.</p>}
    <div className="assistant-bar">
      {stop}
      {editable && view.paused && <button disabled={disabled || !ready}
        onClick={() => preview({ kind: "resume" })}>Fortsetzen</button>}
    </div>
    {!uncertain && <Facts view={view} />}
    {settings !== null && !view.writable && <>
      <p>Dieses Gerät darf die Regeln nur lesen. Zum Pausieren und Einschränken gibt der Eigentümer es auf dem Server
        frei:</p>
      <Command instance={view.instance} rest="share --access restrict" />
      <p>Um hier auch zu lockern und fortzusetzen:</p>
      <Command instance={view.instance} rest="share --access manage" />
    </>}
    {wanted && <>
      <h4>Regeln</h4>
      <Rules settings={wanted} disabled={disabled}
        onEdit={editable ? next => setDraft(({ base } = { base: settings, wanted: settings }) =>
          ({ base, wanted: tidy(base, next) })) : undefined} />
      {view.memory_days !== null && <p>Gespeicherte Altersgrenze für Erinnerungen: {view.memory_days} Tage. Sie wirkt
        noch nicht und ist hier nicht änderbar.</p>}
    </>}
    {changed && draft && <div role="group" aria-label="Nicht gesendete Änderungen">
      <p>Du hast Änderungen, die nicht gesendet sind. Sie gelten erst nach der Prüfung.</p>
      <button className="primary" disabled={disabled || !ready}
        onClick={() => preview({ kind: "replace", settings: draft.wanted })}>Änderungen prüfen</button>
      <button disabled={disabled} onClick={() => setDraft({ base: draft.base, wanted: draft.base })}>Verwerfen</button>
    </div>}
    <ul>{notes.map(note => <li key={note}>{note}</li>)}</ul>
    {load("Neu laden")}
  </>;
}

// A draft for one assistant never reaches another one.
function Policy(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const policy: Slot = { section: { label: "Regeln für Hintergrundarbeit", View: Policy } };
