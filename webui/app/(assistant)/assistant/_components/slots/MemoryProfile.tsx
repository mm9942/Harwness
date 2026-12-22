import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// What this conversation may use from the memories of the device. The server
// computes everything shown here. A choice names only opaque handles, is
// previewed first and confirmed by the enrolled device. It is sent once and
// never again without a new preview. Names are foreign text and only ever
// rendered as text.

type Source = {
  handle: string; space: string; kind: string; residence: string; online: boolean; writable: boolean;
  // Null is unknown.
  locked: boolean | null; verified_at: string | null; read: boolean; write: boolean;
};
type Processor = { provider: string; model: string; remote: boolean | null };
type Profile = {
  status: "profile"; valid_ms: number; partial: boolean; can_change: boolean; revision: string; pinned: boolean;
  scope: string; preset: string; automatic_recall: boolean; automatic_recall_available: boolean; sources: Source[];
  runtime_node: string; processor: Processor | null; transcript: { residence: string; synced: boolean };
  disclosure: string; retention: { kind: string; days: number | null } | null; capture: boolean | null;
};
type OldSource = { space: string; shared: boolean; project: boolean; online: boolean; read: boolean; write: boolean };
type Older = { status: "older"; valid_ms: number; sources: OldSource[] };
type Limit = { read: string[]; write: string | null };
// The bridge gets `raw` back unchanged. Only the shown parts are read. A
// missing limit follows the device.
type Confirm = { raw: Record<string, unknown>; handle: string; expected: string; limit: Limit | null };
type Review = { status: "review"; valid_ms: number; confirm: Confirm };
const plain = ["conflict", "protected", "unchanged", "uncertain", "unavailable"] as const;
type Plain = (typeof plain)[number];
type Answer = Profile | Older | Review | { status: "applied"; revision: string; replay: boolean } | { status: Plain };

const unsupported = "Nicht unterstützt";
const unknown = "unbekannt";

const scopes: Record<string, string> = {
  follow: "Folgt der Speicherauswahl dieses Geräts, auch wenn du sie änderst.",
  only: "Nutzt nur die Speicher, die du hier behältst.",
  none: "Dieses Gespräch nutzt keinen ausgewählten Speicher.",
};
const presets: Record<string, string> = {
  cloud_personal: "Gehostetes Gespräch mit den ausgewählten Speichern seines Assistenten",
  local_shared: "Lokales Gespräch mit eigenen Speichern und verbundenen Quellen",
  local_independent: "Lokales Gespräch nur mit den Speichern dieses Geräts",
  strict_offline: "Getrennter privater Speicher ohne Netzzugriff",
  temporary: "Temporäres Gespräch, das nicht gespeichert wird",
};
const kinds: Record<string, string> = {
  personal: "persönlich", shared: "mit Geräten geteilt", project: "Projekt, nur lesbar",
};
const places: Record<string, string> = {
  host: "auf dem Server", device: "auf dem Gerät", remote: "auf einem anderen Host",
};
const transcripts: Record<string, string> = {
  host: "auf dem Server", device: "auf dem Gerät", transient: "nur bis zum Ende des Programms",
};
const disclosures: Record<string, string> = {
  none: "Kein Speicher geht an ein Modell.",
  per_approval: "Ein Modell erhält eine Erinnerung nur mit eigener Freigabe.",
};
const outcomes: Record<Plain, string> = {
  conflict: "Das Profil wurde inzwischen geändert. Lade es neu.",
  protected: "Dieses Gerät kann das Profil nur ansehen.",
  unchanged: "Das gilt bereits. Es wurde nichts geändert.",
  uncertain: "Die Änderung ist nicht bestätigt. Lade das Profil neu, bevor du etwas änderst.",
  unavailable: "Der Server gibt das Profil gerade nicht frei, oder dieses Gerät ist kein Eigentümergerät.",
};
const limits = "Gilt nur für dieses Gerät. Freigaben, Modell und Verlauf bleiben unverändert.";
const sharedLimit = "Zwischen Assistenten geteilte Speicher sind nicht betroffen. Ein freigegebener Eintrag daraus "
  + "bleibt nutzbar, wenn du ihn nennst.";
