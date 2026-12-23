import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isProjectThread, isToken, type Message } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// What the assistant has learned, and the ways to correct, forget, pin or
// pause it. Every change is previewed first. One that only takes something
// away is confirmed here, every other one with a code of the enrolled device.
// A change without an answer is only sent again when the user asks for it, and
// then unchanged. A permission for learned values is never widened here. A lesson is only shared
// after a review of its exact text and of every assistant that may read it. The
// only automatic mode that starts here is the bounded one of a note field.

type Place = { field: string; scope: string };
type Evidence = { source: string; observed_at: string | null; message: string | null };
type Permission = {
  sources: string[]; interval_seconds: number; remaining: number; expires_at: string | null; until_revoked: boolean;
  // The exact end, which a change of another limit returns unchanged.
  expires_raw: string; expired: boolean; allow_model: boolean; allow_remote_review: boolean;
};
type Field = { field: string; ceiling: string; owner_set: boolean; pinned: boolean };
type Row = { slot: Place; mode: string; policy: Permission | null; last_check: string | null; incomplete: boolean };
type Preference = {
  slot: Place; value: string; reference: string; explicit: boolean; evidence: Evidence | null; sensitivity: string;
  valid_until: string | null;
};
type Check = {
  id: string; slot: Place; state: string; reason: string | null; evidence: Evidence | null;
  checked_at: string | null; before: string; after: string; receipt: string | null;
};
type Note = {
  id: string; field: string; text: string; reason: string; sources: string[]; assertion: string; scope: string;
  project: string | null; confidence: string | null; observed_at: string | null; valid_until: string | null;
  expired: boolean; sensitivity: string; for_model: boolean; state: string; shareable: boolean;
};
type NoteMode = { remaining: number; expires_at: string; for_model: boolean; sensitivity: string };
type NoteField = {
  field: string; built_in: boolean; subject: string; max_chars: number; max_entries: number; used: number;
  max_days: number | null; sensitivity: string; proposals: boolean; automatic_allowed: boolean;
  automatic: NoteMode | null;
};
type NoteChange =
  | { kind: "accept" | "reject" | "remove" }
  | { kind: "add"; field: string; replaces: boolean }
  | { kind: "automatic" | "stop_automatic"; field: string };
type Destination = { space: string; until: string | null; readers: string[]; reader_count: number };
type Reader = { instance: string; state: string; provider: string | null; model: string | null };
type Copy = {
  space: string; fact: string; revision: number; updated: string; text: string | null; state: string;
};
type Change =
  | { kind: "pause" | "resume" }
  | { kind: "pin" | "unpin"; field: string }
  | { kind: "set_manual" | "forget"; slot: Place }
  | { kind: "correct"; slot: Place; value: string }
  | { kind: "configure"; slot: Place; interval_seconds: number; budget: number; expires_at: string }
  | { kind: "conversation"; remember: boolean }
  | { kind: "share"; space: string }
  | { kind: "unshare"; space: string };
// The bridge gets this back unchanged. Only the handle is read.
type Confirm = { raw: Record<string, unknown>; handle: string };
type View = {
  // `thread` is null for the main conversation.
  status: "view"; thread: string | null; valid_ms: number; writable: boolean; conflict: boolean; generation: string;
  checked_at: string; paused: boolean; pending: number; remembered: boolean | null;
  fields: Field[]; slots: Row[]; preferences: Preference[];
};
type Review = {
  status: "review"; valid_ms: number; change: Change; narrows: boolean; discards: number; values_removed: number;
  confirm: Confirm;
};
type ShareReview = {
  status: "share_review"; valid_ms: number; change: Change; narrows: boolean; space: string; text: string | null;
  readers: Reader[]; until: string | null; sources: string[]; replaces: boolean; duplicate: boolean; confirm: Confirm;
};
type NoteReview = {
  status: "note_review"; valid_ms: number; change: NoteChange; narrows: boolean; effect: string; note: Note | null;
  replaces: Note | null; mode: NoteMode | null; confirm: Confirm;
};
type Notes = {
  status: "notes"; valid_ms: number; writable: boolean; generation: string; checked_at: string; rows: Note[];
  // null means unknown, and then nothing can be changed here.
  fields: NoteField[] | null; automatic: string[] | null; next: number | null;
};
type Sharing = {
  status: "sharing"; valid_ms: number; writable: boolean; generation: string; destinations: Destination[];
  copies: Copy[]; next: number | null;
};
const plain = [
  "invalid", "unchanged", "protected", "conflict", "expired", "uncertain", "unavailable", "notes_unavailable",
  "sharing_unavailable", "thread_refused",
] as const;
type Plain = (typeof plain)[number];
type Answer =
  | View | Review | ShareReview | NoteReview | Notes | Sharing
  | { status: "activity"; valid_ms: number; generation: string; rows: Check[]; next: number | null }
  | { status: "renewed"; valid_ms: number; confirm: Confirm }
  | { status: "applied"; receipt: string; replayed: boolean }
  | { status: "shared"; withdrawn: boolean; receipt: string; replayed: boolean }
  | { status: "refused" | "note_refused"; reason: string }
  | { status: Plain };

/** One field and scope with everything the server has told about it. */
type Entry = { slot: Place; field?: Field; row?: Row; preference?: Preference };

/** Entries for one note change. They stay in this view until the change is applied. */
type Draft = {
  kind: "accept" | "add" | "automatic"; field: string; max_chars: number;
  // The note that is accepted or replaced.
  note: Note | null; text: string; reason: string; budget: string; days: string;
  // null keeps the stored value or uses the one of the field.
  for_model: boolean | null; sensitivity: string | null;
};

// Offered steps to a narrower permission. The server decides again.
const CHECKS = [1, 2, 4, 8, 16, 32];
const INTERVALS = [3_600, 21_600, 86_400];
const ENDS = [3_600, 86_400, 604_800, 2_592_000];
const unsupported = "Nicht unterstützt";
const untimed = "Zeit nicht aufgezeichnet";

const fieldNames: Record<string, string> = {
  communication_style: "Kommunikationsstil", interests: "Interessen", self_description: "Selbstbeschreibung",
  working_style: "Arbeitsstil",
};
const scopes: Record<string, string> = {
  instance: "überall", converse: "in Gesprächen", explain: "in Erklärungen",
  explore_idea: "beim Erkunden von Ideen", draft: "in Entwürfen", plan: "in Plänen",
};
const values: Record<string, string> = {
  concise: "knapp", detailed: "ausführlich", conversational: "gesprächig", formal: "förmlich", music: "Musik",
  science: "Wissenschaft", literature: "Literatur", art: "Kunst",
  verified_checkpoint: "arbeitet mit geprüften Zwischenständen", evidence_first: "sucht zuerst nach Belegen",
  attempt_aware: "berücksichtigt frühere Versuche",
};
// Values from verified work can never be corrected here.
const choices: Record<string, readonly string[]> = {
  communication_style: ["concise", "detailed", "conversational", "formal"],
  interests: ["music", "science", "literature", "art"],
};
const modes: Record<string, string> = { manual: "manuell", propose: "Vorschläge", automatic: "automatisch" };
const sources: Record<string, string> = { owner_messages: "deine Nachrichten", verified_work: "geprüfte Arbeit" };
const sensitivities: Record<string, string> = {
  unspecified: "unbekannt", normal: "normal", sensitive: "sensibel",
};
const states: Record<string, string> = {
  running: "Wartet oder läuft", completed: "Abgeschlossen", no_change: "Keine Änderung", blocked: "Blockiert",
  failed: "Fehlgeschlagen",
};
const noteFields: Record<string, string> = {
  personality_profile: "Persönlichkeit", identity_narrative: "Identität", user_understanding: "Bild von dir",
  strengths: "Stärken", limitations: "Grenzen", lessons_learned: "Lehre aus der Arbeit",
  development_goals: "Entwicklungsziele", open_questions: "Offene Fragen", current_focus: "Aktueller Schwerpunkt",
  shared_history: "Gemeinsame Geschichte", cooperation_preferences: "Zusammenarbeit",
};
const noteStates: Record<string, string> = { proposed: "wartet auf deine Entscheidung", active: "angenommen" };
const assertions: Record<string, string> = {
  stated: "Direkt gesagt", observed: "Beobachtet", guess: "Eine Vermutung, nicht bestätigt",
};
const noteSources: Record<string, string> = {
  owner_entry: "deine eigene Eingabe", owner_message: "deine Nachricht", verified_work: "geprüfte Arbeit",
};
const confidences: Record<string, string> = { low: "niedrig", medium: "mittel", high: "hoch" };
const readerStates: Record<string, string> = {
  active: "Aktiv", expired: "Abgelaufen", paused: "Assistent pausiert", unavailable: "Assistent nicht verfügbar",
  model_changed: "Assistent nutzt ein anderes Modell",
};
const NOTE_CHARS = 400;
const REASON_CHARS = 200;
const MODE_NOTES = 64;
const MODE_DAYS = 90;
const noteSubjects: Record<string, string> = {
  assistant: "über die UIA", user: "über dich", interaction: "über die Zusammenarbeit",
};
// None of these claims that the model reads a note.
const noteEffects: Record<string, string> = {
  removed: "Die Notiz wird entfernt und wirkt nicht mehr.",
  owner_only: "Das Modell erhält diese Notiz nicht.",
  unclassified: "Diese Notiz ist für das Modell gedacht, aber nicht als normal eingestuft. Deshalb erhält das Modell "
    + "sie nicht.",
  project: "Diese Notiz gehört zu einem Projekt. Deshalb erhält das Modell sie nicht.",
  when_disclosed: "Das Modell darf diese Notiz lesen, wenn auch ihr Feld freigegeben ist.",
};
const noteRefusals: Record<string, string> = {
  unknown_note: "Diese Notiz gibt es nicht mehr, oder sie wartet nicht mehr auf dich.",
  unknown_field: "Dieses Notizfeld gibt es nicht.",
  text: "Der Text oder die Begründung ist leer, zu lang oder keine einfache Zeile.",
  screened: "Der Text sieht nach privaten Zugangsdaten oder nach einer Anweisung aus.",
  terms: "Bereich, Zeit oder Sensibilität passen nicht zu diesem Feld.",
  no_room: "In diesem Feld ist kein Platz für eine weitere Notiz. Entferne oder ersetze zuerst eine.",
  source_excluded: "Das Gespräch oder eine Nachricht hinter dieser Notiz ist ausgenommen, oder der Zustand ist "
    + "unbekannt.",
  not_permitted: "Die Lernregel dieser UIA erlaubt das nicht. Du kannst die Regel unter „Identität und "
    + "Persönlichkeit“ prüfen.",
  outside_time: "Die Notiz ist abgelaufen, oder das Ende passt nicht.",
  not_supported: "Dieses Feld kann keine Notizen automatisch übernehmen.",
  owner_set: "Du hast dieses Feld selbst festgelegt.", pinned: "Das Feld ist angeheftet.",
  paused: "Das Lernen ist pausiert.",
};
const automaticRule = "Als Beleg zählen nur deine eigenen Nachrichten, nie Ergebnisse von Arbeit. Jede solche Notiz ist "
  + "eine Vermutung mit niedriger Sicherheit und wird als automatisch markiert. Du kannst sie prüfen oder entfernen.";
