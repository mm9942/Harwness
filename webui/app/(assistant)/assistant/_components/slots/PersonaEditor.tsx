import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// Identity and personality of the assistant. Entries stay in this view until
// the server has previewed them and the enrolled device has confirmed them.
// They are never stored in the browser. A change without an answer is only
// sent again when the user asks for it, and then unchanged. Values and imported
// texts are foreign text and only ever rendered as text.

type Leap = "february_28" | "march_1";
type Birthday = { month: number; day: number };
type Age =
  | { mode: "unspecified" }
  | { mode: "fixed"; years: number }
  | { mode: "birth_date"; birth_date: string; time_zone: string; leap_day: Leap }
  | {
    mode: "anchored"; years: number; as_of_local_date: string; birthday?: Birthday;
    time_zone: string; leap_day: Leap;
  };
type Value =
  | { kind: "text"; text: string }
  | { kind: "labels"; labels: string[] }
  | { kind: "age"; age: Age }
  | { kind: "initiative"; initiative: string }
  | { kind: "anniversary"; anniversary: string };
type Edit = { kind: "inherit" } | { kind: "set"; value: Value };
// A row for one language is a value of its own and cannot be edited here.
type Row = { field: string; language: string | null; origin: string; value: Value | null };
type Difference = { field: string; language: string | null; previous: Value | null; current: Value | null };
type Learned = { field: string; scope: string; previous: string | null; current: string | null };
type HistoryRow = {
  revision: string; source: string; restored_revision: string | null; recorded_at: string | null;
  receipt: string | null; changes: Difference[]; learned_changes: Learned[]; learned_value_forgotten: boolean;
};
// The bridge gets this back unchanged. Only the shown parts are read.
type Confirm = { raw: Record<string, unknown>; handle: string; kind: string };
type View = {
  status: "view"; valid_ms: number; writable: boolean; revision: string; conflict: boolean;
  created_at: string | null; age_years: number | null; next_anniversary: string | null; fields: Row[];
};
type History = {
  status: "history"; valid_ms: number; writable: boolean; revision: string; rows: HistoryRow[]; next: string | null;
};
type Review = {
  status: "review"; valid_ms: number; changes: Difference[]; learned_changes: Learned[];
  name_becomes_visible: boolean; unmapped: { document: string; text: string }[]; unmapped_more: boolean;
  confirm: Confirm;
};
// The fields are only ever set in the automatic mode.
type Rule = { mode: string; automatic_fields: string[] };
type Learning = {
  status: "learning"; valid_ms: number; writable: boolean; revision: string;
  // null means that the installed definition decides.
  chosen: Rule | null; inherited: Rule; enabled: boolean; selectable: string[];
};
type LearningReview = {
  status: "learning_review"; valid_ms: number; previous: Rule; next: Rule; inherits: boolean; confirm: Confirm;
};
const plain = [
  "invalid", "unchanged", "protected", "conflict", "expired", "uncertain", "unavailable", "learning_unavailable",
] as const;
type Plain = (typeof plain)[number];
type Answer =
  | View | History | Review | Learning | LearningReview
  | { status: "renewed"; valid_ms: number; confirm: Confirm }
  | { status: "applied"; revision: string; receipt: string; replayed: boolean }
  | { status: "exported"; toml: string; digest: string }
  | { status: "refused"; reason: string; field: string | null }
  | { status: Plain };

/** An entry of the user, with the value it was made for. */
type Entry = { field: string; edit: Edit; before: Value | null; revision: string };

const DOCUMENT_BYTES = 28 * 1024;
const LABELS = 16;
const LABEL_CHARS = 96;
const unsupported = "Nicht unterstützt";
const unknown = "nicht bekannt";