const addAgain = "Um einen Speicher wieder aufzunehmen, folge zuerst der Geräteauswahl.";
const olderServer = "Dieser Server ist älter und kann das Gedächtnis nicht je Gespräch begrenzen. Es gelten die "
  + "ausgewählten Quellen.";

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
// The host sends a revision as text, because JavaScript would round it.
function digits(value: unknown): string {
  const found = filled(value);
  check(/^(0|[1-9]\d{0,19})$/.test(found));
  return found;
}
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function list<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(item => read(item));
}

/** Names are unique, and at most one source receives new entries. */
function distinct<T extends { space: string; write: boolean }>(rows: T[]): T[] {
  check(new Set(rows.map(row => row.space)).size === rows.length);
  check(rows.filter(row => row.write).length <= 1);
  return rows;
}

function readSource(value: unknown): Source {
  const row = fields(value);
  return {
    handle: token(row.handle), space: filled(row.space), kind: filled(row.kind), residence: filled(row.residence),
    online: flag(row.online), writable: flag(row.writable), locked: maybe(row.locked, flag),
    verified_at: maybe(row.verified_at, date), read: flag(row.read), write: flag(row.write),
  };
}

function readProfile(answer: Fields): Profile {
  const sources = distinct(list(answer.sources, 32, readSource));
  check(new Set(sources.map(row => row.handle)).size === sources.length);
  const transcript = fields(answer.transcript);
  return {
    status: "profile", valid_ms: count(answer.valid_ms, 90_000), partial: flag(answer.partial),
    can_change: flag(answer.can_change), revision: digits(answer.revision), pinned: flag(answer.pinned),
    scope: filled(answer.scope), preset: filled(answer.preset), automatic_recall: flag(answer.automatic_recall),
    automatic_recall_available: flag(answer.automatic_recall_available), sources,
    runtime_node: filled(answer.runtime_node),
    processor: maybe(answer.processor, item => {
      const route = fields(item);
      return { provider: filled(route.provider), model: filled(route.model), remote: maybe(route.remote, flag) };
    }),
    transcript: { residence: filled(transcript.residence), synced: flag(transcript.synced) },
    disclosure: filled(answer.disclosure),
    retention: maybe(answer.retention, item => {
      const kept = fields(item);
      const kind = filled(kept.kind);
      return { kind, days: kind === "days" ? count(kept.days, 3650) : null };
    }),
    capture: maybe(answer.capture, flag),
  };
}