const causes: Record<string, string> = {
  rejected: "der Vorschlag wurde abgelehnt", inconclusive: "kein eindeutiges Ergebnis",
  model_declined: "das Modell hat es nicht bestätigt", model_unavailable: "das Modell war nicht verfügbar",
  budget_used: "keine Prüfungen mehr übrig", expired: "die Zeit ist abgelaufen", pinned: "das Feld ist angeheftet",
  not_remembered: "das Gespräch ist ausgenommen, oder sein Zustand ist unbekannt",
};
const refusals: Record<string, string> = {
  not_permitted: "Dieses Gerät hat keine passende Freigabe.", owner_set: "Du hast dieses Feld selbst festgelegt.",
  pinned: "Das Feld ist angeheftet.", paused: "Das Lernen ist pausiert.",
  outside_time: "Die Freigabe ist abgelaufen, das Ende passt nicht, oder die nächste Prüfung ist noch nicht fällig.",
  not_supported: "Der Server unterstützt diese Änderung nicht.",
  not_shareable: "Nur eine bestätigte, gültige Lehre ohne Projekt und sensiblen Inhalt lässt sich teilen, und ihr Text "
    + "darf keine Zugangsdaten und keine Anweisung enthalten.",
  source_excluded: "Das Gespräch hinter dieser Lehre ist ausgenommen, oder sein Zustand ist unbekannt.",
  no_destination: "Diese UIA darf im Moment keine Lehren in diesen geteilten Speicher schreiben.",
  destination_changed: "Der geteilte Speicher, seine Empfänger oder die Kopie können sich geändert haben. Sieh dir den "
    + "aktuellen Stand an und prüfe erneut.",
};
const conflict = "Der Lernstand hat sich inzwischen geändert. Prüfe den aktuellen Stand, bevor du es noch einmal "
  + "versuchst.";
const outcomes: Record<Plain, string> = {
  invalid: "Diese Änderung ist nicht möglich. Lade den aktuellen Stand.",
  unchanged: "Das gilt bereits.",
  protected: "Dieses Gerät darf hier nur lesen.",
  conflict,
  expired: "Die Zeit für diese Bestätigung ist abgelaufen. Prüfe den aktuellen Stand.",
  uncertain: "Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein. Prüfe den aktuellen Stand.",
  unavailable: "Der Server bietet diese Ansicht nicht an, oder dieses Gerät ist kein Eigentümergerät mit dauerhaftem "
    + "Zugang. Vorschläge kannst du weiterhin über „Lernvorschläge“ oben in der Verwaltung prüfen.",
  notes_unavailable: "Die Notizen sind auf diesem Server im Moment nicht verfügbar. Das heißt nicht, dass es keine "
    + "gibt.",
  sharing_unavailable: "Die geteilten Speicher sind auf diesem Server im Moment nicht verfügbar. Es ist unbekannt, was "
    + "dort geteilt ist.",
  thread_refused: "Der Server unterstützt das für dieses Gespräch nicht. Vielleicht ist er dafür zu alt. Das "
    + "Hauptgespräch ist nicht betroffen.",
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
// A member that a change leaves out does not arrive at all.
function given<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === undefined ? null : maybe(value, read);
}
function list<T>(value: unknown, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= 256);
  return value.map(read);
}

function readPlace(value: unknown): Place {
  const slot = fields(value);
  return { field: filled(slot.field), scope: filled(slot.scope) };
}

function readEvidence(value: unknown): Evidence {
  const row = fields(value);
  return {
    source: filled(row.source), observed_at: maybe(row.observed_at, date), message: maybe(row.message, filled),
  };
}

function readPermission(value: unknown): Permission {
  const row = fields(value);
  const found: Permission = {
    sources: list(row.sources, filled), interval_seconds: count(row.interval_seconds, 86_400),
    remaining: count(row.remaining, 64), expires_at: maybe(row.expires_at, date),
    until_revoked: flag(row.until_revoked), expires_raw: date(row.expires_raw), expired: flag(row.expired),
    allow_model: flag(row.allow_model), allow_remote_review: flag(row.allow_remote_review),
  };
  check(found.until_revoked === (found.expires_at === null));
  return found;
}

function readField(value: unknown): Field {
  const row = fields(value);
  return {
    field: filled(row.field), ceiling: filled(row.ceiling), owner_set: flag(row.owner_set), pinned: flag(row.pinned),
  };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    slot: readPlace(row.slot), mode: filled(row.mode), policy: maybe(row.policy, readPermission),
    last_check: maybe(row.last_check, date), incomplete: flag(row.incomplete),
  };
}

function readPreference(value: unknown): Preference {
  const row = fields(value);
  return {
    slot: readPlace(row.slot), value: filled(row.value), reference: filled(row.reference),
    explicit: flag(row.explicit), evidence: maybe(row.evidence, readEvidence), sensitivity: filled(row.sensitivity),
    valid_until: maybe(row.valid_until, date),
  };
}

function readCheck(value: unknown): Check {
  const row = fields(value);
  return {
    id: filled(row.id), slot: readPlace(row.slot), state: filled(row.state), reason: maybe(row.reason, filled),
    evidence: maybe(row.evidence, readEvidence), checked_at: maybe(row.checked_at, date),
    before: digits(row.before), after: digits(row.after), receipt: maybe(row.receipt, filled),
  };
}

function readNote(value: unknown): Note {
  const row = fields(value);
  const found: Note = {
    id: filled(row.id), field: filled(row.field), text: filled(row.text), reason: filled(row.reason),
    sources: list(row.sources, filled), assertion: filled(row.assertion), scope: filled(row.scope),
    project: maybe(row.project, filled), confidence: maybe(row.confidence, filled),
    observed_at: maybe(row.observed_at, date), valid_until: maybe(row.valid_until, date), expired: flag(row.expired),
    sensitivity: filled(row.sensitivity), for_model: flag(row.for_model), state: filled(row.state),
    shareable: flag(row.shareable),
  };
  check(found.sources.length > 0 && !(found.expired && (found.valid_until === null || found.shareable)));
  return found;
}

function readNoteMode(value: unknown): NoteMode {
  const mode = fields(value);
  return {
    remaining: count(mode.remaining, MODE_NOTES), expires_at: date(mode.expires_at), for_model: flag(mode.for_model),
    sensitivity: filled(mode.sensitivity),
  };
}

function readNoteField(value: unknown): NoteField {
  const row = fields(value);
  return {
    field: filled(row.field), built_in: flag(row.built_in), subject: filled(row.subject),
    max_chars: count(row.max_chars, 65_535), max_entries: count(row.max_entries, 255), used: count(row.used, 65_535),
    max_days: maybe(row.max_days, days => count(days, 65_535)), sensitivity: filled(row.sensitivity),
    proposals: flag(row.proposals), automatic_allowed: flag(row.automatic_allowed),
    automatic: maybe(row.automatic, readNoteMode),
  };
}

function readNoteChange(value: unknown): NoteChange {
  const outer = fields(value);
  check(outer.kind === "note");
  const change = fields(outer.change);
  const { kind } = change;
  switch (kind) {
    case "accept": case "reject": case "remove": return { kind };
    case "add": return { kind, field: filled(change.field), replaces: given(change.replaces, filled) !== null };
    case "automatic": case "stop_automatic": return { kind, field: filled(change.field) };
    default: throw Error();
  }
}

function readDestination(value: unknown): Destination {
  const row = fields(value);
  const found: Destination = {
    space: filled(row.space), until: maybe(row.until, date), readers: list(row.readers, filled),
    reader_count: count(row.reader_count, 65_535),
  };
  check(found.reader_count >= found.readers.length);
  return found;
}

