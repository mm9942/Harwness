import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { MessageProps, Slot, SlotProps } from "./slot";

// Keeping one message of the main conversation as a memory, the texts that
// wait and the undo. Names and texts are foreign text and only ever rendered
// as text. `item` and `review` are opaque handles of the bridge. A change is
// previewed first and sent once. What became of it comes only from the bridge,
// never from the words of the assistant.

type Kind = "save" | "later" | "dismiss" | "undo";
type Sensitivity = "unspecified" | "normal" | "sensitive";
type Target = { space: string; shared: boolean };
/** `until` is the last day. Null means no end. */
type Draft = { fact: string; text: string; sensitivity: Sensitivity; until: string | null };
type Form = Draft & { item: string; reason: string | null; target: Target | null; obstacle: string | null; waiting: boolean };
type Row = Form & { origin: string; kept_for: string | null; waits_until: string };
/** Without the list a receipt has no handle and its time is unknown. */
type Receipt = { item: string | null; fact: string; space: string; automatic: boolean; at: string | null; undo: boolean };
type List = {
  status: "list"; valid_ms: number; unsettled: Kind | null; obstacle: string | null; target: Target | null;
  rows: Row[]; next_offset: number | null; saved: Receipt[];
};
type Review = {
  status: "review"; valid_ms: number; review: string; kind: Kind; fact: string | null; space: string | null;
  shared: boolean | null; text: string | null; sensitivity: Sensitivity | null; until: string | null; ends_at: string | null;
};
// These say why nothing was changed. The draft stays open.
const refusals = ["off", "excluded", "no_target", "offline", "no_right", "instruction", "not_sent"] as const;
const plain = [...refusals, "dismissed", "undone", "changed", "no_repeat", "settled", "too_long"] as const;
type Answer =
  | List
  | Review
  | { status: "form"; valid_ms: number; message: string; form: Form }
  | { status: "saved"; valid_ms: number; before: boolean; found: boolean; receipt: Receipt; message?: string }
  | { status: "waiting"; valid_ms: number; found: boolean; row: Row | null; message?: string }
  | { status: "none"; valid_ms: number; obstacle: string | null; message: string }
  | { status: "conflict"; valid_ms: number; kind: Kind; cause: string; form: Form | null }
  | { status: "uncertain"; valid_ms: number; kind: Kind; again: boolean }
  | { status: "invalid"; cause: string }
  | { status: "unsupported" | "unavailable"; message?: string }
  | { status: (typeof plain)[number] };

const TEXT_BYTES = 3072;
const VALID_MS = 90_000;
/** The first look and its two repeats after a sent `/remember`. */
const pauses = [0, 1_000, 2_000];

const nobodyReads = "Niemand kann diesen Eintrag lesen, bis du ein Leserecht gibst.";
const sevenDays = "Ein Text für später wartet 7 Tage. Dann wird er gelöscht.";
const afterUndo = "Danach kann dieselbe Nachricht hier nicht noch einmal gemerkt werden. Nimm dafür das Gedächtnisformular.";