function readConfirm(value: unknown): Confirm {
  const raw = fields(value);
  return {
    raw, handle: token(raw.handle), expected: digits(raw.expected),
    // The target is missing there if the choice keeps none.
    limit: maybe(raw.narrowed, item => {
      const limit = fields(item);
      return { read: list(limit.read, 8, filled), write: maybe(limit.write ?? null, filled) };
    }),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readMemoryProfile(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    switch (answer.status) {
      case "profile": return readProfile(answer);
      case "older": return {
        status: "older", valid_ms: count(answer.valid_ms, 90_000),
        sources: distinct(list(answer.sources, 32, item => {
          const row = fields(item);
          return {
            space: filled(row.space), shared: flag(row.shared), project: flag(row.project), online: flag(row.online),
            read: flag(row.read), write: flag(row.write),
          };
        })),
      };
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), confirm: readConfirm(answer.confirm),
      };
      case "applied": return { status: "applied", revision: digits(answer.revision), replay: flag(answer.replay) };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

// Header and section show the same answer, so both share the clock of it.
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

function Time({ value }: { value: string }) {
  return <time dateTime={value}>
    {new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

function headline(shown: Profile | Older): string {
  if (shown.status === "older") return "Gedächtnis · älterer Server";
  const model = `Modell ${shown.processor === null ? unknown : shown.processor.model}`;
  const used = shown.sources.filter(row => row.read || row.write).length;
  const reach = shown.partial ? "teilweise sichtbar" : shown.scope === "follow" ? "Geräteauswahl"
    : shown.scope === "none" ? "keins" : shown.scope === "only" ? `${used} ${used === 1 ? "Quelle" : "Quellen"}`
      : unsupported;
  return `Gedächtnis · ${reach} · ${model}`;
}

/** Asks only when the user wants it, because all commands share one lane. */
function Badge({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.memory_profile;
  const answer = useMemo(() => readMemoryProfile(data), [data]);
  const current = answer?.status === "profile" || answer?.status === "older" ? answer : undefined;
  const [kept, setKept] = useState<{ data: unknown; shown: Profile | Older }>();
  if (current && kept?.data !== data) setKept({ data, shown: current });
  const fresh = useFresh(kept?.data, kept?.shown.valid_ms);
  const changed = answer?.status === "applied" || answer?.status === "conflict" || answer?.status === "uncertain";
  if (kept && fresh && !changed) return <span><bdi>{headline(kept.shown)}</bdi></span>;
  return <button disabled={busy || session.pending}
    onClick={() => void run({ action: "domain", domain: "memory_profile", operation: { op: "show" } })}>
    {kept ? "Gedächtnis nicht mehr aktuell · neu prüfen" : "Gedächtnis prüfen"}
  </button>;
}

function Summary({ view }: { view: Profile }) {
  const names = view.sources.filter(row => row.read).map(row => row.space);
  const target = view.sources.find(row => row.write);
  const model = view.processor;
  const kept = view.retention;
  return <>
    <p>{word(scopes, view.scope)}</p>
    {view.partial && <p role="status">Das Profil nutzt Speicher, die dieses Gerät nicht sehen darf.</p>}
    <dl className="assistant-facts">
      <div><dt>Profil</dt><dd>{word(presets, view.preset)}</dd></div>
      <div><dt>Läuft auf</dt><dd><bdi>{view.runtime_node}</bdi></dd></div>
      <div><dt>Modell</dt><dd>{model === null ? unknown : <>
        <bdi>{model.provider} / {model.model}</bdi>
        {model.remote === null ? " · Ort unbekannt"
          : model.remote ? " · Text verlässt den Server" : " · läuft auf dem Server"}</>}</dd></div>
      <div><dt>Liest</dt><dd>{names.length === 0 ? "keine" : <bdi>{names.join(", ")}</bdi>}</dd></div>
      <div><dt>Neue Einträge gehen an</dt><dd>{target ? <bdi>{target.space}</bdi> : "keine"}</dd></div>
      <div><dt>Verlauf</dt><dd>{word(transcripts, view.transcript.residence)}
        {view.transcript.synced ? " · auch auf deinen anderen Geräten sichtbar"
          : " · auf deinen anderen Geräten nicht sichtbar"}</dd></div>
      <div><dt>Weitergabe</dt><dd>{word(disclosures, view.disclosure)}</dd></div>
      <div><dt>Eigene Speicher des Assistenten bleiben</dt><dd>{kept === null ? unknown
        : kept.kind === "until_deleted" ? "bis du sie löschst"
          : kept.kind === "days" ? `${kept.days} Tage` : unsupported}</dd></div>
      <div><dt>Lernt deine Vorlieben</dt><dd>{view.capture === null ? unknown : view.capture ? "an" : "aus"}</dd></div>
      <div><dt>Nutzt Erinnerungen ohne Aufforderung</dt><dd>
        {!view.automatic_recall_available ? "aus, nicht verfügbar" : view.automatic_recall ? "an" : "aus"}</dd></div>
    </dl>
    <h4>Quellen</h4>
    {view.sources.length === 0 && <p>Keine Quellen</p>}
    <ul>
      {view.sources.map(row => <li key={row.handle}>
        <bdi>{row.space}</bdi> · {word(kinds, row.kind)} · {word(places, row.residence)}
        {" · "}{row.online ? "verfügbar" : "offline"}
        {" · "}{row.locked === null ? "Sperrstatus unbekannt" : row.locked ? "gesperrt" : "entsperrt"}
        {row.read && " · wird gelesen"}{row.write && " · erhält neue Einträge"}
        {!row.read && !row.write && " · hier nicht genutzt"}
        {" · "}{row.verified_at === null ? "letzte Prüfung unbekannt" : <>geprüft <Time value={row.verified_at} /></>}
      </li>)}
    </ul>
    <p>{sharedLimit}</p>
  </>;
}

/** Offers only spaces in use. The list above also names spaces which the
 * device never selected. */
function Picker({ view, disabled, onPick }: { view: Profile; disabled: boolean; onPick: (choice: Fields) => void }) {
  const [kind, setKind] = useState<"follow" | "only" | "none">();
  const [dropped, setDropped] = useState<string[]>([]);
  const [target, setTarget] = useState(true);
  const read = view.sources.filter(row => row.read);
  const write = view.sources.find(row => row.write);
  const kept = read.filter(row => !dropped.includes(row.handle));
  const keepsTarget = write !== undefined && target;
  const narrows = kept.length < read.length || (write !== undefined && !target);
  const ready = kind === "follow" || kind === "none"
    || (kind === "only" && narrows && (kept.length > 0 || keepsTarget));
  const radio = (value: "follow" | "only" | "none", label: string, text: string) => <label>
    <input type="radio" name="memory-profile" checked={kind === value} disabled={disabled}
      onChange={() => setKind(value)} />
    {" "}{label} · {text}
  </label>;
  return <fieldset>
    <legend>Profil ändern</legend>
    {view.scope !== "follow" && <div>{radio("follow", "Der Geräteauswahl folgen", word(scopes, "follow"))}</div>}
    {read.length + (write ? 1 : 0) > 1 && <div>{radio("only", "Nur bestimmte", word(scopes, "only"))}</div>}
    {kind === "only" && <div role="group" aria-label="Speicher behalten">
      {read.map(row => <label key={row.handle}>
        <input type="checkbox" checked={!dropped.includes(row.handle)} disabled={disabled}
          onChange={() => setDropped(dropped.includes(row.handle)
            ? dropped.filter(handle => handle !== row.handle) : [...dropped, row.handle])} />
        {" "}Lesen: <bdi>{row.space}</bdi>
      </label>)}
      {write && <label>
        <input type="checkbox" checked={target} disabled={disabled} onChange={() => setTarget(!target)} />
        {" "}Neue Einträge: <bdi>{write.space}</bdi>
      </label>}
    </div>}
    {view.scope !== "none" && <div>{radio("none", "Kein Gedächtnis", word(scopes, "none"))}</div>}
    <p>{addAgain}</p>
    <button disabled={disabled || !ready} onClick={() => {
      if (kind === "only") onPick({ kind, read: kept.map(row => row.handle), write: keepsTarget });
      else if (kind) onPick({ kind });
    }}>Änderung prüfen</button>
  </fieldset>;
}

function Change({ limit }: { limit: Limit | null }) {
  if (limit === null) return <p>{scopes.follow}</p>;
  if (limit.read.length === 0 && limit.write === null) return <p>{scopes.none}</p>;
  return <>
    <p>{scopes.only}</p>
    <dl className="assistant-facts">
      <div><dt>Liest</dt><dd>{limit.read.length === 0 ? "keine" : <bdi>{limit.read.join(", ")}</bdi>}</dd></div>
      <div><dt>Neue Einträge gehen an</dt><dd>{limit.write === null ? "keine" : <bdi>{limit.write}</bdi>}</dd></div>
    </dl>
  </>;
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.memory_profile;
  const answer = useMemo(() => readMemoryProfile(data), [data]);
  const fresh = useFresh(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  // This belongs to exactly one answer and ends with it.
  const [sent, setSent] = useState<unknown>();
  // Only the first result of a sent confirmation tells what became of it. Later
  // background reads change the notice.
  const [result, setResult] = useState<{ data: unknown; refused: boolean }>();
  if (sent !== undefined && sent === data && !busy && result?.data !== data) {
    setResult({ data, refused: state.notice === "review" });
  }
  const refused = result?.data === data && result?.refused === true;
  const disabled = busy || session.pending;

  function send(operation: Fields, code?: string) {
    void run({ action: "domain", domain: "memory_profile", operation }, code);
  }
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={disabled} onClick={() => send({ op: "show" })}>{label}</button>
  </div>;

  if (data === undefined) return load("Profil anzeigen");
  if (sent === data) return busy && result?.data !== data
    ? <p role="status">Die Änderung wird gespeichert …</p> : <>
      <p role="alert">{refused ? "Der Code wurde nicht angenommen. Es wurde nichts gesendet." : outcomes.uncertain}</p>
      {load("Neu laden")}
    </>;

  function body(shown: Answer): ReactNode {
    switch (shown.status) {
      case "profile": return <>
        {!fresh && <p role="status">Dieser Stand ist nicht mehr aktuell. Lade ihn vor einer Änderung neu.</p>}
        <Summary view={shown} />
        {shown.can_change ? <Picker key={shown.revision} view={shown} disabled={disabled || !fresh}
          onPick={choice => send({ op: "preview", expected: shown.revision, choice })} />
          : <p>{outcomes.protected}</p>}
        {load("Neu laden")}
      </>;
      case "older": return <>
        <p role="status">{olderServer}</p>
        {!fresh && <p role="status">Dieser Stand ist nicht mehr aktuell.</p>}
        <ul>
          {shown.sources.map(row => <li key={row.space}>
            <bdi>{row.space}</bdi> · {row.project ? kinds.project : row.shared ? kinds.shared : kinds.personal}
            {" · "}{row.online ? "verfügbar" : "offline"}
            {row.read && " · wird gelesen"}{row.write && " · erhält neue Einträge"}
          </li>)}
        </ul>
        {load("Neu laden")}
      </>;
      case "review": return !fresh ? <>
        <p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gespeichert.</p>
        {load("Neu laden")}
      </> : <>
        <div role="group" aria-label="Änderung bestätigen">
          <h4>Vorschau</h4>
          <Change limit={shown.confirm.limit} />
          {shown.confirm.limit !== null && <p>{addAgain}</p>}
          <p>{limits}</p>
          <p>{sharedLimit}</p>
          <p>Revision {shown.confirm.expected} · Prüfsumme <code>{shown.confirm.handle}</code></p>
          <CodeForm review={shown.confirm.handle} host={session.host} label="Speichern" disabled={disabled}
            onCode={code => {
              // One confirmation per answer, whatever becomes of it.
              setSent(data);
              send({ op: "apply", confirm: shown.confirm.raw }, code);
            }} />
        </div>
        {load("Abbrechen")}
      </>;
      case "applied": return <>
        <p role="status">{shown.replay ? "Diese Änderung war bereits gespeichert" : "Die Änderung ist gespeichert"}
          {" "}als Revision {shown.revision}.</p>
        {load("Neu laden")}
      </>;
      default: return <>
        <p role={shown.status === "uncertain" ? "alert" : "status"}>{outcomes[shown.status]}</p>
        {load("Neu laden")}
      </>;
    }
  }

  if (!answer) return <>
    <p role="alert">Die Antwort konnte nicht gelesen werden.</p>
    {load("Neu laden")}
  </>;
  return <>{body(answer)}</>;
}

// Nothing of one assistant reaches another one.
function MemoryBadge(props: SlotProps): JSX.Element {
  return <Badge key={props.session.selection} {...props} />;
}
function MemoryProfile(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const memoryProfile: Slot = {
  header: MemoryBadge, section: { label: "Gedächtnis dieses Gesprächs", View: MemoryProfile },
};