const fieldNames: Record<string, string> = {
  name: "Name", self_description: "Selbstbeschreibung", gender: "Geschlecht", pronouns: "Pronomen",
  form_of_address: "Anrede der UIA", user_form_of_address: "Anrede für dich", language: "Sprache", age: "Alter",
  traits: "Eigenschaften", humor: "Humor", communication_style: "Kommunikationsstil",
  working_style: "Arbeitsstil", interests: "Interessen", relationship_style: "Beziehungsstil",
  initiative: "Initiative", anniversary: "Jahrestag",
};
const kinds: Record<string, Value["kind"]> = {
  name: "text", self_description: "text", gender: "text", pronouns: "labels", form_of_address: "text",
  user_form_of_address: "text", language: "text", age: "age", traits: "labels", humor: "text",
  communication_style: "text", working_style: "text", interests: "labels", relationship_style: "text",
  initiative: "initiative", anniversary: "anniversary",
};
const origins: Record<string, string> = {
  unset: "Nicht gesetzt", inherited: "Geerbt", owner: "Von dir festgelegt", learned: "Gelernt",
};
const initiatives: Record<string, string> = {
  reactive: "Wartet auf deine Anfrage", proactive: "Macht eigene Vorschläge",
};
const anniversaries: Record<string, string> = {
  off: "Kein Hinweis", notify: "Hinweis gewünscht. Den Zeitplan gibst du weiterhin getrennt frei.",
};
const leaps: Record<Leap, string> = {
  february_28: "29. Februar zählt am 28. Februar", march_1: "29. Februar zählt am 1. März",
};
const ageModes: Record<Age["mode"], string> = {
  unspecified: "Kein Alter", fixed: "Bleibt immer gleich", birth_date: "Aus einem Geburtsdatum",
  anchored: "Wächst ab einem Stichtag",
};
const sources: Record<string, string> = {
  installed: "Installierte Definition", owner_edit: "Von dir geändert", learned: "Wert gelernt",
  learned_removed: "Gelernter Wert entfernt", restore: "Wiederhergestellt", import: "Importiert",
  unknown: "Herkunft nicht aufgezeichnet",
};
const learnedValues: Record<string, string> = {
  concise: "knapp", detailed: "ausführlich", conversational: "gesprächig", formal: "förmlich", music: "Musik",
  science: "Wissenschaft", literature: "Literatur", art: "Kunst",
  verified_checkpoint: "arbeitet mit geprüften Zwischenständen", evidence_first: "sucht zuerst nach Belegen",
  attempt_aware: "berücksichtigt frühere Versuche",
};
const scopes: Record<string, string> = {
  instance: "überall", converse: "in Gesprächen", explain: "in Erklärungen",
  explore_idea: "beim Erkunden von Ideen", draft: "in Entwürfen", plan: "in Plänen",
};
const documents: Record<string, string> = {
  identity: "Dokument zur Identität", personality: "Dokument zur Persönlichkeit", user: "Dokument über dich",
  toml: "Exportierte TOML-Datei",
};
const reasons: Record<string, string> = {
  invalid_value: "Dieser Wert ist nicht erlaubt.",
  private_data: "Der Text sieht nach privaten Daten aus, zum Beispiel nach einem Passwort oder Schlüssel.",
  looks_like_instruction: "Der Text sieht nach einer Anweisung aus. Hier sind nur Beschreibungen möglich.",
  age_outside_calendar: "Dieses Alter passt nicht zum Kalender.",
  unsupported_import: "Der Import enthält kein unterstütztes Feld, oder er nutzt einen unbekannten Schlüssel oder "
    + "eine unbekannte Version.",
  not_supported: "Der Server unterstützt diese Änderung nicht.",
  too_large: "Die Werte sind zusammen zu lang.",
};
const outcomes: Record<Plain, string> = {
  invalid: "Prüfe deine Eingabe. Ein Wert ist zu lang, doppelt oder nicht erlaubt.",
  unchanged: "Das gilt bereits. Es wurde nichts geändert.",
  protected: "Dieses Gerät darf hier nur lesen. Es wurde nichts geändert.",
  conflict: "Die Persönlichkeit hat sich auf dem Server geändert. Diese Änderung wurde nicht gespeichert. "
    + "Lade den aktuellen Stand.",
  expired: "Die Zeit für diese Bestätigung ist abgelaufen. Hast du die Änderung vorher schon gesendet, "
    + "prüfe zuerst den Verlauf.",
  uncertain: "Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein. Prüfe den Verlauf.",
  unavailable: "Der Server bietet diese Ansicht gerade nicht an, oder dieses Gerät ist kein Eigentümergerät.",
  learning_unavailable: "Die Lernregel ist auf diesem Server im Moment nicht verfügbar. Das heißt nicht, dass keine "
    + "gilt.",
};
const ruleEnds = "Mit dieser Änderung endet jede bisher erteilte automatische Erlaubnis.";
const ruleNeeds = "Jedes automatische Feld braucht weiterhin eine eigene Erlaubnis.";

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
function list<T>(value: unknown, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= 256);
  return value.map(read);
}

function readLeap(value: unknown): Leap {
  check(value === "february_28" || value === "march_1");
  return value;
}

function readAge(value: unknown): Age {
  const age = fields(value);
  switch (age.mode) {
    case "unspecified": return { mode: "unspecified" };
    case "fixed": return { mode: "fixed", years: count(age.years, 9_999) };
    case "birth_date": return {
      mode: "birth_date", birth_date: filled(age.birth_date), time_zone: filled(age.time_zone),
      leap_day: readLeap(age.leap_day),
    };
    case "anchored": {
      const found: Age = {
        mode: "anchored", years: count(age.years, 9_999), as_of_local_date: filled(age.as_of_local_date),
        time_zone: filled(age.time_zone), leap_day: readLeap(age.leap_day),
      };
      if (age.birthday === undefined || age.birthday === null) return found;
      const birthday = fields(age.birthday);
      return { ...found, birthday: { month: count(birthday.month, 12), day: count(birthday.day, 31) } };
    }
    default: throw Error();
  }
}

function readValue(data: unknown): Value {
  const value = fields(data);
  switch (value.kind) {
    case "text": return { kind: "text", text: filled(value.text) };
    case "labels": return { kind: "labels", labels: list(value.labels, filled) };
    case "age": return { kind: "age", age: readAge(value.age) };
    case "initiative": return { kind: "initiative", initiative: filled(value.initiative) };
    case "anniversary": return { kind: "anniversary", anniversary: filled(value.anniversary) };
    default: throw Error();
  }
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const found: Row = {
    field: filled(row.field), language: maybe(row.language, filled), origin: filled(row.origin),
    value: maybe(row.value, readValue),
  };
  check((found.origin === "unset") === (found.value === null));
  return found;
}

function readDifference(value: unknown): Difference {
  const row = fields(value);
  return {
    field: filled(row.field), language: maybe(row.language, filled),
    previous: maybe(row.previous, readValue), current: maybe(row.current, readValue),
  };
}

function readLearned(value: unknown): Learned {
  const row = fields(value);
  return {
    field: filled(row.field), scope: filled(row.scope),
    previous: maybe(row.previous, filled), current: maybe(row.current, filled),
  };
}

function readHistoryRow(value: unknown): HistoryRow {
  const row = fields(value);
  return {
    revision: digits(row.revision), source: filled(row.source),
    restored_revision: maybe(row.restored_revision, digits), recorded_at: maybe(row.recorded_at, date),
    receipt: maybe(row.receipt, filled), changes: list(row.changes, readDifference),
    learned_changes: list(row.learned_changes, readLearned),
    learned_value_forgotten: flag(row.learned_value_forgotten),
  };
}

function readRule(value: unknown): Rule {
  const rule = fields(value);
  const found: Rule = { mode: filled(rule.mode), automatic_fields: list(rule.automatic_fields, filled) };
  check((found.mode === "automatic") === (found.automatic_fields.length > 0));
  return found;
}

function readConfirm(value: unknown): Confirm {
  const raw = fields(value);
  return { raw, handle: token(raw.handle), kind: filled(fields(raw.change).kind) };
}