const sensitivities: Record<Sensitivity, string> = {
  unspecified: "keine Angabe", normal: "normal", sensitive: "vertraulich",
};
const origins: Record<string, string> = {
  user: "Aus deiner Nachricht", assistant: "Aus einer Nachricht des Assistenten",
  look_back: "Aus einem Rückblick des Assistenten",
};
const reasons: Record<string, string> = {
  review: "Er wartet, bis du ihn geprüft hast.",
  no_target: "Es war kein Gedächtnisbereich gewählt.",
  offline: "Der Gedächtnisbereich war nicht erreichbar.",
  no_right: "Das Schreibrecht für den Gedächtnisbereich fehlte.",
  quoted: "Der Text enthält ein Zitat und wird deshalb nicht von selbst gespeichert.",
  instruction: "Der Text klingt wie eine Anweisung an den Assistenten. Ändere ihn vor dem Merken.",
  sensitive: "Der Text ist vertraulich. Deshalb kannst nur du ihn speichern.",
  look_back: "Das ist dem Assistenten im Rückblick aufgefallen. Prüfe, ob es stimmt.",
  no_room: "Der Gedächtnisbereich war voll, oder der Name war schon vergeben.",
};
const obstacles: Record<string, string> = {
  excluded: "Diese Unterhaltung ist vom Merken ausgenommen. Daraus kann nichts gespeichert oder aufgehoben werden.",
  off: "Das Lernen ist für diesen Gedächtnisbereich aus. Schalte es in den Gedächtniseinstellungen ein, um hier etwas zu speichern.",
  no_target: "Für neue Einträge ist kein Gedächtnisbereich gewählt, oder dieses Gerät darf ihn nicht sehen. Der Text kann nur auf später warten.",
  offline: "Der Gedächtnisbereich ist gerade nicht erreichbar. Der Text kann nur auf später warten.",
  no_right: "Das Schreibrecht für diesen Gedächtnisbereich fehlt. Der Text kann nur auf später warten.",
  instruction: "Der Text klingt wie eine Anweisung an den Assistenten. Ändere ihn zuerst, dann kannst du ihn speichern.",
  invalid: "Der Name oder der Text ist noch nicht zulässig, oder der letzte Tag ist schon vorbei. Ändere ihn zuerst.",
};
const invalid: Record<string, string> = {
  name: "Prüfe den Namen. Nur a bis z, 0 bis 9 und Bindestriche, am Anfang kein Bindestrich.",
  text: "Prüfe den Text. Er darf nicht leer sein und keine unsichtbaren Zeichen enthalten.",
  day: "Prüfe den letzten Tag. Er darf nicht vorbei sein.",
};
const conflicts: Record<string, string> = {
  name_taken: "Nichts wurde gespeichert. Dieser Name ist dort schon vergeben. Wähle einen anderen Namen.",
  target_changed: "Nichts wurde gespeichert. Der Gedächtnisbereich hat sich geändert, oder das wurde schon gespeichert oder "
    + "rückgängig gemacht. Prüfe alles noch einmal.",
  entry_changed: "Nichts wurde geändert. Der Eintrag ist nicht mehr so wie angezeigt.",
  gone: "Nichts wurde geändert. Diesen Eintrag gibt es hier so nicht mehr.",
};
const doubts: Record<Kind, string> = {
  save: "Es ist unklar, ob der Eintrag gespeichert wurde.",
  later: "Es ist unklar, ob der Text auf später wartet.",
  dismiss: "Es ist unklar, ob der Text verworfen wurde.",
  undo: "Es ist unklar, ob der Eintrag gelöscht wurde.",
};
const titles: Record<Kind, string> = {
  save: "Eintrag merken", later: "Text für später aufheben", dismiss: "Wartenden Text verwerfen", undo: "Eintrag wieder löschen",
};
const confirms: Record<Kind, string> = {
  save: "Jetzt merken", later: "Für später aufheben", dismiss: "Jetzt verwerfen", undo: "Jetzt löschen",
};
const statuses: Record<string, string> = {
  not_sent: "Es gab keine Verbindung. Es wurde nichts gesendet.",
  dismissed: "Der wartende Text wurde verworfen.",
  undone: "Rückgängig gemacht. Der Eintrag wurde gelöscht.",
  changed: "Die Ansicht ist nicht mehr aktuell. Es wurde nichts gesendet.",
  no_repeat: "Der Zugang hat sich geändert. Die Anfrage kann deshalb nicht noch einmal gesendet werden. Sieh in der Merkliste "
    + "nach, was daraus wurde.",
  settled: "Es ist keine Anfrage offen.",
  too_long: "Diese Nachricht lässt sich nicht als Ganzes merken. Sie ist zu lang oder enthält unsichtbare Zeichen.",
  unsupported: "Dieser Server bietet das Merken nicht an.",
  unavailable: "Die Merkliste ist gerade nicht verfügbar. Es wurde nichts Neues gesendet.",
};

// An unknown word of a newer host is never shown as a known one.
function word(names: Record<string, string>, value: string): string {
  return Object.hasOwn(names, value) ? names[value]! : "Nicht unterstützt";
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
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
function day(value: unknown): string {
  const found = filled(value);
  check(/^\d{4}-\d{2}-\d{2}$/.test(found));
  return found;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function several<T>(value: unknown, max: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= max);
  return value.map(item => read(item));
}
function readKind(value: unknown): Kind {
  const found = filled(value);
  check(Object.hasOwn(titles, found));
  return found as Kind;
}
function readSensitivity(value: unknown): Sensitivity {
  const found = filled(value);
  check(Object.hasOwn(sensitivities, found));
  return found as Sensitivity;
}
function readTarget(value: unknown): Target {
  const target = fields(value);
  return { space: filled(target.space), shared: flag(target.shared) };
}

function readForm(value: unknown): Form {
  const form = fields(value);
  return {
    item: token(form.item), fact: filled(form.fact), text: filled(form.text), sensitivity: readSensitivity(form.sensitivity),
    until: maybe(form.until, day), reason: maybe(form.reason, filled), target: maybe(form.target, readTarget),
    obstacle: maybe(form.obstacle, filled), waiting: flag(form.waiting),
  };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    ...readForm(row), origin: filled(row.origin), kept_for: maybe(row.kept_for, filled), waits_until: date(row.waits_until),
  };
}