function readReader(value: unknown): Reader {
  const row = fields(value);
  return {
    instance: filled(row.instance), state: filled(row.state), provider: maybe(row.provider, filled),
    model: maybe(row.model, filled),
  };
}

function readCopy(value: unknown): Copy {
  const row = fields(value);
  return {
    space: filled(row.space), fact: filled(row.fact), revision: count(row.revision, Number.MAX_SAFE_INTEGER),
    updated: date(row.updated), text: maybe(row.text, filled), state: filled(row.state),
  };
}

function readChange(value: unknown): Change {
  const change = fields(value);
  const { kind } = change;
  switch (kind) {
    case "pause": case "resume": return { kind };
    case "pin": case "unpin": return { kind, field: filled(change.field) };
    case "set_manual": case "forget": return { kind, slot: readPlace(change.slot) };
    case "correct": return { kind: "correct", slot: readPlace(change.slot), value: filled(change.value) };
    case "configure": return {
      kind: "configure", slot: readPlace(change.slot), interval_seconds: count(change.interval_seconds, 86_400),
      budget: count(change.budget, 64), expires_at: date(change.expires_at),
    };
    case "conversation": return { kind: "conversation", remember: flag(change.remember) };
    case "share": return { kind, space: filled(change.space) };
    case "unshare": {
      // The confirmation repeats this number, so it must be exact.
      count(change.revision, Number.MAX_SAFE_INTEGER);
      return { kind, space: filled(change.space) };
    }
    default: throw Error();
  }
}

function readConfirm(value: unknown): Confirm {
  const raw = fields(value);
  return { raw, handle: token(raw.handle) };
}

function same(a: Place, b: Place): boolean {
  return a.field === b.field && a.scope === b.scope;
}
function distinct(slots: Place[]): boolean {
  return slots.every((slot, index) => !slots.slice(0, index).some(other => same(slot, other)));
}