/** `undefined` means unreadable. This never throws. */
export function readPersona(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    switch (answer.status) {
      case "view": {
        const rows = list(answer.fields, readRow);
        check(new Set(rows.map(row => JSON.stringify([row.field, row.language]))).size === rows.length);
        return {
          status: "view", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          revision: digits(answer.revision), conflict: flag(answer.conflict),
          created_at: maybe(answer.created_at, date), age_years: maybe(answer.age_years, value => count(value, 65_535)),
          next_anniversary: maybe(answer.next_anniversary, date), fields: rows,
        };
      }
      case "history": return {
        status: "history", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
        revision: digits(answer.revision), rows: list(answer.rows, readHistoryRow), next: maybe(answer.next, digits),
      };
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), changes: list(answer.changes, readDifference),
        learned_changes: list(answer.learned_changes, readLearned),
        name_becomes_visible: flag(answer.name_becomes_visible),
        unmapped: list(answer.unmapped, value => {
          const row = fields(value);
          return { document: filled(row.document), text: filled(row.text) };
        }),
        unmapped_more: flag(answer.unmapped_more), confirm: readConfirm(answer.confirm),
      };
      case "learning": {
        const selectable = list(answer.selectable, filled);
        check(new Set(selectable).size === selectable.length);
        return {
          status: "learning", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          revision: digits(answer.revision), chosen: maybe(answer.chosen, readRule),
          inherited: readRule(answer.inherited), enabled: flag(answer.enabled), selectable,
        };
      }
      case "learning_review": {
        const confirm = readConfirm(answer.confirm);
        check(confirm.kind === "learning");
        return {
          status: "learning_review", valid_ms: count(answer.valid_ms, 90_000), previous: readRule(answer.previous),
          next: readRule(answer.next), inherits: flag(answer.inherits), confirm,
        };
      }
      case "renewed": return {
        status: "renewed", valid_ms: count(answer.valid_ms, 90_000), confirm: readConfirm(answer.confirm),
      };
      case "applied": return {
        status: "applied", revision: digits(answer.revision), receipt: filled(answer.receipt),
        replayed: flag(answer.replayed),
      };
      case "exported": return { status: "exported", toml: filled(answer.toml), digest: filled(answer.digest) };
      case "refused": return {
        status: "refused", reason: filled(answer.reason), field: maybe(answer.field, filled),
      };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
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

function day(value: string): string {
  const [year, month, date] = value.split("-");
  return year && month && date ? `${date}.${month}.${year}` : value;
}

function ageText(age: Age): string {
  switch (age.mode) {
    case "unspecified": return ageModes.unspecified;
    case "fixed": return `Immer ${age.years} Jahre`;
    case "birth_date": return `Geburtsdatum ${day(age.birth_date)} · ${age.time_zone} · ${leaps[age.leap_day]}`;
    case "anchored": {
      const { birthday } = age;
      const on = birthday ? `Geburtstag am ${birthday.day}.${birthday.month}.` : "Geburtstag am Stichtag";
      return `${age.years} Jahre am ${day(age.as_of_local_date)} · ${on} · ${age.time_zone} · ${leaps[age.leap_day]}`;
    }
  }
}

function ValueText({ value, none }: { value: Value | null; none: string }) {
  if (value === null) return none;
  switch (value.kind) {
    case "text": return <bdi>{value.text}</bdi>;
    case "labels": return value.labels.length === 0 ? "Bewusst leer"
      : <ul>{value.labels.map(label => <li key={label}><bdi>{label}</bdi></li>)}</ul>;
    case "age": return <bdi>{ageText(value.age)}</bdi>;
    case "initiative": return word(initiatives, value.initiative);
    case "anniversary": return word(anniversaries, value.anniversary);
  }
}

function EditText({ edit }: { edit: Edit }) {
  return edit.kind === "inherit" ? "Geerbten Wert verwenden" : <ValueText value={edit.value} none="" />;
}