function readReceipt(value: unknown): Receipt {
  const saved = fields(value);
  const item = maybe(saved.item, token);
  const undo = flag(saved.undo);
  check(!undo || item !== null);
  return {
    item, fact: filled(saved.fact), space: filled(saved.space), automatic: flag(saved.automatic), at: maybe(saved.at, date), undo,
  };
}

function readReview(answer: Fields): Review {
  const found: Review = {
    status: "review", valid_ms: count(answer.valid_ms, VALID_MS), review: token(answer.review), kind: readKind(answer.kind),
    fact: maybe(answer.fact, filled), space: maybe(answer.space, filled), shared: maybe(answer.shared, flag),
    text: maybe(answer.text, filled), sensitivity: maybe(answer.sensitivity, readSensitivity),
    until: maybe(answer.until, day), ends_at: maybe(answer.ends_at, date),
  };
  // The person confirms only what is shown in full.
  if (found.kind === "save" || found.kind === "later") {
    check(found.fact !== null && found.text !== null && found.sensitivity !== null);
  }
  check(found.kind !== "save" || found.space !== null);
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readRemember(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    const message = answer.message === undefined ? undefined : filled(answer.message);
    const valid = () => count(answer.valid_ms, VALID_MS);
    switch (answer.status) {
      case "unsupported":
      case "unavailable": return { status: answer.status, message };
      case "list": {
        const rows = several(answer.rows, 6, readRow);
        const saved = several(answer.saved, 16, readReceipt);
        const items = [...rows, ...saved].map(row => row.item);
        check(!items.includes(null) && new Set(items).size === items.length);
        return {
          status: "list", valid_ms: valid(), unsettled: maybe(answer.unsettled, readKind), obstacle: maybe(answer.obstacle, filled),
          target: maybe(answer.target, readTarget), rows, next_offset: maybe(answer.next_offset, item => count(item, 63)), saved,
        };
      }
      case "form": return { status: "form", valid_ms: valid(), message: filled(message), form: readForm(answer.form) };
      case "review": return readReview(answer);
      case "saved": return {
        status: "saved", valid_ms: valid(), before: flag(answer.before), found: flag(answer.found),
        receipt: readReceipt(answer.receipt), message,
      };
      case "waiting": return {
        status: "waiting", valid_ms: valid(), found: flag(answer.found), row: maybe(answer.row, readRow), message,
      };
      case "none": return {
        status: "none", valid_ms: valid(), obstacle: maybe(answer.obstacle, filled), message: filled(message),
      };
      case "conflict": return {
        status: "conflict", valid_ms: valid(), kind: readKind(answer.kind), cause: filled(answer.cause),
        form: maybe(answer.form, readForm),
      };
      case "uncertain": return {
        status: "uncertain", valid_ms: valid(), kind: readKind(answer.kind), again: flag(answer.again),
      };
      case "invalid": return { status: "invalid", cause: filled(answer.cause) };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

// The bridge names this function before it knows whether the host has it. Until
// an answer of the host for this selection nothing is offered.
const served = new Set<string>();

function offers(selection: string | null | undefined, answer: Answer | undefined): boolean {
  if (!selection) return false;
  if (answer?.status === "unsupported") served.delete(selection);
  else if (answer && answer.status !== "unavailable") served.add(selection);
  return served.has(selection);
}

function useAnswer({ session, state }: SlotProps) {
  const data = state.domains?.remember;
  const answer = useMemo(() => readRemember(data), [data]);
  return { data, answer, offered: offers(session.selection, answer) };
}

function send(run: SlotProps["run"], operation: Fields, code?: string) {
  void run({ action: "domain", domain: "remember", operation }, code);
}

// Message and list show the same answer, so both share the clock of it.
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

/** The newest own message, if it was just sent and starts with the command. */
function commanded(state: SlotProps["state"]): string | undefined {
  if (state.notice !== "completed" || state.threads?.current != null || state.history?.thread != null) return undefined;
  const newest = state.history?.messages.filter(message => message.role === "user").at(-1);
  return newest && /^\/remember\s+\S/.test(newest.text) ? newest.id : undefined;
}

/** Whether a look at this message has found nothing yet. */
function pending(data: unknown, answer: Answer | undefined, message: string): boolean {
  return data === undefined
    || ((answer?.status === "none" || answer?.status === "unavailable") && answer.message === message);
}

// Always mounted. It asks once whether the host has this function and looks at
// the list after a sent `/remember`. It only reads.
function Watch(props: SlotProps): JSX.Element | null {
  const { session, state, busy, run } = props;
  const { data, answer, offered } = useAnswer(props);
  const asked = useRef(0);
  const pursuit = useRef<{ message: string; looks: number }>(undefined);
  // Every read of this kind closes these views, here and in the bridge.
  const wait = busy || session.pending
    || !!(state.notebook || state.management || state.setup || state.incidents || state.settings || state.lifecycle || state.cycle);
  useEffect(() => {
    if (offered || wait || data !== undefined || asked.current >= pauses.length) return;
    // Another function may ask in the same moment, and then this read is lost.
    const timer = window.setTimeout(() => {
      asked.current += 1;
      send(run, { op: "list" });
    }, 500);
    return () => window.clearTimeout(timer);
  }, [offered, wait, data, run]);
  const message = commanded(state);
  useEffect(() => {
    if (message !== undefined && pursuit.current?.message !== message) pursuit.current = { message, looks: 0 };
    const found = pursuit.current;
    if (!found || !offered) return;
    // Any other step of the person comes first.
    if (!pending(data, answer, found.message)) found.looks = pauses.length;
    const pause = pauses[found.looks];
    if (wait || pause === undefined) return;
    const timer = window.setTimeout(() => {
      found.looks += 1;
      send(run, { op: "look", message: found.message });
    }, pause);
    return () => window.clearTimeout(timer);
  }, [message, offered, wait, data, answer, run]);
  const unclear = answer?.status === "uncertain" || (answer?.status === "list" && answer.unsettled !== null);
  return offered && unclear ? <span role="status">Merken · ein Ergebnis ist unklar</span> : null;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>
    {new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

function Space({ target }: { target: Target }) {
  return <><bdi>{target.space}</bdi>{target.shared ? " · einzelne Einträge können für Geräte freigegeben werden" : " · privat"}</>;
}

function lastDay(until: string): string {
  return until.split("-").reverse().join(".");
}

function same(left: Draft, right: Draft): boolean {
  return left.fact === right.fact && left.text === right.text && left.sensitivity === right.sensitivity
    && left.until === right.until;
}

function draftOf({ fact, text, sensitivity, until }: Draft): Draft {
  return { fact, text, sensitivity, until };
}

function preview(run: SlotProps["run"], kind: "save" | "later", item: string, draft: Draft) {
  send(run, { op: "preview", kind, item, ...draftOf(draft) });
}

function Editor({ form, draft, wait, onChange, run }: {
  form: Form; draft: Draft; wait: boolean; onChange: (draft: Draft) => void; run: SlotProps["run"];
}) {
  const size = new TextEncoder().encode(draft.text).length;
  const named = /^[a-z0-9][a-z0-9-]{0,59}$/.test(draft.fact);
  const ready = named && draft.text.trim() !== "" && size <= TEXT_BYTES;
  const closed = form.obstacle === "excluded" || form.obstacle === "off";
  // The bridge checks an edited text again, so an instruction may be corrected.
  const blocked = closed || form.obstacle === "no_target" || form.obstacle === "offline" || form.obstacle === "no_right"
    || (form.obstacle === "instruction" && draft.text === form.text);
  return <div role="group" aria-label="Eintrag bearbeiten">
    {form.reason !== null && <p>{word(reasons, form.reason)}</p>}
    {form.obstacle !== null && <p role="status">{word(obstacles, form.obstacle)}</p>}
    <label>Name
      <input value={draft.fact} maxLength={60} autoComplete="off" spellCheck={false} disabled={wait}
        onChange={event => onChange({ ...draft, fact: event.target.value })} />
    </label>
    {!named && <p role="status">{invalid.name}</p>}
    <label>Text
      <textarea rows={5} value={draft.text} disabled={wait}
        onChange={event => onChange({ ...draft, text: event.target.value })} />
    </label>
    {size > TEXT_BYTES && <p role="status">Der Text ist zu lang: {size} von {TEXT_BYTES} Bytes.</p>}
    {form.target !== null && <p>Gedächtnisbereich: <Space target={form.target} /></p>}
    <label>Schutzbedarf
      <select value={draft.sensitivity} disabled={wait}
        onChange={event => onChange({ ...draft, sensitivity: event.target.value as Sensitivity })}>
        {Object.entries(sensitivities).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
      </select>
    </label>
    <label>Letzter Tag, leer für kein Ende
      <input type="date" value={draft.until ?? ""} disabled={wait}
        onChange={event => onChange({ ...draft, until: event.target.value === "" ? null : event.target.value })} />
    </label>
    <p>{nobodyReads}</p>
    {!closed && <>
      <div className="assistant-bar">
        {!blocked && <button className="primary" disabled={wait || !ready}
          onClick={() => preview(run, "save", form.item, draft)}>Prüfen und merken</button>}
        <button disabled={wait || !ready} onClick={() => preview(run, "later", form.item, draft)}>Später</button>
      </div>
      <p>{sevenDays}</p>
    </>}
  </div>;
}

/** Everything that a confirmation covers. */
function Preview({ review }: { review: Review }) {
  return <>
    <h4>{titles[review.kind]}</h4>
    <dl className="assistant-facts">
      <div><dt>Name</dt><dd>{review.fact === null ? "unbekannt" : <bdi>{review.fact}</bdi>}</dd></div>
      {review.space !== null && <div><dt>Gedächtnisbereich</dt><dd>{review.shared === null ? <bdi>{review.space}</bdi>
        : <Space target={{ space: review.space, shared: review.shared }} />}</dd></div>}
      {review.sensitivity !== null && <div><dt>Schutzbedarf</dt><dd>{sensitivities[review.sensitivity]}</dd></div>}
      {review.text !== null && <div><dt>Letzter Tag</dt><dd>{review.until === null ? "kein Ende" : lastDay(review.until)}
        {review.ends_at !== null && <> · endet <Time value={review.ends_at} /></>}</dd></div>}
    </dl>
    {review.text !== null && <p className="harw-data-block-text"><bdi>{review.text}</bdi></p>}
    {review.kind === "save" && <p>{nobodyReads}</p>}
    {review.kind === "later" && <p>{sevenDays}</p>}
    {review.kind === "dismiss" && <p>Nichts davon wird gespeichert.</p>}
    {review.kind === "undo" && <p>{afterUndo}</p>}
  </>;
}

function Saved({ saved, wait, run }: { saved: Receipt; wait: boolean; run: SlotProps["run"] }) {
  const { item } = saved;
  return <>
    <p><bdi>{saved.fact}</bdi> in <bdi>{saved.space}</bdi>
      {" · "}{saved.automatic ? "nach /remember ohne weitere Frage gespeichert" : "nach deiner Bestätigung gespeichert"}
      {saved.at !== null && <> · <Time value={saved.at} /></>}</p>
    {saved.undo && item !== null && <button disabled={wait}
      onClick={() => send(run, { op: "preview", kind: "undo", item })}>Rückgängig</button>}
  </>;
}

function Waiting({ row, wait, run, onEdit }: {
  row: Row; wait: boolean; run: SlotProps["run"]; onEdit: (row: Row) => void;
}) {
  return <>
    <h4><bdi>{row.fact}</bdi></h4>
    <p className="harw-data-block-text"><bdi>{row.text}</bdi></p>
    <p>{word(origins, row.origin)}{row.reason !== null && <> · {word(reasons, row.reason)}</>}</p>
    {row.kept_for !== null && <p>Aufgehoben für den Gedächtnisbereich <bdi>{row.kept_for}</bdi></p>}
    <p>Wartet bis <Time value={row.waits_until} /></p>
    <div className="assistant-bar">
      <button disabled={wait} onClick={() => onEdit(row)}>Bearbeiten</button>
      {row.obstacle === null && <button disabled={wait} onClick={() => preview(run, "save", row.item, row)}>Merken</button>}
      <button disabled={wait} onClick={() => send(run, { op: "preview", kind: "dismiss", item: row.item })}>Verwerfen</button>
    </div>
  </>;
}

function Doubt({ kind, again, wait, run }: { kind: Kind; again: boolean; wait: boolean; run: SlotProps["run"] }) {
  return <>
    <p role="alert">{doubts[kind]} Nichts wird von selbst noch einmal gesendet.</p>
    {again && <button disabled={wait} onClick={() => send(run, { op: "again" })}>Dieselbe Anfrage erneut senden</button>}
  </>;
}

/** The current answer and the draft of the person, which outlives a refusal. */
function Current(props: SlotProps): JSX.Element | null {
  const { session, state, busy, run } = props;
  const { data, answer } = useAnswer(props);
  const fresh = useFresh(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  const [known, setKnown] = useState<unknown>();
  const [form, setForm] = useState<Form>();
  const [draft, setDraft] = useState<Draft>();
  const [editing, setEditing] = useState(false);
  // One confirmation per answer. Without a new answer nothing was sent.
  const [sent, setSent] = useState<unknown>();
  const [refused, setRefused] = useState<unknown>();
  const wait = !!busy || session.pending;

  function edit(next: Form) {
    setForm(next);
    setDraft(draftOf(next));
    setEditing(true);
  }
  if (data !== known) {
    setKnown(data);
    setSent(undefined);
    setRefused(undefined);
    if (answer?.status === "form" || (answer?.status === "conflict" && answer.form !== null)) edit(answer.form!);
    else if (answer?.status === "invalid" || refusals.some(status => status === answer?.status)) setEditing(true);
    else {
      setEditing(false);
      if (answer && ["saved", "waiting", "dismissed", "undone"].includes(answer.status)) {
        setForm(undefined);
        setDraft(undefined);
      }
    }
  }
  if (sent !== undefined && sent === data && !busy) {
    setSent(undefined);
    setRefused(data);
  }

  if (data === undefined) return null;
  if (!answer) return <p role="alert">Die Antwort konnte nicht gelesen werden.</p>;
  const changed = form !== undefined && draft !== undefined && !same(form, draft);
  const editor = editing && form && draft
    ? <Editor form={form} draft={draft} wait={wait} onChange={setDraft} run={run} /> : null;
  // Written text stays readable until the person removes it.
  const unsaved = !editing && changed && answer.status !== "review" ? <div role="group" aria-label="Nicht gespeicherter Text">
    <p>Dieser Text wurde nicht gespeichert:</p>
    <p className="harw-data-block-text"><bdi>{draft.text}</bdi></p>
    <button disabled={wait} onClick={() => { setForm(undefined); setDraft(undefined); }}>Text entfernen</button>
  </div> : null;

  switch (answer.status) {
    case "form": return editor;
    case "invalid": return <><p role="alert">{word(invalid, answer.cause)}</p>{editor}</>;
    case "conflict": return <><p role="alert">{word(conflicts, answer.cause)}</p>{editor}{unsaved}</>;
    case "review": {
      if (editor) return editor;
      const back = form && <button disabled={wait} onClick={() => setEditing(true)}>Zurück zum Bearbeiten</button>;
      if (sent === data) return <p role="status">Die Anfrage wird gesendet …</p>;
      if (!fresh) return <><p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gesendet.</p>{back}{unsaved}</>;
      const guarded = answer.kind === "save" || answer.kind === "undo";
      return <div role="group" aria-label="Änderung bestätigen">
        <Preview review={answer} />
        {refused === data && <p role="alert">{guarded ? "Der Code wurde nicht angenommen. " : ""}Es wurde nichts gesendet.</p>}
        {guarded ? <CodeForm review={answer.review} host={session.host} label={confirms[answer.kind]} disabled={wait}
          onCode={code => {
            setSent(data);
            send(run, { op: "apply", review: answer.review }, code);
          }} />
          : <button className="primary" disabled={wait} onClick={() => {
            setSent(data);
            send(run, { op: "store", review: answer.review });
          }}>{confirms[answer.kind]}</button>}
        {back}
      </div>;
    }
    case "saved": return <>
      <p role="status">{answer.before ? "Das war schon gespeichert." : answer.found
        ? "Die Antwort fehlte, aber der Eintrag steht in der Liste." : "Gespeichert."}</p>
      <Saved saved={answer.receipt} wait={wait || !fresh} run={run} />
      <p>{nobodyReads}</p>
    </>;
    case "waiting": return editor ?? <>
      <p role="status">{answer.found ? "Die Antwort fehlte, aber der Text wartet in der Liste."
        : answer.row ? "Noch nicht gespeichert. Der Text wartet auf dich." : "Der Text wartet auf später."}</p>
      {answer.row ? <Waiting row={answer.row} wait={wait || !fresh} run={run} onEdit={edit} /> : <p>{sevenDays}</p>}
    </>;
    case "none": return <p role="status">{answer.obstacle === "off" || answer.obstacle === "excluded"
      ? word(obstacles, answer.obstacle) : "Bisher wurde nichts gespeichert. Sieh in der Merkliste nach."}</p>;
    case "uncertain": return <><Doubt kind={answer.kind} again={answer.again} wait={wait} run={run} />{unsaved}</>;
    case "list": return editor ?? <>
      {answer.unsettled !== null && <Doubt kind={answer.unsettled} again wait={wait} run={run} />}
      {!fresh && <p role="status">Dieser Stand ist nicht mehr aktuell. Lade ihn neu.</p>}
      {answer.obstacle !== null && <p role="status">{word(obstacles, answer.obstacle)}</p>}
      {answer.target !== null && <p>Gedächtnisbereich: <Space target={answer.target} /></p>}
      {unsaved}
      {answer.obstacle !== "excluded" && answer.rows.length === 0 && <p>Hier wartet kein Text.</p>}
      {answer.rows.map(row => <article key={row.item}>
        <Waiting row={row} wait={wait || !fresh} run={run} onEdit={edit} />
      </article>)}
      {answer.next_offset !== null && <button disabled={wait || !fresh}
        onClick={() => send(run, { op: "list", offset: answer.next_offset })}>Nächste Seite</button>}
      {answer.saved.length > 0 && <h4>Zuletzt gespeichert</h4>}
      {answer.saved.map(saved => <article key={saved.item}>
        <Saved saved={saved} wait={wait || !fresh} run={run} />
      </article>)}
    </>;
    default: return <>
      <p role="status">{word({ ...obstacles, ...statuses }, answer.status)}</p>
      {editor}{unsaved}
    </>;
  }
}

function Look({ label, wait, run }: { label: string; wait: boolean; run: SlotProps["run"] }) {
  return <div className="assistant-bar">
    <button disabled={wait} onClick={() => send(run, { op: "list" })}>{label}</button>
  </div>;
}

function Memos(props: SlotProps): JSX.Element | null {
  const { session, state, busy, run } = props;
  if (!useAnswer(props).offered) return null;
  return <>
    <Current {...props} />
    <Look label={state.domains?.remember === undefined ? "Merkliste laden" : "Merkliste neu laden"}
      wait={!!busy || session.pending} run={run} />
  </>;
}

// Only a message that is shown in full can be kept. The bridge reads its text
// again and never takes it from here.
function FromMessage(props: MessageProps): JSX.Element | null {
  const { message, session, state, busy, run } = props;
  const { answer, offered } = useAnswer(props);
  const [mine, setMine] = useState(false);
  const [last, setLast] = useState<Answer>();
  if (answer !== undefined && answer !== last) {
    setLast(answer);
    // The answers after this one belong to it until the list is opened.
    if ("message" in answer && answer.message !== undefined) setMine(answer.message === message.id);
    else if (answer.status === "list") setMine(false);
  }
  const head = state.history?.head;
  if (!offered || head === undefined || state.threads?.current != null) return null;
  if (message.truncated || message.more !== null) return null;
  const wait = !!busy || session.pending;
  return <>
    <button disabled={wait} onClick={() => {
      setMine(true);
      send(run, { op: "start", head, message: message.id });
    }}>Merken</button>
    {mine && <>
      <Current {...props} />
      {answer && ["saved", "waiting", "none", "uncertain", "conflict", "changed", "unavailable"].includes(answer.status)
        && <Look label="Liste ansehen" wait={wait} run={run} />}
    </>}
  </>;
}

// Nothing of one assistant reaches another one.
function RememberWatch(props: SlotProps): JSX.Element {
  return <Watch key={props.session.selection} {...props} />;
}
function RememberMessage(props: MessageProps): JSX.Element {
  return <FromMessage key={props.session.selection} {...props} />;
}
function RememberList(props: SlotProps): JSX.Element {
  return <Memos key={props.session.selection} {...props} />;
}

export const remember: Slot = {
  header: RememberWatch, message: RememberMessage, tab: { label: "Merkliste", View: RememberList },
  shown: state => offers(state.session?.selection, readRemember(state.domains?.remember)),
};