/** `undefined` means unreadable. This never throws. */
export function readLearning(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const simple = plain.find(status => status === answer.status);
    if (simple) return { status: simple };
    switch (answer.status) {
      case "view": {
        const found: View = {
          status: "view", thread: maybe(answer.thread, filled), valid_ms: count(answer.valid_ms, 90_000),
          writable: flag(answer.writable),
          conflict: flag(answer.conflict), generation: digits(answer.generation), checked_at: date(answer.checked_at),
          paused: flag(answer.paused), pending: count(answer.pending, 65_535),
          remembered: maybe(answer.remembered, flag), fields: list(answer.fields, readField),
          slots: list(answer.slots, readRow), preferences: list(answer.preferences, readPreference),
        };
        check(new Set(found.fields.map(row => row.field)).size === found.fields.length);
        check(distinct(found.slots.map(row => row.slot)) && distinct(found.preferences.map(row => row.slot)));
        return found;
      }
      case "activity": return {
        status: "activity", valid_ms: count(answer.valid_ms, 90_000), generation: digits(answer.generation),
        rows: list(answer.rows, readCheck), next: maybe(answer.next, value => count(value, 65_535)),
      };
      case "review": {
        const found: Review = {
          status: "review", valid_ms: count(answer.valid_ms, 90_000), change: readChange(answer.change),
          narrows: flag(answer.narrows), discards: count(answer.discards, 65_535),
          values_removed: count(answer.values_removed, 65_535), confirm: readConfirm(answer.confirm),
        };
        // This review names neither a text nor a recipient.
        check(!("space" in found.change));
        return found;
      }
      case "share_review": {
        const found: ShareReview = {
          status: "share_review", valid_ms: count(answer.valid_ms, 90_000), change: readChange(answer.change),
          narrows: flag(answer.narrows), space: filled(answer.space), text: maybe(answer.text, filled),
          readers: list(answer.readers, readReader), until: maybe(answer.until, date),
          sources: list(answer.sources, filled), replaces: flag(answer.replaces), duplicate: flag(answer.duplicate),
          confirm: readConfirm(answer.confirm),
        };
        const { change, text, space, narrows, sources } = found;
        // Nobody confirms a text that is not shown.
        check(change.kind === "unshare" ? narrows
          : change.kind === "share" && !narrows && text !== null && sources.length > 0);
        check("space" in change && change.space === space);
        return found;
      }
      case "note_review": {
        const found: NoteReview = {
          status: "note_review", valid_ms: count(answer.valid_ms, 90_000), change: readNoteChange(answer.change),
          narrows: flag(answer.narrows), effect: filled(answer.effect), note: maybe(answer.note, readNote),
          replaces: maybe(answer.replaces, readNote), mode: maybe(answer.mode, readNoteMode),
          confirm: readConfirm(answer.confirm),
        };
        const { change } = found;
        check(found.narrows === (found.effect === "removed"));
        // Nobody confirms a note or a mode that is not shown.
        switch (change.kind) {
          case "add":
            check(found.note !== null && change.replaces === (found.replaces !== null));
            break;
          case "automatic": check(found.mode !== null); break;
          case "stop_automatic": break;
          default: check(found.note !== null);
        }
        return found;
      }
      case "notes": {
        const found: Notes = {
          status: "notes", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          generation: digits(answer.generation), checked_at: date(answer.checked_at),
          rows: list(answer.rows, readNote), fields: maybe(answer.fields, rows => list(rows, readNoteField)),
          automatic: maybe(answer.automatic_notes, ids => list(ids, filled)),
          next: maybe(answer.next, value => count(value, 65_535)),
        };
        check(new Set(found.rows.map(row => row.id)).size === found.rows.length);
        // Both come from one answer and are known or unknown together.
        check((found.fields === null) === (found.automatic === null));
        if (found.fields) check(new Set(found.fields.map(row => row.field)).size === found.fields.length);
        return found;
      }
      case "sharing": {
        const found: Sharing = {
          status: "sharing", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          generation: digits(answer.generation), destinations: list(answer.destinations, readDestination),
          copies: list(answer.copies, readCopy), next: maybe(answer.next, value => count(value, 65_535)),
        };
        check(new Set(found.destinations.map(row => row.space)).size === found.destinations.length);
        return found;
      }
      case "shared": return {
        status: "shared", withdrawn: flag(answer.withdrawn), receipt: filled(answer.receipt),
        replayed: flag(answer.replayed),
      };
      case "renewed": return {
        status: "renewed", valid_ms: count(answer.valid_ms, 90_000), confirm: readConfirm(answer.confirm),
      };
      case "applied": return {
        status: "applied", receipt: filled(answer.receipt), replayed: flag(answer.replayed),
      };
      case "refused": return { status: "refused", reason: filled(answer.reason) };
      case "note_refused": return { status: "note_refused", reason: filled(answer.reason) };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** Everything about one place, even if the server sent only a part of it. */
function entries(view: View): Entry[] {
  const slots = view.slots.map(row => row.slot);
  const alone = view.preferences.map(row => row.slot).filter(slot => !slots.some(other => same(slot, other)));
  return [...slots, ...alone].map(slot => ({
    slot, field: view.fields.find(row => row.field === slot.field),
    row: view.slots.find(row => same(row.slot, slot)),
    preference: view.preferences.find(row => same(row.slot, slot)),
  }));
}

/** The permission that this device may narrow. The server checks it again. */
function limitable(view: View, { slot, field, row }: Entry): Permission | undefined {
  const policy = row?.policy;
  return view.writable && !view.paused && policy && row?.mode === "propose" && policy.allow_remote_review
    && !policy.allow_model && Object.hasOwn(choices, slot.field) && policy.remaining > 0 && !policy.expired
    && field && !field.pinned && !field.owner_set && field.ceiling !== "manual" ? policy : undefined;
}

// The server decides with the choice of the main conversation, which is unknown while another one is open.
function correctable(view: View, entry: Entry): boolean {
  return limitable(view, entry) !== undefined && entry.preference !== undefined && view.thread === null
    && view.remembered === true;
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

function Time({ value }: { value: string }) {
  return <time dateTime={value}>
    {new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
  </time>;
}

/** A unit that divides the time exactly. */
function duration(seconds: number): string {
  if (seconds > 86_400 && seconds % 86_400 === 0) return `${seconds / 86_400} Tagen`;
  if (seconds >= 3_600 && seconds % 3_600 === 0) return `${seconds / 3_600} h`;
  if (seconds >= 60 && seconds % 60 === 0) return `${seconds / 60} min`;
  return `${seconds} s`;
}

function placeName(slot: Place): string {
  return `${word(fieldNames, slot.field)}, ${word(scopes, slot.scope)}`;
}

function End({ value, open }: { value: string; open: boolean }) {
  return open ? "gilt, bis du sie widerrufst" : <Time value={value} />;
}

/** The text appears only if this page already shows the message. */
function EvidenceText({ evidence, messages }: { evidence: Evidence | null; messages?: Message[] }) {
  if (evidence === null) return "Beleg: Herkunft nicht aufgezeichnet";
  const message = evidence.message === null ? undefined : messages?.find(item => item.id === evidence.message);
  return <>Beleg: {word(sources, evidence.source)}
    {" · "}{evidence.observed_at === null ? untimed : <Time value={evidence.observed_at} />}
    {message && <>{" · "}<bdi>{message.text}</bdi>{message.truncated && " …"}</>}</>;
}

function subject(change: Change): string {
  switch (change.kind) {
    case "pause": return "Lernen pausieren";
    case "resume": return "Lernen fortsetzen";
    case "pin": return `Anheften: ${word(fieldNames, change.field)}`;
    case "unpin": return `Lösen: ${word(fieldNames, change.field)}`;
    case "set_manual": return `Auf manuell umstellen: ${placeName(change.slot)}`;
    case "forget": return `Gelernten Wert vergessen: ${placeName(change.slot)}`;
    case "correct": return `Gelernten Wert korrigieren: ${placeName(change.slot)}`;
    case "configure": return `Freigabe einschränken: ${placeName(change.slot)}`;
    case "conversation": return change.remember
      ? "Dieses Gespräch wieder einbeziehen" : "Dieses Gespräch ausnehmen";
    case "share": return "Genau dieser Text verlässt diesen Assistenten";
    case "unshare": return "Diese Kopie wird zurückgenommen";
  }
}

function effect(change: Change, discards: number): string {
  switch (change.kind) {
    case "pause": return "Es finden keine Prüfungen mehr statt. Gelernte Werte und wartende Nachrichten bleiben.";
    case "resume": return "Die Prüfungen laufen im Rahmen der bestehenden Freigaben weiter.";
    case "pin": return "Das Lernen ändert dieses ganze Feld nicht mehr, in keinem Bereich. Deine eigenen Änderungen "
      + "bleiben möglich.";
    case "unpin": return "Das Lernen darf dieses Feld im Rahmen der bestehenden Freigaben wieder ändern.";
    case "set_manual": return "Die Lernfreigabe und die wartenden Nachrichten dieses Bereichs werden entfernt. Der "
      + "gelernte Wert bleibt. Dieses Gerät kann das Lernen hier nicht wieder einschalten.";
    case "forget": return "Der gelernte Wert wird entfernt, auch aus wiederherstellbaren Versionen. Die Lernfreigabe "
      + "und die wartenden Nachrichten dieses Bereichs werden ebenfalls entfernt. Die ursprüngliche Nachricht bleibt "
      + "im Gespräch. Dieses Gerät kann das Lernen hier nicht wieder einschalten.";
    case "correct": return "Der gelernte Wert wird ersetzt. Ältere wartende Nachrichten dieses Bereichs werden "
      + "verworfen.";
    case "configure": return "Die Freigabe wird enger. Dieses Gerät kann sie nicht wieder erweitern.";
    case "conversation": return change.remember
      ? "Aus diesem Gespräch darf im Rahmen der bestehenden Freigaben wieder gelernt werden, und es darf wieder "
        + "zusammengefasst werden. Gelöschtes kommt nicht zurück. Eine spätere Zusammenfassung kann auch Nachrichten "
        + "aus der ausgenommenen Zeit umfassen."
      : `Dieses Gespräch wird vom Lernen und vom Gedächtnis ausgenommen. Jetzt gelöscht: ${discards} wartende `
        + "Lernnachrichten und die gespeicherte Zusammenfassung dieses Gesprächs, falls es eine gibt. Es bleiben: die "
        + "Nachrichten selbst, bereits gelernte Werte und bereits gespeicherte Fakten. Danach wird aus diesem Gespräch "
        + "nichts Neues gelernt, zusammengefasst oder gespeichert.";
    case "share": return "Assistenten, die das Leserecht später erhalten, sehen den Text ebenfalls. Die Begründung und "
      + "das Gespräch werden nicht gesendet. Du kannst die Kopie jederzeit zurücknehmen.";
    case "unshare": return "Die Kopie wird aus dem geteilten Speicher entfernt, der nächste Abruf findet sie dort nicht "
      + "mehr. Bereits damit gegebene Antworten werden nicht rückgängig gemacht. Deine Notiz bleibt.";
  }
}

/** The whole effect. The server has previewed it for exactly this view. */
function ReviewFacts({ review, view }: { review: Review; view?: View }) {
  const { change } = review;
  const entry = "slot" in change && view ? entries(view).find(item => same(item.slot, change.slot)) : undefined;
  const learned = entry?.preference && word(values, entry.preference.value);
  const policy = entry?.row?.policy;
  return <>
    <h5>{subject(change)}</h5>
    <p>{effect(change, review.discards)}</p>
    <dl className="assistant-facts">
      {change.kind === "correct" && <div><dt>Gelernter Wert</dt>
        <dd>Vorher: {learned ?? "unbekannt"}</dd><dd>Danach: {word(values, change.value)}</dd></div>}
      {(change.kind === "forget" || change.kind === "set_manual") && learned
        && <div><dt>Gelernter Wert</dt><dd>{learned}</dd></div>}
      {change.kind === "configure" && <>
        <div><dt>Verbleibende Prüfungen</dt>
          <dd>Vorher: {policy?.remaining ?? "unbekannt"}</dd><dd>Danach: {change.budget}</dd></div>
        <div><dt>Höchstens eine Prüfung alle</dt>
          <dd>Vorher: {policy ? duration(policy.interval_seconds) : "unbekannt"}</dd>
          <dd>Danach: {duration(change.interval_seconds)}</dd></div>
        <div><dt>Ende der Freigabe</dt>
          <dd>Vorher: {policy ? <End value={policy.expires_raw} open={policy.until_revoked} /> : "unbekannt"}</dd>
          <dd>Danach: <End value={change.expires_at}
            open={policy?.until_revoked === true && change.expires_at === policy.expires_raw} /></dd></div>
      </>}
      {review.discards > 0 && !(change.kind === "conversation" && !change.remember)
        && <div><dt>Wartende Nachrichten, die entfernt werden</dt><dd>{review.discards}</dd></div>}
      {review.values_removed > 0
        && <div><dt>Gelernte Werte, die entfernt werden</dt><dd>{review.values_removed}</dd></div>}
    </dl>
  </>;
}

/** Exactly what leaves and who receives it, or which copy is taken back. */
function ShareFacts({ review }: { review: ShareReview }) {
  const { change, text, readers, until } = review;
  return <>
    <h5>{subject(change)}</h5>
    {text === null ? <p>Der Text ist im Moment nicht lesbar.</p> : <blockquote><bdi>{text}</bdi></blockquote>}
    <dl className="assistant-facts">
      <div><dt>Geteilter Speicher</dt><dd><bdi>{review.space}</bdi></dd></div>
      <div><dt>Assistenten mit eingetragenem Leserecht</dt>
        {!readers.length && <dd>Noch hat kein Assistent das Leserecht für diesen Speicher.</dd>}
        {readers.map(reader => <dd key={reader.instance}><bdi>{reader.instance}</bdi>
          {" · "}{word(readerStates, reader.state)}
          {" · "}{reader.provider === null || reader.model === null ? "Verarbeitendes Modell unbekannt"
            : <bdi>{reader.provider} / {reader.model}</bdi>}</dd>)}</div>
      {change.kind === "share" && <>
        <div><dt>Beleg</dt><dd>{review.sources.map(source => word(noteSources, source)).join(", ")}</dd></div>
        <div><dt>Schreibrecht dieser UIA</dt><dd><WriteEnd until={until} /></dd></div>
      </>}
    </dl>
    {change.kind === "share" && review.replaces && <p>Eine frühere Kopie dieser Lehre wird ersetzt.</p>}
    {change.kind === "share" && review.duplicate
      && <p>Der geteilte Speicher enthält genau diesen Text bereits.</p>}
    <p>{effect(change, 0)}</p>
  </>;
}

function WriteEnd({ until }: { until: string | null }) {
  return until === null ? "Diese UIA darf dort schreiben, bis du das Recht zurücknimmst."
    : <>Diese UIA darf dort schreiben bis: <Time value={until} /></>;
}

/** A field that the owner added keeps its own name. */
function NoteFieldName({ field }: { field: string }) {
  return Object.hasOwn(noteFields, field) ? word(noteFields, field) : <bdi>{field}</bdi>;
}

/** Who can get a stored note, by the same rule as on the server. A review names the effect of the server itself. */
function reach(note: Note): string {
  return !note.for_model ? "owner_only" : note.sensitivity !== "normal" ? "unclassified"
    : note.project !== null ? "project" : "when_disclosed";
}

function NoteEffect({ effect }: { effect: string }) {
  return <p>{word(noteEffects, effect)}
    {effect === "when_disclosed" && " Ob ihr Feld freigegeben ist, wird hier nicht angezeigt."}</p>;
}

function ModeFacts({ mode }: { mode: NoteMode }) {
  return <>
    <p>Notizen, bis der Modus endet: {mode.remaining}</p>
    <p>Der Modus endet spätestens: <Time value={mode.expires_at} /></p>
    <p>Gedacht für: {mode.for_model ? "das Modell" : "nur dich"}</p>
    <p>Sensibilität: {word(sensitivities, mode.sensitivity)}</p>
  </>;
}

/** What a note change does, exactly as the server has previewed it. */
function NoteReviewFacts({ review }: { review: NoteReview }) {
  const { change, effect, note, replaces, mode } = review;
  const names: Record<NoteChange["kind"], string> = {
    accept: "Diese Notiz annehmen oder ändern, wer sie lesen darf", reject: "Diese Notiz ablehnen",
    remove: "Diese Notiz entfernen", add: replaces ? "Diese Notiz ersetzen" : "Notiz hinzufügen",
    automatic: "Automatischen Modus einschalten", stop_automatic: "Automatischen Modus beenden",
  };
  return <>
    <h5>{names[change.kind]}{"field" in change && <>{" · "}<NoteFieldName field={change.field} /></>}</h5>
    {change.kind === "stop_automatic" ? <p>Der Modus endet. Bereits übernommene Notizen bleiben.</p> : <>
      {change.kind === "automatic" && <p>Für jede Notiz, die übernommen wird:</p>}
      <NoteEffect effect={effect} />
    </>}
    {note && <article><NoteFacts note={note} /></article>}
    {replaces && <>
      <p>Diese Notiz wird ersetzt und entfernt:</p>
      <article><NoteFacts note={replaces} /></article>
    </>}
    {mode && <><ModeFacts mode={mode} /><p>{automaticRule}</p></>}
    <p>Eine Notiz gibt nie eine Berechtigung, ein Werkzeug oder ein Budget.</p>
  </>;
}

/** The limits of a field and its automatic mode. */
function NoteFieldFacts({ row }: { row: NoteField }) {
  return <>
    <h5><NoteFieldName field={row.field} />{!row.built_in && " · dein eigenes Feld"}
      {" · "}{word(noteSubjects, row.subject)}</h5>
    <p>{row.used} von {row.max_entries} Notizen, je höchstens {row.max_chars} Zeichen</p>
    <p>{row.max_days === null ? "Notizen dieses Feldes haben kein festes Ende."
      : `Längste Dauer einer Notiz in Tagen: ${row.max_days}`}</p>
    <p>Sensibilität: {word(sensitivities, row.sensitivity)}</p>
    <p>{row.proposals ? "Die UIA darf für dieses Feld Notizen vorschlagen."
      : "Die UIA schlägt für dieses Feld keine Notizen vor."}</p>
    <p>Automatischer Modus: {row.automatic === null
      ? row.automatic_allowed ? "aus" : "aus und im Moment nicht möglich"
      : row.automatic_allowed ? "ein" : "ruht im Moment. Zurzeit wird keine Notiz übernommen."}</p>
    {row.automatic && <ModeFacts mode={row.automatic} />}
  </>;
}

function within(text: string, max: number): number | undefined {
  const number = /^\d{1,3}$/.test(text) ? Number(text) : 0;
  return number >= 1 && number <= max ? number : undefined;
}
function line(text: string, max: number): string | undefined {
  const found = text.trim();
  return found !== "" && [...found].length <= max ? found : undefined;
}

/** The change that these entries ask for. The end counts from the time of the server. */
function noteRequest(draft: Draft, checkedAt: string): Fields | undefined {
  const { kind, field, note, for_model, sensitivity } = draft;
  // The model never gets a sensitive note.
  if (for_model && sensitivity === "sensitive") return undefined;
  const classified = sensitivity === null ? {} : { sensitivity };
  switch (kind) {
    case "accept": return note
      ? { kind, note: note.id, ...(for_model === null ? {} : { for_model }), ...classified } : undefined;
    case "add": {
      const text = line(draft.text, Math.min(draft.max_chars, NOTE_CHARS));
      const reason = line(draft.reason, REASON_CHARS);
      return text !== undefined && reason !== undefined ? {
        kind, field, text, reason, for_model: for_model === true, ...classified, ...(note ? { replaces: note.id } : {}),
      } : undefined;
    }
    case "automatic": {
      const budget = within(draft.budget, MODE_NOTES);
      const days = within(draft.days, MODE_DAYS);
      return budget !== undefined && days !== undefined ? {
        kind, field, budget, for_model: for_model === true, ...classified,
        expires_at: new Date(Date.parse(checkedAt) + days * 86_400_000).toISOString(),
      } : undefined;
    }
  }
}

/** Local entries for one note change. Nothing is sent before the preview. */
function NoteForm({ draft, disabled, ready, onChange, onCheck, onDrop }: {
  draft: Draft; disabled: boolean; ready: boolean; onChange: (draft: Draft) => void; onCheck: () => void;
  onDrop: () => void;
}) {
  const { kind, note, for_model, sensitivity } = draft;
  const stored = kind === "accept";
  const title = stored ? note?.state === "proposed" ? "Diese Notiz annehmen" : "Ändern, wer die Notiz lesen darf"
    : kind === "automatic" ? "Automatischen Modus einschalten" : note ? "Diese Notiz ersetzen" : "Notiz hinzufügen";
  const kept = stored ? "wie gespeichert" : "wie beim Feld festgelegt";
  return <div role="group" aria-label={title}>
    <h5>{title}{" · "}<NoteFieldName field={draft.field} /></h5>
    {note && <blockquote><bdi>{note.text}</bdi></blockquote>}
    {kind === "add" && <>
      {note && <p>Die bisherige Notiz wird ersetzt und entfernt.</p>}
      <label>Text
        <input type="text" autoComplete="off" value={draft.text} disabled={disabled}
          onChange={event => onChange({ ...draft, text: event.currentTarget.value })} />
      </label>
      <p>Eine Zeile mit höchstens {Math.min(draft.max_chars, NOTE_CHARS)} Zeichen</p>
      <label>Begründung
        <input type="text" autoComplete="off" value={draft.reason} disabled={disabled}
          onChange={event => onChange({ ...draft, reason: event.currentTarget.value })} />
      </label>
      <p>Eine Zeile mit höchstens {REASON_CHARS} Zeichen</p>
      <p>Deine eigene Eingabe gilt für die ganze UIA und nicht nur für ein Projekt oder einen Bereich.</p>
    </>}
    {kind === "automatic" && <>
      <label>Anzahl der Notizen, 1 bis {MODE_NOTES}
        <input type="text" inputMode="numeric" autoComplete="off" value={draft.budget} disabled={disabled}
          onChange={event => onChange({ ...draft, budget: event.currentTarget.value })} />
      </label>
      <label>Anzahl der Tage, 1 bis {MODE_DAYS}
        <input type="text" inputMode="numeric" autoComplete="off" value={draft.days} disabled={disabled}
          onChange={event => onChange({ ...draft, days: event.currentTarget.value })} />
      </label>
      <p>{automaticRule}</p>
    </>}
    <label>Gedacht für
      <select value={for_model === null ? "" : for_model ? "model" : "owner"} disabled={disabled} onChange={event => {
        const { value } = event.currentTarget;
        const chosen = value === "" ? null : value === "model";
        onChange({
          ...draft, for_model: chosen, sensitivity: chosen && sensitivity === "sensitive" ? null : sensitivity,
        });
      }}>
        {stored && <option value="">wie gespeichert</option>}
        <option value="owner">nur dich</option>
        <option value="model">das Modell</option>
      </select>
    </label>
    <label>Sensibilität
      <select value={sensitivity ?? ""} disabled={disabled} onChange={event => {
        const value = event.currentTarget.value || null;
        onChange({ ...draft, sensitivity: value, for_model: value === "sensitive" ? false : for_model });
      }}>
        <option value="">{kept}</option>
        <option value="normal">{sensitivities.normal}</option>
        {kind !== "automatic" && <option value="sensitive">{sensitivities.sensitive}</option>}
      </select>
    </label>
    <div className="assistant-bar">
      <button className="primary" disabled={disabled || !ready} onClick={onCheck}>Vorschau</button>
      <button disabled={disabled} onClick={onDrop}>Verwerfen</button>
    </div>
  </div>;
}

/** Nothing unknown gets a friendlier name, and a guess is shown as one. */
function NoteFacts({ note }: { note: Note }) {
  return <>
    <h5><NoteFieldName field={note.field} />
      {" · "}{word(scopes, note.scope)}</h5>
    <blockquote><bdi>{note.text}</bdi></blockquote>
    <p>{word(assertions, note.assertion)} · {word(noteStates, note.state)}</p>
    <p>Begründung: <bdi>{note.reason}</bdi></p>
    <p>Beleg: {note.sources.map(source => word(noteSources, source)).join(", ")}</p>
    {note.project !== null && <p>Projekt: <bdi>{note.project}</bdi></p>}
    <p>Sicherheit: {note.confidence === null ? "unbekannt" : word(confidences, note.confidence)}</p>
    <p>Sensibilität: {word(sensitivities, note.sensitivity)}</p>
    <p>Festgehalten: {note.observed_at === null ? untimed : <Time value={note.observed_at} />}</p>
    <p>{note.valid_until === null ? "Kein bekanntes Ende"
      : <>{note.expired ? "Abgelaufen" : "Gilt bis"}: <Time value={note.valid_until} /></>}</p>
  </>;
}

function PermissionFacts({ policy }: { policy: Permission }) {
  return <>
    <dd>Lernt aus: {policy.sources.map(source => word(sources, source)).join(", ")}</dd>
    <dd>Höchstens eine Prüfung alle {duration(policy.interval_seconds)}</dd>
    <dd>Verbleibende Prüfungen: {policy.remaining}</dd>
    <dd>Ende der Freigabe: <End value={policy.expires_raw} open={policy.until_revoked} /></dd>
    {policy.expired && <dd>Diese Freigabe ist abgelaufen und erlaubt nichts.</dd>}
    <dd>{policy.allow_model ? "Ein Modell darf an der Prüfung mitwirken."
      : "An der Prüfung wirkt kein Modell mit."}</dd>
    <dd>{policy.allow_remote_review ? "Dieses Gerät darf die Vorschläge prüfen."
      : "Dieses Gerät darf die Vorschläge nicht prüfen."}</dd>
  </>;
}

function PreferenceFacts({ preference, messages }: { preference: Preference; messages?: Message[] }) {
  return <>
    <dd>Gelernt: {word(values, preference.value)}</dd>
    <dd>{preference.explicit ? "Das hast du direkt gesagt."
      : "Das wurde abgeleitet und nicht direkt gesagt."}</dd>
    <dd><EvidenceText evidence={preference.evidence} messages={messages} /></dd>
    <dd>Sensibilität: {word(sensitivities, preference.sensitivity)}</dd>
    <dd>{preference.valid_until === null ? "Dieser Wert hat kein bekanntes Ende."
      : <>Dieser Wert gilt bis: <Time value={preference.valid_until} /></>}</dd>
  </>;
}

type AskProps = { disabled: boolean; onAsk: (change: Fields) => void };

/** Each button changes one limit and leads to its preview. */
function Limits({ slot, policy, checkedAt, disabled, onAsk }: AskProps & {
  slot: Place; policy: Permission; checkedAt: string;
}) {
  const ask = (change: Fields) => onAsk({
    kind: "configure", slot, mode: "propose", sources: ["owner_messages"], interval_seconds: policy.interval_seconds,
    budget: policy.remaining, expires_at: policy.expires_raw, allow_model: false, allow_remote_review: true, ...change,
  });
  const from = Date.parse(checkedAt);
  const ends = ENDS.filter(seconds => from + seconds * 1_000 < Date.parse(policy.expires_raw));
  return <details>
    <summary>Freigabe einschränken</summary>
    <div className="assistant-bar">
      {CHECKS.filter(left => left < policy.remaining).map(left => <button key={`checks-${left}`} disabled={disabled}
        onClick={() => ask({ budget: left })}>Verbleibende Prüfungen: {left}</button>)}
      {INTERVALS.filter(seconds => seconds > policy.interval_seconds).map(seconds =>
        <button key={`interval-${seconds}`} disabled={disabled} onClick={() => ask({ interval_seconds: seconds })}>
          Höchstens eine Prüfung alle {duration(seconds)}</button>)}
      {ends.map(seconds => <button key={`end-${seconds}`} disabled={disabled}
        onClick={() => ask({ expires_at: new Date(from + seconds * 1_000).toISOString() })}>
        Ende in {duration(seconds)}</button>)}
    </div>
  </details>;
}

function EntryFacts({ entry, view, messages, disabled, onAsk }: AskProps & {
  entry: Entry; view: View; messages?: Message[];
}) {
  const { slot, row, preference } = entry;
  if (row?.mode === "manual" && !row.policy && !preference && row.last_check === null && !row.incomplete) {
    return <div><dt>{word(scopes, slot.scope)}</dt><dd>Manuell, nichts gelernt</dd></div>;
  }
  const policy = limitable(view, entry);
  return <div>
    <dt>{word(scopes, slot.scope)}</dt>
    <dd>Modus: {row ? word(modes, row.mode) : "unbekannt"}</dd>
    {row?.policy && <PermissionFacts policy={row.policy} />}
    <dd>Letzte Prüfung: {row?.last_check ? <Time value={row.last_check} /> : "keine aufgezeichnet"}</dd>
    {row?.incomplete && <dd>Seit der letzten Prüfung konnte nicht jede Nachricht berücksichtigt werden.</dd>}
    {preference ? <PreferenceFacts preference={preference} messages={messages} /> : <dd>Nichts gelernt</dd>}
    {preference && correctable(view, entry) && <dd>
      <details>
        <summary>Gelernten Wert korrigieren</summary>
        <div className="assistant-bar">
          {choices[slot.field]?.filter(value => value !== preference.value).map(value =>
            <button key={value} disabled={disabled}
              onClick={() => onAsk({ kind: "correct", slot, value, replaces: preference.reference })}>
              {word(values, value)}</button>)}
        </div>
      </details>
    </dd>}
    {preference && !correctable(view, entry) && <dd>Eine Korrektur braucht eine gültige Freigabe mit Fernprüfung für
      dieses Gerät, aktives Lernen, kein Anheften und das geöffnete, einbezogene Hauptgespräch.</dd>}
    {policy && <dd><Limits slot={slot} policy={policy} checkedAt={view.checked_at} disabled={disabled}
      onAsk={onAsk} /></dd>}
    {view.writable && <dd><div className="assistant-bar">
      {preference && <button disabled={disabled} onClick={() => onAsk({ kind: "forget", slot })}>
        Gelernten Wert vergessen</button>}
      {row && row.mode !== "manual" && <button disabled={disabled} onClick={() => onAsk({ kind: "set_manual", slot })}>
        Auf manuell umstellen</button>}
    </div></dd>}
  </div>;
}

/** An unknown choice is never shown as included. */
function Conversation({ view, disabled, onAsk }: AskProps & { view: View }) {
  const { remembered, thread } = view;
  const ask = (remember: boolean) => onAsk({ kind: "conversation", thread, remember });
  if (isProjectThread(thread)) return <section aria-label="Dieses Gespräch">
    <h4>Dieses Gespräch</h4>
    <p>Dieses Gespräch gehört zu einem Projekt mit eigenem Gedächtnis. Das Lernen daraus lässt sich hier nicht
      umschalten.</p>
  </section>;
  return <section aria-label="Dieses Gespräch">
    <h4>Dieses Gespräch</h4>
    <p>{remembered === null ? "Es ist unbekannt, ob dieses Gespräch vom Lernen und vom Gedächtnis erfasst wird."
      : remembered ? "Vom Lernen und vom Gedächtnis erfasst." : "Vom Lernen und vom Gedächtnis ausgenommen."}</p>
    <p>{remembered === false
      ? "Die Ausnahme kann schon gespeichert sein, bevor alles gelöscht ist. Prüfe die Löschung erneut, um mögliche "
        + "Reste zu entfernen."
      : "Das Ausnehmen löscht wartende Lernnachrichten und die gespeicherte Zusammenfassung. Die Nachrichten selbst und "
        + "alles bereits Gelernte oder Gespeicherte bleiben."}</p>
    {view.writable && <div className="assistant-bar">
      {remembered === false ? <>
        <button disabled={disabled} onClick={() => ask(true)}>Wieder einbeziehen</button>
        <button disabled={disabled} onClick={() => ask(false)}>Löschung erneut prüfen</button>
      </> : <button disabled={disabled} onClick={() => ask(false)}>Dieses Gespräch ausnehmen</button>}
    </div>}
  </section>;
}

/** The conversation on display. After a switch the history is missing for a moment. */
function conversation(state: SlotProps["state"]): string | null {
  return state.threads ? state.threads.current : state.history?.thread ?? null;
}

/** The last answer stays after a change of the conversation. It then counts as missing. */
function answered(state: SlotProps["state"]): unknown {
  const data = state.domains?.learning_control;
  const other = typeof data === "object" && data !== null
    && (data as { thread?: unknown }).thread !== conversation(state);
  return other ? undefined : data;
}

function Panel({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = answered(state);
  const answer = useMemo(() => readLearning(data), [data]);
  const fresh = useFresh(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  // The last view stays behind every later answer.
  const [kept, setKept] = useState<{ data: unknown; view: View }>();
  if (answer?.status === "view" && kept?.data !== data) setKept({ data, view: answer });
  const view = answer?.status === "view" ? answer : kept?.view;
  const [reviewed, setReviewed] = useState<{ data: unknown; review: Review | ShareReview | NoteReview }>();
  if ((answer?.status === "review" || answer?.status === "share_review" || answer?.status === "note_review")
    && reviewed?.data !== data) {
    setReviewed({ data, review: answer });
  }
  const inTime = useFresh(reviewed?.data, reviewed?.review.valid_ms);
  // These belong to exactly one answer and end with it.
  const [closed, setClosed] = useState<unknown>();
  const [sent, setSent] = useState<unknown>();
  // Only the first result of a sent confirmation tells what became of it. Later
  // background reads change the notice.
  const [result, setResult] = useState<{ data: unknown; refused: boolean }>();
  if (sent !== undefined && sent === data && !busy && result?.data !== data) {
    setResult({ data, refused: state.notice === "review" });
  }
  // The last question was about the exclusion of this conversation.
  const [excluding, setExcluding] = useState(false);
  // The lesson for which a shared space is chosen, as the owner has seen it.
  const [picked, setPicked] = useState<{ generation: string; note: Note; text: string }>();
  // The entries survive a refusal, a conflict and a lost answer.
  const [draft, setDraft] = useState<Draft>();
  const [settled, setSettled] = useState<unknown>();
  if (answer?.status === "applied" && settled !== data) {
    setSettled(data);
    if (reviewed?.review.status === "note_review" && reviewed.review.change.kind === draft?.kind) setDraft(undefined);
  }
  const disabled = busy || session.pending;
  const messages = state.history?.messages;

  function send(operation: Fields, code?: string) {
    void run({ action: "domain", domain: "learning_control", operation }, code);
  }
  function apply(confirm: Confirm, code?: string) {
    // One confirmation per answer, whatever becomes of it.
    setSent(data);
    setResult(undefined);
    send({ op: "apply", confirm: confirm.raw }, code);
  }
  function preview(expected: string, change: Fields) {
    setExcluding(change.kind === "conversation" && change.remember === false);
    send({ op: "preview", expected, change });
  }
  const show = () => send({ op: "show" });
  const showNotes = () => send({ op: "notes" });
  function showCopies() {
    setPicked(undefined);
    send({ op: "sharing" });
  }
  const reload = <button disabled={disabled} onClick={show}>Neu laden</button>;

  if (data === undefined) return <>
    <p>Sieh nach, was deine UIA gelernt hat, und korrigiere, vergiss, hefte an oder pausiere es.</p>
    <div className="assistant-bar"><button disabled={disabled} onClick={show}>Gelerntes anzeigen</button></div>
  </>;

  /** Without a confirmed answer only the user can send the same change again. */
  function unconfirmed(notSent: boolean) {
    const review = reviewed?.review;
    const again = review && inTime ? review : undefined;
    return <>
      <p role="alert">{!notSent ? outcomes.uncertain
        : "Die Bestätigung wurde nicht angenommen. Bei diesem Versuch wurde nichts gesendet. Hast du die Änderung vorher "
          + "schon gesendet, prüfe zuerst den aktuellen Stand."}</p>
      {again && <p>Du kannst genau dieselbe Änderung noch einmal bestätigen. Der Server wendet sie nur einmal an.</p>}
      <div className="assistant-bar">
        {again && <button disabled={disabled}
          onClick={() => again.narrows ? apply(again.confirm) : send({ op: "renew", confirm: again.confirm.raw })}>
          Dieselbe Änderung erneut bestätigen</button>}
        {reload}
      </div>
    </>;
  }
  if (sent === data) return result?.data !== data
    ? <p role="status">Die Änderung wird gespeichert …</p> : unconfirmed(result.refused);

  function current(shown: View) {
    const ask = (change: Fields) => preview(shown.generation, change);
    const all = entries(shown);
    // A value whose field the server did not describe is still shown.
    const names = [...new Set([...shown.fields.map(row => row.field), ...all.map(entry => entry.slot.field)])];
    return <>
      <Conversation view={shown} disabled={disabled} onAsk={ask} />
      <section aria-label="Lernen">
        <h4>{shown.paused ? "Das Lernen ist pausiert" : "Das Lernen ist aktiv"}</h4>
        <p>Wartende Nachrichten: {shown.pending === 0 ? "keine" : shown.pending}
          {shown.pending > 0 && ". Über sie entscheidest du unter „Lernvorschläge“ oben in der Verwaltung."}</p>
        {shown.writable && <div className="assistant-bar">
          <button disabled={disabled} onClick={() => ask({ kind: shown.paused ? "resume" : "pause" })}>
            {shown.paused ? "Lernen fortsetzen" : "Lernen pausieren"}</button>
        </div>}
      </section>
      {!shown.writable && <p>Dieses Gerät darf hier nur lesen.</p>}
      {names.map(name => {
        const field = shown.fields.find(row => row.field === name);
        return <section key={name} aria-label={word(fieldNames, name)}>
          <h4>{word(fieldNames, name)}</h4>
          {field && <p>Höchstens: {word(modes, field.ceiling)}, festgelegt von der installierten UIA</p>}
          {field?.owner_set && <p>Von dir festgelegt, deshalb gilt kein gelernter Wert.</p>}
          {field?.pinned && <p>Angeheftet: Das Lernen ändert dieses Feld nicht.</p>}
          {field && shown.writable && <div className="assistant-bar">
            <button disabled={disabled} onClick={() => ask({ kind: field.pinned ? "unpin" : "pin", field: name })}>
              {field.pinned ? "Lösen" : "Anheften"}</button>
          </div>}
          <dl className="assistant-facts">
            {all.filter(entry => entry.slot.field === name).map(entry => <EntryFacts key={entry.slot.scope}
              entry={entry} view={shown} messages={messages} disabled={disabled} onAsk={ask} />)}
          </dl>
        </section>;
      })}
      <p>Eine neue Freigabe für gelernte Werte kann kein Gerät erteilen. Das geht nur auf dem Server. Dort zuerst die
        Vorschau prüfen:</p>
      <code>harw uia persona --device &lt;Geräte-ID&gt; --instance &lt;Instanz&gt; learning configure --field
        &lt;Feld&gt; --scope &lt;Bereich&gt; --learning-mode propose --allow-remote-review</code>
      <div className="assistant-bar">
        <button disabled={disabled} onClick={() => send({ op: "activity" })}>Lernaktivität</button>
        <button disabled={disabled} onClick={showNotes}>Kurze Notizen</button>
        <button disabled={disabled} onClick={showCopies}>Geteilte Lehren</button>
        {reload}
      </div>
    </>;
  }
  /** A step without an effect leads back to the last view. */
  const behind = () => view ? current(view) : <div className="assistant-bar">{reload}</div>;

  /** The button or code form belongs to the facts of the preview above it. */
  function confirmation(review: Review | ShareReview | NoteReview, confirm: Confirm) {
    const shares = review.status === "share_review";
    return <div role="group" aria-label="Änderung bestätigen">
      <h4>Vorschau</h4>
      {shares ? <ShareFacts review={review} />
        : review.status === "note_review" ? <NoteReviewFacts review={review} />
          : <ReviewFacts review={review} view={view} />}
      {review.narrows ? <button className="primary" disabled={disabled} onClick={() => apply(confirm)}>
        {shares ? "Zurücknehmen" : "Anwenden"}</button>
        : <>
          <p>Prüfsumme <code>{confirm.handle}</code></p>
          <CodeForm review={confirm.handle} host={session.host}
            label={shares ? "Genau diesen Text teilen" : "Genau diese Änderung anwenden"}
            disabled={disabled} onCode={code => apply(confirm, code)} />
        </>}
    </div>;
  }

  function notes(shown: Notes) {
    const { generation, next } = shown;
    const changeable = shown.writable && shown.fields !== null;
    const ask = (change: Fields) => preview(generation, { kind: "note", change });
    const limit = (field: string) => shown.fields?.find(row => row.field === field)?.max_chars ?? NOTE_CHARS;
    function begin(kind: Draft["kind"], field: string, note: Note | null) {
      setDraft({
        kind, field, note, max_chars: limit(field), text: kind === "add" && note ? note.text : "", reason: "",
        budget: "8", days: "30", for_model: kind === "accept" ? null : false, sensitivity: null,
      });
    }
    function form() {
      if (!draft || !changeable) return null;
      const change = noteRequest(draft, shown.checked_at);
      return <NoteForm draft={draft} disabled={disabled} ready={change !== undefined} onChange={setDraft}
        onCheck={() => { if (change) ask(change); }} onDrop={() => setDraft(undefined)} />;
    }
    function actions(note: Note) {
      const automatic = shown.automatic?.includes(note.id) === true;
      return <>
        {note.state === "proposed" && <>
          {!note.expired && <button disabled={disabled} onClick={() => begin("accept", note.field, note)}>
            Annehmen</button>}
          <button disabled={disabled} onClick={() => ask({ kind: "reject", note: note.id })}>Ablehnen</button>
        </>}
        {note.state === "active" && <>
          {!note.expired && <button disabled={disabled} onClick={() => begin("accept", note.field, note)}>
            {automatic ? "Prüfen und behalten" : "Ändern, wer sie lesen darf"}</button>}
          <button disabled={disabled} onClick={() => begin("add", note.field, note)}>Ersetzen</button>
          <button disabled={disabled} onClick={() => ask({ kind: "remove", note: note.id })}>Entfernen</button>
        </>}
      </>;
    }
    // The form stands next to what it changes, or on top if that is not on this page.
    const noteHere = draft?.note && shown.rows.some(row => row.id === draft.note?.id);
    const fieldHere = draft && !draft.note && shown.fields?.some(row => row.field === draft.field);
    return <>
      <h4>Kurze Notizen</h4>
      <p>Notizen sind Informationen und geben nie eine Berechtigung. Nur eine bestätigte, gültige Lehre ohne Projekt und
        ohne sensiblen Inhalt lässt sich teilen.</p>
      {shown.fields === null && <p role="status">Änderungen an Notizen sind auf diesem Server im Moment nicht verfügbar.
        Es ist auch unbekannt, welche Notizen automatisch übernommen wurden.</p>}
      {!shown.writable && <p>Dieses Gerät darf hier nur lesen.</p>}
      {draft && !noteHere && !fieldHere && form()}
      {!shown.rows.length && <p>Es gibt keine Notizen.</p>}
      {shown.rows.map(note => <article key={note.id}>
        <NoteFacts note={note} />
        {shown.automatic?.includes(note.id) && <p>Automatisch übernommen. Du hast sie nicht geprüft.</p>}
        <NoteEffect effect={reach(note)} />
        {(changeable || (shown.writable && note.shareable)) && <div className="assistant-bar">
          {changeable && actions(note)}
          {shown.writable && note.shareable && <button disabled={disabled} onClick={() => {
            setPicked({ generation, note, text: note.text });
            send({ op: "sharing" });
          }}>Diese Lehre teilen</button>}
        </div>}
        {draft?.note?.id === note.id && form()}
      </article>)}
      {shown.fields !== null && <section aria-label="Notizfelder">
        <h4>Notizfelder</h4>
        <p>Ohne automatischen Modus wartet jede vorgeschlagene Notiz auf dich.</p>
        {shown.fields.map(row => <article key={row.field}>
          <NoteFieldFacts row={row} />
          {changeable && <div className="assistant-bar">
            <button disabled={disabled} onClick={() => begin("add", row.field, null)}>Notiz hinzufügen</button>
            {row.automatic_allowed && <button disabled={disabled} onClick={() => begin("automatic", row.field, null)}>
              {row.automatic ? "Automatischen Modus neu wählen" : "Automatischen Modus einschalten"}</button>}
            {row.automatic && <button disabled={disabled}
              onClick={() => ask({ kind: "stop_automatic", field: row.field })}>Automatischen Modus beenden</button>}
          </div>}
          {draft && !draft.note && draft.field === row.field && form()}
        </article>)}
      </section>}
      <div className="assistant-bar">
        {next !== null && <button disabled={disabled}
          onClick={() => send({ op: "notes", from: { offset: next, expected: generation } })}>Weitere Notizen</button>}
        <button disabled={disabled} onClick={showCopies}>Geteilte Lehren</button>
        <button disabled={disabled} onClick={show}>Aktueller Stand</button>
      </div>
    </>;
  }

  /** Choosing a space only asks for the review. The server decides again. */
  function destinations(shown: Sharing, { generation, note, text }: NonNullable<typeof picked>) {
    const length = [...text].length;
    const usable = text.trim() !== "" && length <= NOTE_CHARS;
    return <>
      <h4>Diese Lehre teilen</h4>
      {shown.destinations.length > 0 && shown.writable ? <>
        <label>Text, der geteilt wird{" "}
          <input value={text} disabled={disabled} autoComplete="off"
            onChange={event => setPicked({ generation, note, text: event.target.value })} /></label>
        <p>Gib 1 bis {NOTE_CHARS} Zeichen in einer Zeile ein.</p>
        <p>Wähle den geteilten Speicher. Jeder Assistent mit Leserecht dort erhält den Text. Vor deiner Bestätigung der
          Prüfansicht wird nichts gesendet.</p>
      </> : <blockquote><bdi>{note.text}</bdi></blockquote>}
      {!shown.destinations.length && <p>Diese UIA darf in keinen geteilten Speicher Lehren schreiben. Lege zuerst in den
        Gedächtniseinstellungen einen geteilten Speicher an. Gib dann dieser UIA dort das Recht, Lehren zu schreiben, und
        den anderen Assistenten das Leserecht.</p>}
      {!shown.writable && <p>Dieses Gerät darf hier nur lesen.</p>}
      {shown.destinations.map(row => <article key={row.space}>
        <h5><bdi>{row.space}</bdi></h5>
        <p>{row.reader_count === 0 ? "Noch hat kein Assistent das Leserecht für diesen Speicher."
          : <>Empfänger: <bdi>{row.readers.join(", ")}</bdi>{row.reader_count > row.readers.length
            && ` und ${row.reader_count - row.readers.length} weitere`}</>}</p>
        <p><WriteEnd until={row.until} /></p>
        {shown.writable && <div className="assistant-bar">
          <button disabled={disabled || !usable} onClick={() => preview(generation, {
            kind: "share", note: note.id, space: row.space, ...(text === note.text ? {} : { text }),
          })}>Prüfen, was gesendet wird</button>
        </div>}
      </article>)}
      <div className="assistant-bar">
        <button disabled={disabled} onClick={showNotes}>Zurück zu den Notizen</button>
        <button disabled={disabled} onClick={show}>Aktueller Stand</button>
      </div>
    </>;
  }

  function copies(shown: Sharing) {
    const { generation, next } = shown;
    return <>
      <h4>Geteilte Lehren</h4>
      {!shown.copies.length && <p>Diese UIA hat keine Lehre geteilt.</p>}
      {!shown.writable && <p>Dieses Gerät darf hier nur lesen.</p>}
      {shown.copies.map(copy => <article key={`${copy.space}/${copy.fact}`}>
        <h5><bdi>{copy.space}</bdi></h5>
        {copy.text === null ? <p>Der Text ist im Moment nicht lesbar.</p>
          : <blockquote><bdi>{copy.text}</bdi></blockquote>}
        <p>Festgehalten: <Time value={copy.updated} /></p>
        {copy.state !== "current" && <p role="status">{copy.state === "source_changed"
          ? "Die Quelle hat sich geändert. Prüfe diese Kopie." : unsupported}</p>}
        {shown.writable && <div className="assistant-bar">
          <button disabled={disabled} onClick={() => preview(generation, {
            kind: "unshare", space: copy.space, fact: copy.fact, revision: copy.revision,
          })}>Zurücknehmen</button>
        </div>}
      </article>)}
      <div className="assistant-bar">
        {next !== null && <button disabled={disabled} onClick={() => send({ op: "sharing", from: next })}>
          Weitere geteilte Lehren</button>}
        <button disabled={disabled} onClick={showNotes}>Kurze Notizen</button>
        <button disabled={disabled} onClick={show}>Aktueller Stand</button>
      </div>
    </>;
  }

  function body(shown: Answer): ReactNode {
    switch (shown.status) {
      case "view": return <>
        {shown.conflict && <p role="alert">{conflict}</p>}
        {!fresh && <p role="status">Dieser Stand ist nicht mehr ganz aktuell. Vor jeder Änderung prüft der Server ihn
          erneut.</p>}
        {current(shown)}
      </>;
      case "activity": {
        const { next, generation } = shown;
        return <>
          <h4>Lernaktivität</h4>
          {!shown.rows.length && <p>Keine Aktivität aufgezeichnet</p>}
          {shown.rows.map(row => <article key={row.id}>
            <h5>{word(states, row.state)}{row.reason !== null && ` · ${word(causes, row.reason)}`}</h5>
            <p>{placeName(row.slot)}{" · "}{row.checked_at === null ? untimed : <Time value={row.checked_at} />}</p>
            <p><EvidenceText evidence={row.evidence} messages={messages} /></p>
            {row.state === "completed" && <p>Version der Persönlichkeit: {row.before} → {row.after}</p>}
            {row.receipt !== null && <p>Beleg <code>{row.receipt}</code></p>}
          </article>)}
          <div className="assistant-bar">
            {next !== null && <button disabled={disabled}
              onClick={() => send({ op: "activity", from: { offset: next, expected: generation } })}>
              Ältere Einträge</button>}
            <button disabled={disabled} onClick={show}>Aktueller Stand</button>
          </div>
        </>;
      }
      case "notes": return notes(shown);
      case "sharing": return picked ? destinations(shown, picked) : copies(shown);
      case "review": case "share_review": case "note_review": return !fresh ? <>
        <p role="status">Die Vorschau ist abgelaufen. Prüfe den aktuellen Stand und beginne von vorn.</p>
        {behind()}
      </> : <>
        {confirmation(shown, shown.confirm)}
        <div className="assistant-bar">
          {/* The entries belong to the notes, which are read again. */}
          <button disabled={disabled}
            onClick={() => shown.status === "note_review" ? showNotes() : setClosed(data)}>Zurück</button>
        </div>
      </>;
      case "renewed": return fresh && reviewed?.review.confirm.handle === shown.confirm.handle ? <>
        <p>Das ist genau dieselbe Änderung wie zuvor. Der Server wendet sie nur einmal an.</p>
        {confirmation(reviewed.review, shown.confirm)}
        <div className="assistant-bar">{reload}</div>
      </> : <>
        <p role="status">{outcomes.expired}</p>
        {behind()}
      </>;
      case "applied": return <>
        <p role="status">{shown.replayed ? "Diese Änderung war bereits angewendet." : "Die Änderung ist angewendet."}</p>
        <p>Beleg <code>{shown.receipt}</code></p>
        <div className="assistant-bar">
          {reviewed?.review.status === "note_review" && <button disabled={disabled} onClick={showNotes}>
            Kurze Notizen</button>}
          {reload}
        </div>
      </>;
      case "shared": return <>
        <p role="status">{shown.replayed ? "Diese Änderung war bereits angewendet."
          : shown.withdrawn ? "Die geteilte Kopie ist zurückgenommen." : "Die Lehre ist geteilt."}</p>
        <p>Beleg <code>{shown.receipt}</code></p>
        <div className="assistant-bar">
          <button disabled={disabled} onClick={showCopies}>Geteilte Lehren</button>
          {reload}
        </div>
      </>;
      case "refused": return <>
        <p role="alert">Der Server hat das abgelehnt. {word(refusals, shown.reason)}</p>
        {behind()}
      </>;
      case "note_refused": return <>
        <p role="alert">Der Server hat das abgelehnt. {word(noteRefusals, shown.reason)}</p>
        <div className="assistant-bar">
          <button disabled={disabled} onClick={showNotes}>Zurück zu den Notizen</button>
          {reload}
        </div>
      </>;
      case "uncertain": return unconfirmed(false);
      default: return <>
        <p role="status">{shown.status === "unchanged" && excluding
          ? "Das Gespräch ist ausgenommen, und es gibt nichts mehr zu löschen." : outcomes[shown.status]}</p>
        {behind()}
      </>;
    }
  }

  if (!answer) return <>
    <p role="alert">Die Antwort konnte nicht gelesen werden.</p>
    <div className="assistant-bar">{reload}</div>
  </>;
  return <>{closed === data ? behind() : body(answer)}</>;
}

// Nothing learned about one assistant is ever shown for another one, and no
// kept view, review or result moves to another conversation.
function LearningControl(props: SlotProps): JSX.Element {
  return <Panel key={JSON.stringify([props.session.selection, conversation(props.state)])} {...props} />;
}

export const learningControl: Slot = { section: { label: "Was die UIA gelernt hat", View: LearningControl } };