function Label({ field, language }: { field: string; language: string | null }) {
  return <>{word(fieldNames, field)}{language !== null && <> (<bdi>{language}</bdi>)</>}</>;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>
    {new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

function Differences({ changes, learned }: { changes: Difference[]; learned: Learned[] }) {
  if (!changes.length && !learned.length) return null;
  return <dl className="assistant-facts">
    {changes.map(row => <div key={JSON.stringify([row.field, row.language])}>
      <dt><Label field={row.field} language={row.language} /></dt>
      <dd>Vorher: <ValueText value={row.previous} none="kein eigener Wert" /></dd>
      <dd>Danach: <ValueText value={row.current} none="kein eigener Wert" /></dd>
    </div>)}
    {learned.map(row => <div key={JSON.stringify([row.field, row.scope])}>
      <dt>Gelernt: {word(fieldNames, row.field)}, {word(scopes, row.scope)}</dt>
      <dd>Vorher: {row.previous === null ? "nichts gelernt" : word(learnedValues, row.previous)}</dd>
      <dd>Danach: {row.current === null ? "nichts gelernt" : word(learnedValues, row.current)}</dd>
    </div>)}
  </dl>;
}

/** The whole effect as the server has previewed it. */
function ReviewFacts({ review }: { review: Review }) {
  return <>
    <Differences changes={review.changes} learned={review.learned_changes} />
    {!review.changes.length && !review.learned_changes.length
      && <p>Die Werte bleiben gleich. Es wird nur eine neue Revision gespeichert.</p>}
    {review.unmapped.length > 0 && <>
      <p>Dieser Text passt zu keinem Feld und wird nicht übernommen:</p>
      {review.unmapped.map((row, index) => <article key={index}>
        <h5>{word(documents, row.document)}</h5>
        <pre className="assistant-note-body">{row.text}</pre>
      </article>)}
    </>}
    {review.unmapped_more && <p>Weiterer Text wird nicht übernommen.</p>}
  </>;
}

function ruleText(rule: Rule): string {
  switch (rule.mode) {
    case "off": return "Aus";
    case "proposals": return "Vorschläge, jede Änderung wartet auf dich";
    case "automatic": {
      const names = rule.automatic_fields.map(field => word(fieldNames, field));
      return `Automatisch für: ${names.join(", ")}`;
    }
    default: return unsupported;
  }
}

/** The rule before and after, with what ends in any case. */
function LearningFacts({ review }: { review: LearningReview }) {
  return <>
    <dl className="assistant-facts">
      <div><dt>Lernregel</dt>
        <dd>Vorher: {ruleText(review.previous)}</dd>
        <dd>Danach: {ruleText(review.next)}</dd></div>
    </dl>
    {review.inherits && <p>Die Definition entscheidet wieder.</p>}
    <p>{ruleEnds}</p>
    {review.next.mode === "automatic" && <p>{ruleNeeds}</p>}
  </>;
}

function fits(text: string, chars: number): boolean {
  return text !== "" && [...text].length <= chars;
}

function textLimit(field: string): number {
  return field === "name" ? 80 : field === "self_description" ? 1_024 : LABEL_CHARS;
}

type FormProps = { row: Row; start: Value | null; disabled: boolean; onSet: (value: Value) => void };

function TextForm({ row, start, disabled, onSet }: FormProps) {
  const [text, setText] = useState(start?.kind === "text" ? start.text : "");
  const limit = textLimit(row.field);
  const chosen = text.trim();
  return <>
    <label>{word(fieldNames, row.field)}
      <input type="text" autoComplete="off" value={text} disabled={disabled}
        onChange={event => setText(event.currentTarget.value)} />
    </label>
    <p>Eine Zeile mit höchstens {limit.toLocaleString("de")} Zeichen
      {row.field === "language" && ", zum Beispiel de, en oder auto"}</p>
    <button disabled={disabled || !fits(chosen, limit)}
      onClick={() => onSet({ kind: "text", text: chosen })}>Übernehmen</button>
  </>;
}

function ListForm({ row, start, disabled, onSet }: FormProps) {
  const stored = start?.kind === "labels" ? start.labels : undefined;
  const [text, setText] = useState(stored?.join("\n") ?? "");
  const [empty, setEmpty] = useState(stored?.length === 0);
  const labels = text.split("\n").map(line => line.trim()).filter(line => line !== "");
  const valid = empty || (labels.length > 0 && labels.length <= LABELS
    && new Set(labels).size === labels.length && labels.every(label => fits(label, LABEL_CHARS)));
  return <>
    <label>{word(fieldNames, row.field)}
      <textarea autoComplete="off" rows={4} value={text} disabled={disabled || empty}
        onChange={event => setText(event.currentTarget.value)} />
    </label>
    <p>Ein Eintrag pro Zeile, höchstens {LABELS} verschiedene mit je {LABEL_CHARS} Zeichen</p>
    <label className="assistant-recovery"><input type="checkbox" checked={empty} disabled={disabled}
      onChange={event => setEmpty(event.currentTarget.checked)} />Bewusst leer</label>
    <button disabled={disabled || !valid}
      onClick={() => onSet({ kind: "labels", labels: empty ? [] : labels })}>Übernehmen</button>
  </>;
}

function whole(text: string): number | undefined {
  return /^\d{1,4}$/.test(text) ? Number(text) : undefined;
}

function AgeForm({ start, disabled, onSet }: FormProps) {
  const age: Age = start?.kind === "age" ? start.age : { mode: "unspecified" };
  const birthday = age.mode === "anchored" ? age.birthday : undefined;
  const [mode, setMode] = useState<Age["mode"]>(age.mode);
  const [years, setYears] = useState("years" in age ? String(age.years) : "");
  const [date, setDate] = useState(age.mode === "birth_date" ? age.birth_date
    : age.mode === "anchored" ? age.as_of_local_date : "");
  const [zone, setZone] = useState(() => "time_zone" in age ? age.time_zone
    : Intl.DateTimeFormat().resolvedOptions().timeZone);
  const [leap, setLeap] = useState<Leap>("leap_day" in age ? age.leap_day : "february_28");
  const [month, setMonth] = useState(birthday ? String(birthday.month) : "");
  const [monthDay, setMonthDay] = useState(birthday ? String(birthday.day) : "");

  function built(): Age | undefined {
    const number = whole(years);
    const time_zone = zone.trim();
    switch (mode) {
      case "unspecified": return { mode };
      case "fixed": return number === undefined ? undefined : { mode, years: number };
      case "birth_date": return date && time_zone
        ? { mode, birth_date: date, time_zone, leap_day: leap } : undefined;
      case "anchored": {
        if (number === undefined || !date || !time_zone) return undefined;
        const found: Age = { mode, years: number, as_of_local_date: date, time_zone, leap_day: leap };
        if (month === "" && monthDay === "") return found;
        const on = { month: whole(month) ?? 0, day: whole(monthDay) ?? 0 };
        return on.month >= 1 && on.month <= 12 && on.day >= 1 && on.day <= 31
          ? { ...found, birthday: on } : undefined;
      }
    }
  }
  const chosen = built();
  const dated = mode === "birth_date" || mode === "anchored";
  return <>
    <label>Alter
      <select value={mode} disabled={disabled}
        onChange={event => setMode(event.currentTarget.value as Age["mode"])}>
        {(Object.keys(ageModes) as Age["mode"][]).map(value =>
          <option key={value} value={value}>{ageModes[value]}</option>)}
      </select>
    </label>
    {(mode === "fixed" || mode === "anchored") && <label>Jahre
      <input type="text" inputMode="numeric" autoComplete="off" value={years} disabled={disabled}
        onChange={event => setYears(event.currentTarget.value)} />
    </label>}
    {dated && <>
      <label>{mode === "birth_date" ? "Geburtsdatum" : "Stichtag für dieses Alter"}
        <input type="date" autoComplete="off" value={date} disabled={disabled}
          onChange={event => setDate(event.currentTarget.value)} />
      </label>
      <label>Zeitzone
        <input type="text" autoComplete="off" value={zone} disabled={disabled}
          onChange={event => setZone(event.currentTarget.value)} />
      </label>
      <label>In Jahren ohne 29. Februar
        <select value={leap} disabled={disabled} onChange={event => setLeap(event.currentTarget.value as Leap)}>
          {(Object.keys(leaps) as Leap[]).map(value => <option key={value} value={value}>{leaps[value]}</option>)}
        </select>
      </label>
    </>}
    {mode === "anchored" && <fieldset disabled={disabled}>
      <legend>Geburtstag, falls er vom Stichtag abweicht</legend>
      <label>Tag
        <input type="text" inputMode="numeric" autoComplete="off" value={monthDay}
          onChange={event => setMonthDay(event.currentTarget.value)} />
      </label>
      <label>Monat
        <input type="text" inputMode="numeric" autoComplete="off" value={month}
          onChange={event => setMonth(event.currentTarget.value)} />
      </label>
    </fieldset>}
    <button disabled={disabled || !chosen}
      onClick={() => { if (chosen) onSet({ kind: "age", age: chosen }); }}>Übernehmen</button>
  </>;
}

function ChoiceForm({ row, start, disabled, onSet }: FormProps) {
  const initiative = row.field === "initiative";
  const names = initiative ? initiatives : anniversaries;
  const stored = start?.kind === "initiative" ? start.initiative
    : start?.kind === "anniversary" ? start.anniversary : "";
  const [chosen, setChosen] = useState(Object.hasOwn(names, stored) ? stored : "");
  return <>
    <label>{word(fieldNames, row.field)}
      <select value={chosen} disabled={disabled} onChange={event => setChosen(event.currentTarget.value)}>
        {chosen === "" && <option value="">Bitte wählen</option>}
        {Object.entries(names).map(([value, name]) => <option key={value} value={value}>{name}</option>)}
      </select>
    </label>
    <button disabled={disabled || chosen === ""} onClick={() => onSet(initiative
      ? { kind: "initiative", initiative: chosen } : { kind: "anniversary", anniversary: chosen })}>Übernehmen</button>
  </>;
}

const forms: Record<Value["kind"], (props: FormProps) => JSX.Element> = {
  text: TextForm, labels: ListForm, age: AgeForm, initiative: ChoiceForm, anniversary: ChoiceForm,
};

/** Only leads to the preview. The server checks the choice again. */
function LearningForm({ shown, disabled, onCheck }: {
  shown: Learning; disabled: boolean; onCheck: (change: Fields) => void;
}) {
  const { chosen, enabled, selectable } = shown;
  const [mode, setMode] = useState(chosen?.mode ?? "definition");
  const [picked, setPicked] = useState<string[]>(chosen?.automatic_fields ?? []);
  const automatic = selectable.filter(field => picked.includes(field));
  const modes: [string, string][] = [["definition", "Der Definition folgen"], ["off", "Aus"]];
  if (enabled) modes.push(["proposals", "Vorschläge, jede Änderung wartet auf dich"]);
  if (enabled && selectable.length) modes.push(["automatic", "Automatisch für ausgewählte Felder"]);
  const ready = modes.some(([value]) => value === mode) && (mode !== "automatic" || automatic.length > 0);
  return <>
    <fieldset disabled={disabled}>
      <legend>Lernregel wählen</legend>
      {modes.map(([value, name]) => <label key={value}>
        <input type="radio" checked={mode === value} onChange={() => setMode(value)} />{name}</label>)}
    </fieldset>
    {mode === "automatic" && enabled && selectable.length > 0 && <fieldset disabled={disabled}>
      <legend>Automatische Felder</legend>
      {selectable.map(field => <label key={field}>
        <input type="checkbox" checked={picked.includes(field)} onChange={event => {
          const on = event.currentTarget.checked;
          setPicked(old => on ? [...old, field] : old.filter(item => item !== field));
        }} />{word(fieldNames, field)}</label>)}
    </fieldset>}
    <p>{ruleEnds}</p>
    <button className="primary" disabled={disabled || !ready} onClick={() => onCheck({
      kind: "learning",
      choice: mode === "definition" ? null : { mode, automatic_fields: mode === "automatic" ? automatic : [] },
    })}>Vorschau</button>
  </>;
}

const importNames = ["identity", "personality", "user"] as const;
type ImportName = "toml" | (typeof importNames)[number];
type Chosen = { file: File; text?: string };

/** Reads the chosen files here. Nothing is sent before the button is used. */
function ImportForm({ disabled, onCheck, onBack }: {
  disabled: boolean; onCheck: (change: Fields) => void; onBack: () => void;
}) {
  const [toml, setToml] = useState(true);
  const [files, setFiles] = useState<Partial<Record<ImportName, Chosen>>>({});
  const [problem, setProblem] = useState<string>();
  const names: readonly ImportName[] = toml ? ["toml"] : importNames;
  const chosen = names.flatMap(name => files[name] ? [files[name]] : []);
  const ready = chosen.length > 0 && chosen.every(item => item.text !== undefined);

  function drop(name: ImportName, file: File, reason: string) {
    setFiles(old => old[name]?.file === file ? { ...old, [name]: undefined } : old);
    setProblem(reason);
  }
  async function choose(name: ImportName, file: File | undefined) {
    setProblem(undefined);
    setFiles(old => ({ ...old, [name]: file && { file } }));
    if (!file) return;
    const others = names.reduce((sum, other) => sum + (other === name ? 0 : files[other]?.file.size ?? 0), 0);
    // Checked before anything is read.
    if (file.size + others > DOCUMENT_BYTES) {
      drop(name, file, "Alle Dateien zusammen dürfen höchstens 28 KiB groß sein.");
      return;
    }
    try {
      const text = new TextDecoder("utf-8", { fatal: true }).decode(await file.arrayBuffer());
      if (text.trim() === "") drop(name, file, "Diese Datei ist leer.");
      else setFiles(old => old[name]?.file === file ? { ...old, [name]: { file, text } } : old);
    } catch {
      drop(name, file, "Diese Datei ist nicht als UTF-8-Text lesbar.");
    }
  }
  function submit() {
    const text = (name: ImportName) => files[name]?.text ?? null;
    onCheck(toml ? { kind: "import_toml", text: text("toml") } : {
      kind: "import_markdown", identity: text("identity"), personality: text("personality"), user: text("user"),
    });
  }
  function change(next: boolean) {
    setToml(next);
    setFiles({});
    setProblem(undefined);
  }
  return <>
    <h4>Import</h4>
    <fieldset disabled={disabled}>
      <legend>Quelle</legend>
      <label><input type="radio" checked={toml} onChange={() => change(true)} />{documents.toml}</label>
      <label><input type="radio" checked={!toml} onChange={() => change(false)} />Bis zu drei Textdokumente</label>
    </fieldset>
    {names.map(name => <div key={name}>
      <label>{word(documents, name)}
        <input type="file" disabled={disabled} accept={toml ? ".toml" : ".md,.txt,text/markdown,text/plain"}
          onChange={event => void choose(name, event.currentTarget.files?.[0])} />
      </label>
      {files[name]?.text !== undefined && <p><bdi>{files[name].file.name}</bdi> ist gelesen.</p>}
    </div>)}
    {problem && <p role="alert">{problem}</p>}
    <p>Zusammen höchstens 28 KiB. Die Vorschau zeigt Text ohne passendes Feld. Er wird nie gespeichert.</p>
    <div className="assistant-bar">
      <button className="primary" disabled={disabled || !ready} onClick={submit}>Import prüfen</button>
      <button disabled={disabled} onClick={onBack}>Zurück</button>
    </div>
  </>;
}

function save(toml: string) {
  const url = URL.createObjectURL(new Blob([toml], { type: "application/toml" }));
  const link = window.document.createElement("a");
  link.href = url;
  link.download = "persona.toml";
  link.click();
  window.setTimeout(() => URL.revokeObjectURL(url), 1_000);
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.persona_editor;
  const answer = useMemo(() => readPersona(data), [data]);
  const fresh = useFresh(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  // The last view stays behind every later answer, and so do the entries.
  const [kept, setKept] = useState<{ data: unknown; view: View }>();
  if (answer?.status === "view" && kept?.data !== data) setKept({ data, view: answer });
  const view = answer?.status === "view" ? answer : kept?.view;
  const [entries, setEntries] = useState<Entry[]>([]);
  const [open, setOpen] = useState<string>();
  const [importing, setImporting] = useState(false);
  const [reviewed, setReviewed] = useState<{ data: unknown; review: Review | LearningReview }>();
  if ((answer?.status === "review" || answer?.status === "learning_review") && reviewed?.data !== data) {
    setReviewed({ data, review: answer });
  }
  const inTime = useFresh(reviewed?.data, reviewed?.review.valid_ms);
  // These belong to exactly one answer and end with it.
  const [closed, setClosed] = useState<unknown>();
  const [agreed, setAgreed] = useState<unknown>();
  const [sent, setSent] = useState<unknown>();
  // Only the first result of a sent confirmation tells what became of it. Later
  // background reads change the notice.
  const [result, setResult] = useState<{ data: unknown; refused: boolean }>();
  if (sent !== undefined && sent === data && !busy && result?.data !== data) {
    setResult({ data, refused: state.notice === "review" });
  }
  const refused = result?.data === data && result?.refused === true;
  const [settled, setSettled] = useState<unknown>();
  if (answer?.status === "applied" && settled !== data) {
    setSettled(data);
    setImporting(false);
    setOpen(undefined);
    if (reviewed?.review.confirm.kind === "edit") setEntries([]);
  }
  const disabled = busy || session.pending;

  function send(operation: Fields, code?: string) {
    void run({ action: "domain", domain: "persona_editor", operation }, code);
  }
  const show = () => {
    setImporting(false);
    send({ op: "show" });
  };
  const history = (before: string | null) => send({ op: "history", before });
  function preview(expected: string, change: Fields) {
    send({ op: "preview", expected, change });
  }
  function put(row: Row, edit: Edit, revision: string) {
    const entry = { field: row.field, edit, before: row.value, revision };
    setEntries(old => old.some(item => item.field === row.field)
      ? old.map(item => item.field === row.field ? entry : item) : [...old, entry]);
    setOpen(undefined);
  }

  const reload = <button disabled={disabled} onClick={show}>Neu laden</button>;
  const older = <button disabled={disabled} onClick={() => history(null)}>Verlauf</button>;
  const rule = <button disabled={disabled} onClick={() => send({ op: "learning" })}>Lernregel</button>;

  if (data === undefined) return <>
    <p>Lege fest, wer deine UIA ist und wie sie mit dir umgeht.</p>
    <div className="assistant-bar"><button disabled={disabled} onClick={show}>Persönlichkeit anzeigen</button></div>
  </>;

  /** Without a confirmed answer only the user can send the same change again. */
  function unconfirmed(notSent: boolean) {
    const confirm = reviewed?.review.confirm;
    return <>
      <p role="alert">{!notSent ? outcomes.uncertain
        : "Der Code wurde nicht angenommen. Bei diesem Versuch wurde nichts gesendet."
          + (answer?.status === "renewed"
            ? " Hast du die Änderung vorher schon gesendet, prüfe zuerst den Verlauf." : "")}</p>
      {confirm && inTime && <p>Du kannst genau dieselbe Änderung mit einem neuen Code noch einmal bestätigen.
        Der Server speichert sie nur einmal.</p>}
      <div className="assistant-bar">
        {confirm && inTime && <button disabled={disabled}
          onClick={() => send({ op: "renew", confirm: confirm.raw })}>Dieselbe Änderung erneut bestätigen</button>}
        {older}{reload}
      </div>
    </>;
  }
  if (sent === data) return busy && result?.data !== data
    ? <p role="status">Die Änderung wird gespeichert …</p> : unconfirmed(refused);

  function editor(row: Row, revision: string) {
    const kind = Object.hasOwn(kinds, row.field) ? kinds[row.field] : undefined;
    if (!kind) return null;
    const entry = entries.find(item => item.field === row.field);
    if (open !== row.field) {
      return <button disabled={disabled} onClick={() => setOpen(row.field)}>Ändern</button>;
    }
    const Form = forms[kind];
    const start = entry?.edit.kind === "set" ? entry.edit.value : row.value;
    return <div role="group" aria-label={`${word(fieldNames, row.field)} ändern`}>
      <Form row={row} start={start} disabled={disabled}
        onSet={value => put(row, { kind: "set", value }, revision)} />
      {row.origin === "owner" && <button disabled={disabled}
        onClick={() => put(row, { kind: "inherit" }, revision)}>Geerbten Wert verwenden</button>}
      <button disabled={disabled} onClick={() => setOpen(undefined)}>Abbrechen</button>
    </div>;
  }

  function draft(current: View) {
    if (!entries.length) return null;
    return <section aria-label="Deine Einträge">
      <h4>Deine Einträge, noch nicht gespeichert</h4>
      <dl className="assistant-facts">
        {entries.map(entry => {
          const now = current.fields.find(row => row.field === entry.field && row.language === null);
          return <div key={entry.field}>
            <dt>{word(fieldNames, entry.field)}</dt>
            <dd>Dein Eintrag: <EditText edit={entry.edit} /></dd>
            {entry.revision !== current.revision
              && <dd>Vorher: <ValueText value={entry.before} none={origins.unset!} /></dd>}
            <dd>Jetzt: {now ? <ValueText value={now.value} none={origins.unset!} />
              : "Dieses Feld kann der Server nicht ändern."}</dd>
            <dd><button disabled={disabled}
              onClick={() => setEntries(old => old.filter(item => item.field !== entry.field))}>Eintrag entfernen</button></dd>
          </div>;
        })}
      </dl>
      <div className="assistant-bar">
        {current.writable && <button className="primary" disabled={disabled} onClick={() => preview(current.revision, {
          kind: "edit", fields: entries.map(({ field, edit }) => ({ field, edit })),
        })}>Vorschau</button>}
        <button disabled={disabled} onClick={() => setEntries([])}>Alle verwerfen</button>
      </div>
    </section>;
  }

  function current(shown: View) {
    if (importing && shown.writable) {
      return <ImportForm disabled={disabled} onBack={() => setImporting(false)}
        onCheck={change => preview(shown.revision, change)} />;
    }
    return <>
      {draft(shown)}
      <dl className="assistant-facts">
        {shown.fields.map(row => <div key={JSON.stringify([row.field, row.language])}>
          <dt><Label field={row.field} language={row.language} /></dt>
          {row.value !== null && <dd><ValueText value={row.value} none="" /></dd>}
          <dd>{word(origins, row.origin)}</dd>
          {shown.writable && row.language === null && <dd>{editor(row, shown.revision)}</dd>}
        </div>)}
      </dl>
      {shown.fields.some(row => row.language !== null)
        && <p>Sprachabhängige Werte änderst du über einen Datei-Import.</p>}
      <dl className="assistant-facts">
        <div><dt>Alter heute</dt><dd>{shown.age_years ?? unknown}</dd></div>
        <div><dt>Nächster Jahrestag</dt><dd>
          {shown.next_anniversary === null ? unknown : day(shown.next_anniversary)}</dd></div>
      </dl>
      <dl className="assistant-facts">
        <div><dt>Angelegt am</dt><dd>
          {shown.created_at === null ? unknown : <Time value={shown.created_at} />}</dd></div>
        <div><dt>Revision</dt><dd>{shown.revision}</dd></div>
      </dl>
      {!shown.writable && <>
        <p>Dieses Gerät darf hier nur lesen. Änderungen gibt der Eigentümer auf dem Server frei. Dort zuerst die
          Vorschau prüfen und den Befehl dann mit dem angezeigten --confirm-Wert wiederholen:</p>
        <code>harw uia persona --device &lt;Geräte-ID&gt; --instance &lt;Instanz&gt; remote-edit --access edit</code>
      </>}
      <div className="assistant-bar">
        {rule}{older}
        {shown.writable && <button disabled={disabled} onClick={() => setImporting(true)}>Import</button>}
        <button disabled={disabled} onClick={() => send({ op: "export" })}>Export</button>
        {reload}
      </div>
    </>;
  }
  /** A step without an effect leads back to the view with all entries. */
  const behind = () => view ? current(view) : <div className="assistant-bar">{reload}</div>;

  /** The code form belongs to the facts of the preview above it. */
  function confirmation(review: Review | LearningReview, confirm: Confirm) {
    const named = review.status === "review" && review.name_becomes_visible;
    const allowed = !named || agreed === data;
    return <div role="group" aria-label="Änderung bestätigen">
      <h4>Vorschau</h4>
      {review.status === "review" ? <ReviewFacts review={review} /> : <LearningFacts review={review} />}
      {named && <>
        <p>Alle, die diese UIA sehen können, sehen dann den neuen Namen.</p>
        <label className="assistant-recovery"><input type="checkbox" checked={agreed === data} disabled={disabled}
          onChange={event => setAgreed(event.currentTarget.checked ? data : undefined)} />
          Der neue Name darf für andere sichtbar werden</label>
      </>}
      <p>Prüfsumme <code>{confirm.handle}</code></p>
      <CodeForm review={confirm.handle} host={session.host} label="Speichern" disabled={disabled || !allowed}
        onCode={code => {
          // One confirmation per answer, whatever becomes of it.
          setSent(data);
          send({ op: "apply", confirm: confirm.raw }, code);
        }} />
    </div>;
  }

  function learning(shown: Learning) {
    const { chosen, inherited, enabled, selectable } = shown;
    return <>
      <h4>Lernregel</h4>
      <dl className="assistant-facts">
        <div><dt>Es gilt</dt><dd>{ruleText(chosen ?? inherited)}</dd>
          <dd>{chosen ? "Du hast diese Regel gewählt." : "Diese Regel folgt der installierten Definition."}</dd></div>
        <div><dt>Regel der installierten Definition</dt><dd>{ruleText(inherited)}</dd></div>
      </dl>
      {!enabled ? <p>Die installierte Definition verbietet das Lernen. Keine Wahl ändert das.</p>
        : <p>{selectable.length ? ruleNeeds : "Hier kann kein Feld automatisch lernen."}</p>}
      {shown.writable ? <LearningForm key={shown.revision} shown={shown} disabled={disabled}
        onCheck={change => preview(shown.revision, change)} /> : <p>Dieses Gerät darf hier nur lesen.</p>}
      <div className="assistant-bar">
        <button disabled={disabled} onClick={() => setClosed(data)}>Zurück</button>
        {older}
      </div>
    </>;
  }

  function body(shown: Answer): ReactNode {
    switch (shown.status) {
      case "view": return <>
        {shown.conflict && <p role="alert">Die Persönlichkeit hat sich auf dem Server geändert. Diese Änderung wurde
          nicht gespeichert. Vergleiche deine Einträge mit dem aktuellen Stand und prüfe sie erneut.</p>}
        {!fresh && <p role="status">Dieser Stand ist nicht mehr ganz aktuell. Vor jeder Änderung prüft der Server ihn
          erneut.</p>}
        {current(shown)}
      </>;
      case "history": return <>
        <h4>Verlauf</h4>
        {!shown.rows.length && <p>Keine Einträge</p>}
        {shown.rows.map(row => <article key={row.revision}>
          <h5>Revision {row.revision}{row.revision === shown.revision && " · Aktuell"}</h5>
          <p>{word(sources, row.source)}{row.restored_revision !== null && ` aus Revision ${row.restored_revision}`}
            {" · "}{row.recorded_at === null ? "Zeit nicht aufgezeichnet" : <Time value={row.recorded_at} />}</p>
          <Differences changes={row.changes} learned={row.learned_changes} />
          {row.learned_value_forgotten && <p>Ein gelernter Wert wurde vergessen und wird nicht mehr angezeigt.</p>}
          {row.receipt !== null && <p>Beleg <code>{row.receipt}</code></p>}
          {shown.writable && row.revision !== shown.revision && <button disabled={disabled}
            onClick={() => preview(shown.revision, { kind: "restore", revision: row.revision })}>
            Diesen Stand wiederherstellen
          </button>}
        </article>)}
        <div className="assistant-bar">
          {shown.next !== null && <button disabled={disabled} onClick={() => history(shown.next)}>Ältere Einträge</button>}
          <button disabled={disabled} onClick={show}>Aktueller Stand</button>
        </div>
      </>;
      case "learning": return learning(shown);
      case "review": case "learning_review": return !fresh ? <>
        <p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gespeichert.</p>
        {behind()}
      </> : <>
        {confirmation(shown, shown.confirm)}
        <div className="assistant-bar">
          <button disabled={disabled} onClick={() => setClosed(data)}>Zurück</button>
        </div>
      </>;
      case "renewed": return fresh && reviewed?.review.confirm.handle === shown.confirm.handle ? <>
        <p>Das ist genau dieselbe Änderung wie zuvor. Der Server speichert sie nur einmal.</p>
        {confirmation(reviewed.review, shown.confirm)}
        <div className="assistant-bar">{older}{reload}</div>
      </> : <>
        <p role="status">{outcomes.expired}</p>
        {behind()}
      </>;
      case "applied": return <>
        <p role="status">{shown.replayed ? "Diese Änderung war bereits gespeichert" : "Die Änderung ist gespeichert"}
          {" "}als Revision {shown.revision}.</p>
        <p>Beleg <code>{shown.receipt}</code></p>
        <p>Nach einer Namensänderung wählst du die UIA erneut aus.</p>
        <div className="assistant-bar">{older}{reload}</div>
      </>;
      case "exported": return <>
        <p>Der Export ist bereit. Er enthält persönliche Angaben.</p>
        <ul>
          <li>Gelernte Werte sind nicht enthalten.</li>
          <li>Bewusst leere Listen sind nicht enthalten.</li>
        </ul>
        <p>Prüfsumme <code>{shown.digest}</code></p>
        <div className="assistant-bar">
          <button className="primary" onClick={() => save(shown.toml)}>Datei speichern</button>
          <button disabled={disabled} onClick={() => setClosed(data)}>Zurück</button>
        </div>
      </>;
      case "refused": return <>
        <p role="alert">{shown.field !== null && `${word(fieldNames, shown.field)}: `}{word(reasons, shown.reason)}
          {" "}Es wurde nichts gespeichert.</p>
        {behind()}
      </>;
      case "uncertain": return unconfirmed(false);
      default: return <>
        <p role="status">{outcomes[shown.status]}</p>
        {behind()}
      </>;
    }
  }

  if (!answer) return <>
    <p role="alert">Die Antwort konnte nicht gelesen werden.</p>
    <div className="assistant-bar">{older}{reload}</div>
  </>;
  return <>{closed === data ? behind() : body(answer)}</>;
}

// Entries for one assistant never reach another one.
function PersonaEditor(props: SlotProps): JSX.Element {
  return <Panel key={props.session.selection} {...props} />;
}

export const personaEditor: Slot = { section: { label: "Identität und Persönlichkeit", View: PersonaEditor } };
