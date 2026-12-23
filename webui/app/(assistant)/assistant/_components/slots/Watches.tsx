import { useEffect, useMemo, useRef, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import type { Slot, SlotProps } from "./slot";
import { validText } from "./Topics";
import { readWork } from "./WorkList";

// Sources the assistant keeps an eye on. A watch reads only state, title and
// times the owner may already see. Every change is previewed by the host and
// then sent once; only a request for which another server is still being asked
// is repeated, unchanged. Titles and ids are foreign text and only ever
// rendered as text. The selector of a work entry is opaque: it is sent back,
// never shown.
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
const waits = [
  "another_device", "owner_changed", "hosted_elsewhere", "paused", "policy", "quiet_hours", "new_work_paused",
  "access", "model_changed", "daily_limit", "unknown",
] as const;
type Wait = (typeof waits)[number];
const decidedKinds = ["observe", "answer", "plan", "delegate", "ask", "wait"] as const;
type Decided = (typeof decidedKinds)[number];
const missingAnswers = ["not_sent", "timeout", "no_answer", "invalid_answer"] as const;
type Missing = (typeof missingAnswers)[number];
const followed = [
  "asking", "interrupted", "pending", "nothing", "entered", "proposed", "list_full", "dropped", "not_delivered",
] as const;
type Followed = (typeof followed)[number];
const refusals = ["not_connected", "not_reachable", "no_right", "not_offered", "unknown"] as const;
type Refusal = (typeof refusals)[number];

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
/** Local minutes after midnight. */
type Limits = { per_day: number; quiet_from_minute: number; quiet_until_minute: number };
type DecisionRow = {
  at: string;
  /** Null exactly while the outcome of the request is open. */
  kind: Decided | null;
  /** Text of a model. */
  reason: string | null; missing: Missing | null; outcome: Followed;
};
type Decisions = {
  /** Null is off. An unknown use is null, too, and never zero. */
  switch: { limits: Limits; time_zone: string; used_today: number | null; waits_for: Wait | null } | null;
  recent: DecisionRow[];
};
/** Null means that the host does not offer them, "unread" that they could not be read now. */
type ShownDecisions = Decisions & { writable: boolean } | "unread" | null;
type Terms = { time_zone: string; provider: string; model: string; effort: string | null };
type Listed = {
  status: "watches"; valid_ms: number; writable: boolean; sharing: string; rows: Row[]; next: string | null;
  /** Null means that the host does not know it. */
  total: number | null; decisions: ShownDecisions;
};
type Review = {
  status: "review"; valid_ms: number; sharing: string; change: Change; label: string | null;
  /** Exactly what the bridge sent. The confirmation repeats it unchanged. */
  exact: unknown; review: string; review_until: string;
};
type DecisionsReview = {
  status: "decisions_review"; valid_ms: number; sharing: string;
  /** Null switches them off. */
  limits: Limits | null; terms: Terms | null;
  /** Exactly what the bridge sent. The confirmation repeats it unchanged. */
  exact: unknown; review: string; review_until: string;
};
type Answer =
  | Listed
  | Review
  | DecisionsReview
  | { status: "created"; row: Row }
  | { status: "decisions_applied"; decisions: Decisions }
  /** The other server is being asked. `exact` is the change as the bridge sent it. */
  | { status: "asking"; sharing: string; exact: unknown }
  /** Only a source on another server has a reason. */
  | { status: "protected"; reason: Refusal | null }
  | {
    status: "removed" | "limit_reached" | "conflict" | "uncertain" | "unavailable" | "decisions_conflict"
      | "decisions_protected";
  };

const SCOPE_BYTES = 192;
const DAYS = [1, 7, 30, 90];
const INTERVALS = [60, 300, 3_600, 86_400];
const MIN_INTERVAL = 60;
const MAX_DECISIONS = 24;
const DAY_MINUTES = 1_440;
const USUAL_LIMITS: Limits = { per_day: 4, quiet_from_minute: 22 * 60, quiet_until_minute: 8 * 60 };
/** Pauses before the same request is repeated while another server is asked. */
const PAUSES = [2_000, 4_000, 8_000, 16_000];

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
  decisions: "Entscheidungen nach einem Ereignis",
  decisionsEffect: "Nach einem Ereignis einer Beobachtung trifft der Assistent höchstens eine kurze Entscheidung. "
    + "Er nutzt keine Werkzeuge und startet nichts. Vorschläge warten auf dich.",
  decisionsOn: "Eingeschaltet",
  decisionsOff: "Ausgeschaltet",
  decisionsUnread: "Die Entscheidungen nach einem Ereignis können gerade nicht gelesen werden.",
  decisionsRecent: "Letzte Entscheidungen",
  decisionsNone: "Noch keine Entscheidungen.",
  decisionHidden: "Der Grund kann nicht angezeigt werden.",
  switchOn: "Entscheidungen einschalten",
  changeLimits: "Grenzen ändern",
  switchOff: "Entscheidungen ausschalten",
  limitsDraft: "Entwurf. Noch ist nichts umgeschaltet.",
  perDay: "Höchstens am Tag",
  quietFrom: "Ruhezeit von",
  quietUntil: "Ruhezeit bis",
  quietRule: "Gib zwei verschiedene Uhrzeiten für die Ruhezeit an.",
  checkLimits: "Diese Grenzen prüfen",
  switchOnTitle: "Entscheidungen mit diesen Grenzen einschalten?",
  switchOffTitle: "Entscheidungen ausschalten?",
  turnsOff: "Schaltet die Entscheidungen aus. Was noch offen ist, entfällt.",
  decisionsData: "Zustand und Zeiten der Beobachtung, neue Ergebnisse aus dem Notizbuch und Forschungsthemen gehen an "
    + "dieses Modell. Erinnerungen nicht.",
  decisionsLasting: "Sie bleiben an, bis du sie ausschaltest.",
  confirmOn: "Mit diesen Grenzen einschalten",
  confirmOff: "Jetzt ausschalten",
  switchedOn: "Die Entscheidungen sind eingeschaltet.",
  switchedOff: "Die Entscheidungen sind ausgeschaltet.",
  asking: "Der andere Server wird gefragt. Dieselbe Anfrage wird wiederholt.",
  stillAsking: "Der andere Server wird noch gefragt. Es wurde nichts geändert.",
  askAgain: "Erneut fragen",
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
  decisions_conflict: "Die Entscheidungen oder ihre Bedingungen haben sich inzwischen geändert. "
    + "Es wurde nichts geändert. Lade die Liste neu.",
  decisions_protected: "Das ist für dieses Gerät nicht erlaubt, oder dem Assistenten fehlt ein nutzbares Modell. "
    + "Es wurde nichts geändert.",
};
const refusalNames: Record<Refusal, string> = {
  not_connected: "Dieser Computer hat keine eigene geschützte Verbindung zu diesem Server. Es wurde nichts geändert.",
  not_reachable: "Dieser Server hat nicht geantwortet. Über die Quelle ist nichts bekannt. Es wurde nichts geändert.",
  no_right: "Dieser Server lässt diesen Assistenten eine solche Quelle nicht sehen. Es wurde nichts geändert.",
  not_offered: "Diese Art kann auf diesem Server nicht beobachtet werden. Es wurde nichts geändert.",
  unknown: "Dieser Server hat die Beobachtung aus einem Grund abgelehnt, den diese Version nicht kennt. "
    + "Es wurde nichts geändert.",
};
const waitNames: Record<Wait, string> = {
  another_device: "von einem anderen Gerät eingeschaltet",
  owner_changed: "dieses Gerät oder der Assistent wurde neu eingerichtet",
  hosted_elsewhere: "der Assistent läuft auf einem anderen Server", paused: "der Assistent ist pausiert",
  policy: "die Regeln für den Hintergrund erlauben es nicht", quiet_hours: "es ist Ruhezeit",
  new_work_paused: "neue Arbeit ist pausiert", access: "die Freigabe für die Beobachtungen fehlt",
  model_changed: "das Modell hat sich geändert, schalte es erneut ein",
  daily_limit: "die Tagesgrenze ist erreicht", unknown: "der Grund ist gerade nicht bekannt",
};
const decidedNames: Record<Decided, string> = {
  observe: "Weiter beobachten", answer: "Nachricht an dich", plan: "Vorgeschlagener Plan",
  delegate: "Vorgeschlagener Auftrag", ask: "Frage an dich", wait: "Abwarten",
};
const missingNames: Record<Missing, string> = {
  not_sent: "Die Anfrage wurde nicht gesendet.", timeout: "Das Modell hat nicht rechtzeitig geantwortet.",
  no_answer: "Das Modell hat nicht geantwortet.", invalid_answer: "Die Antwort war nicht verwendbar.",
};
const followedNames: Record<Followed, string> = {
  asking: "das Modell wird gerade gefragt", interrupted: "unbekannt, die Anfrage wird nicht wiederholt",
  pending: "entschieden, dir noch nicht zugestellt", nothing: "es folgt nichts", entered: "in deinem Eingang",
  proposed: "wartet als Vorschlag auf dich", list_full: "nicht vorgeschlagen, zu viele Vorschläge sind offen",
  dropped: "entfallen, die Entscheidungen galten nicht mehr", not_delivered: "konnte nicht zugestellt werden",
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

function readLimits(value: unknown): Limits {
  const limits = fields(value);
  const per_day = count(limits.per_day, MAX_DECISIONS);
  const quiet_from_minute = count(limits.quiet_from_minute, DAY_MINUTES - 1);
  const quiet_until_minute = count(limits.quiet_until_minute, DAY_MINUTES - 1);
  check(per_day > 0 && quiet_from_minute !== quiet_until_minute);
  return { per_day, quiet_from_minute, quiet_until_minute };
}

function readDecision(value: unknown): DecisionRow {
  const row = fields(value);
  const outcome = one(followed, row.outcome);
  const kind = maybe(row.kind, item => one(decidedKinds, item));
  check((kind === null) === (outcome === "asking" || outcome === "interrupted"));
  return {
    at: date(row.at), kind, reason: maybe(row.reason, filled),
    missing: maybe(row.missing, item => one(missingAnswers, item)), outcome,
  };
}

function readDecisions(value: unknown): Decisions {
  const status = fields(value);
  return {
    switch: maybe(status.switch, item => {
      const on = fields(item);
      return {
        limits: readLimits(on.limits), time_zone: filled(on.time_zone),
        used_today: maybe(on.used_today, used => count(used, MAX_DECISIONS)),
        waits_for: maybe(on.waits_for, reason => one(waits, reason)),
      };
    }),
    recent: rows(status.recent, 16, readDecision),
  };
}

/** Whatever is wrong with the decisions never makes the list unreadable. */
function readShown(value: unknown): ShownDecisions {
  if (value === null) return null;
  try {
    return { ...readDecisions(value), writable: flag(fields(value).writable) };
  } catch {
    return "unread";
  }
}

function readTerms(value: unknown): Terms {
  const terms = fields(value);
  return {
    time_zone: filled(terms.time_zone), provider: filled(terms.provider), model: filled(terms.model),
    effort: maybe(terms.effort, filled),
  };
}

function readDecisionsReview(answer: Fields): DecisionsReview {
  const outer = fields(answer.change);
  check(outer.kind === "decisions");
  const change = fields(outer.change);
  check(change.kind === "on" || change.kind === "off");
  const limits = change.kind === "on" ? readLimits(change.limits) : null;
  const terms = maybe(answer.terms, readTerms);
  // Without its terms nobody can judge what is switched on.
  check((limits === null) === (terms === null));
  return {
    status: "decisions_review", valid_ms: count(answer.valid_ms, 90_000), sharing: digits(answer.sharing), limits,
    terms, exact: answer.change, review: token(answer.review), review_until: date(answer.review_until),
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
      case "uncertain":
      case "unavailable":
      case "decisions_conflict":
      case "decisions_protected":
        return { status: answer.status };
      case "protected": return {
        status: "protected",
        // A word of a newer bridge stays a refusal for an unknown reason.
        reason: answer.reason === undefined ? null : refusals.find(item => item === answer.reason) ?? "unknown",
      };
      case "asking":
        check(readChange(answer.change).kind === "create");
        return { status: "asking", sharing: digits(answer.sharing), exact: answer.change };
      case "created": return { status: "created", row: readRow(answer.row) };
      case "watches": {
        const list = rows(answer.rows, 16, readRow);
        check(new Set(list.map(row => row.id)).size === list.length);
        return {
          status: "watches", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), rows: list, next: maybe(answer.next, filled),
          total: maybe(answer.total, item => count(item, 32)),
          // An older bridge does not send them.
          decisions: readShown(answer.decisions ?? null),
        };
      }
      case "decisions_review": return readDecisionsReview(answer);
      case "decisions_applied": return { status: "decisions_applied", decisions: readDecisions(answer.decisions) };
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
  // Project and goal are not offered on another server.
  if (kind !== "session" && kind !== "job") return { kind, [kind]: id };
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

/** Local minutes after midnight as HH:MM. */
function clock(minute: number): string {
  return [Math.floor(minute / 60), minute % 60].map(part => String(part).padStart(2, "0")).join(":");
}

function minuteOf(text: string): number | undefined {
  const found = /^([01]\d|2[0-3]):([0-5]\d)$/.exec(text);
  return found ? Number(found[1]) * 60 + Number(found[2]) : undefined;
}

type LimitsDraft = { per_day: number; from: string; until: string };

export function startLimits(limits: Limits = USUAL_LIMITS): LimitsDraft {
  return {
    per_day: limits.per_day, from: clock(limits.quiet_from_minute), until: clock(limits.quiet_until_minute),
  };
}

/** The switch for the decisions, or undefined while an entry is not valid. */
export function wantedLimits({ per_day, from, until }: LimitsDraft): Fields | undefined {
  const quiet_from_minute = minuteOf(from);
  const quiet_until_minute = minuteOf(until);
  if (!Number.isInteger(per_day) || per_day < 1 || per_day > MAX_DECISIONS || quiet_from_minute === undefined
    || quiet_until_minute === undefined || quiet_from_minute === quiet_until_minute) return undefined;
  return {
    kind: "decisions", change: { kind: "on", limits: { per_day, quiet_from_minute, quiet_until_minute } },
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
      {(kind === "session" || kind === "job") && <IdField label={de.node} value={draft.node} valid={scope(draft.node)}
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

function LimitFacts({ limits, time_zone }: { limits: Limits; time_zone: string }) {
  return <>
    <div><dt>Ruhezeit</dt><dd>{`${clock(limits.quiet_from_minute)} bis ${clock(limits.quiet_until_minute)}`}</dd></div>
    <div><dt>Zeitzone</dt><dd><bdi>{time_zone}</bdi></dd></div>
  </>;
}

/** Off has no numbers, and an unknown use is not zero. */
function SwitchView({ decisions }: { decisions: Decisions }) {
  const on = decisions.switch;
  if (on === null) return <p>{de.decisionsOff}</p>;
  const limit = on.limits.per_day;
  return <>
    <p>{de.decisionsOn}</p>
    <dl className="assistant-facts">
      <div><dt>Heute</dt><dd>
        {on.used_today === null ? `unbekannt, höchstens ${limit}` : `${on.used_today} von ${limit}`}
      </dd></div>
      <LimitFacts limits={on.limits} time_zone={on.time_zone} />
      {on.waits_for !== null && <div><dt>Wartet</dt><dd>{waitNames[on.waits_for]}</dd></div>}
    </dl>
  </>;
}

/** The reason is text of a model and only ever rendered as text. */
function DecisionView({ row }: { row: DecisionRow }) {
  return <dl className="assistant-facts">
    <div><dt>Zeit</dt><dd><Time value={row.at} /></dd></div>
    {row.kind !== null && <>
      <div><dt>Entscheidung</dt><dd>{decidedNames[row.kind]}</dd></div>
      <div><dt>Grund</dt><dd>
        {row.missing !== null ? missingNames[row.missing]
          : row.reason === null ? de.decisionHidden : <bdi>{row.reason}</bdi>}
      </dd></div>
    </>}
    <div><dt>Ergebnis</dt><dd>{followedNames[row.outcome]}</dd></div>
  </dl>;
}

/** The block below the watches. Without an offer it is not there at all, and
 * a failed read is only named if the decisions were shown before. */
function DecisionsView({ decisions, seen, writable, wait, onLimits, onOff }: {
  decisions: ShownDecisions; seen: boolean; writable: boolean; wait: boolean;
  onLimits: (limits: Limits) => void; onOff: () => void;
}) {
  if (decisions === null) return null;
  if (decisions === "unread") return seen ? <p role="status">{de.decisionsUnread}</p> : null;
  const on = decisions.switch;
  return <section aria-label={de.decisions}>
    <h3>{de.decisions}</h3>
    <p>{de.decisionsEffect}</p>
    <SwitchView decisions={decisions} />
    {writable && decisions.writable && <div className="assistant-bar">
      <button disabled={wait} onClick={() => onLimits(on?.limits ?? USUAL_LIMITS)}>
        {on === null ? de.switchOn : de.changeLimits}
      </button>
      {on !== null && <button disabled={wait} onClick={onOff}>{de.switchOff}</button>}
    </div>}
    <h4>{de.decisionsRecent}</h4>
    {decisions.recent.length === 0 && <p>{de.decisionsNone}</p>}
    {decisions.recent.map((row, index) => <DecisionView key={`${index} ${row.at}`} row={row} />)}
  </section>;
}

function LimitsEditor({ draft, ready, onDraft, onPreview }: {
  draft: LimitsDraft; ready: boolean; onDraft: (draft: LimitsDraft) => void; onPreview: (change: Fields) => void;
}) {
  const wanted = wantedLimits(draft);
  return <>
    <h3>{de.decisions}</h3>
    <p>{de.limitsDraft}</p>
    <label>{de.perDay}
      <select value={draft.per_day} onChange={event => onDraft({ ...draft, per_day: Number(event.target.value) })}>
        {Array.from({ length: MAX_DECISIONS }, (_, index) => index + 1)
          .map(number => <option key={number} value={number}>{number}</option>)}
      </select>
    </label>
    <label>{de.quietFrom}
      <input type="time" value={draft.from} onChange={event => onDraft({ ...draft, from: event.target.value })} />
    </label>
    <label>{de.quietUntil}
      <input type="time" value={draft.until} onChange={event => onDraft({ ...draft, until: event.target.value })} />
    </label>
    <p>{de.decisionsEffect}</p>
    {!wanted && <p role="status">{de.quietRule}</p>}
    <button className="primary" disabled={!ready || !wanted}
      onClick={() => { if (wanted) onPreview(wanted); }}>{de.checkLimits}</button>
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
  // The form for the decisions with the entries it started with.
  const [limits, setLimits] = useState<{ start: LimitsDraft; draft: LimitsDraft }>();
  // Whether this view already showed the decisions.
  const [seen, setSeen] = useState(false);
  const [leaving, setLeaving] = useState(false);
  // The request of this view which may wait for another server. A null
  // operation is a preview, built again from the answer.
  const [asked, setAsked] = useState<{ operation: Fields | null; tries: number; until: number }>();
  // When the shown answer ends, counted from its arrival and not from a click.
  const ends = useRef(0);
  if (answer?.status === "watches" && listed !== answer) setListed(answer);
  if (!seen && answer?.status === "watches" && answer.decisions !== null && answer.decisions !== "unread") {
    setSeen(true);
  }
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  useEffect(() => {
    if (valid === undefined) return;
    ends.current = performance.now() + valid;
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

  const again = (sharing: string, exact: unknown) => asked?.operation
    ?? { op: "preview", sharing, change: { ...(exact as Fields), kind: "again" } };
  // No repeat starts after the end of a review.
  const pause = asked && PAUSES[asked.tries];
  const repeats = !!asked && pause !== undefined && performance.now() + pause < asked.until;
  // Closing the view ends the timer. A new view has asked nothing.
  useEffect(() => {
    if (answer?.status !== "asking" || !asked || wait) return;
    const pause = PAUSES[asked.tries];
    if (pause === undefined || performance.now() + pause >= asked.until) return;
    const timer = window.setTimeout(() => {
      setAsked({ ...asked, tries: asked.tries + 1 });
      send(again(answer.sharing, answer.exact));
    }, pause);
    return () => window.clearTimeout(timer);
  }, [data, wait, asked]);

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
        // Only one of the two forms is ever open.
        setDraft(undefined);
        setLimits(undefined);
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
        onPreview={change => {
          if (!open) return;
          setAsked({ operation: null, tries: 0, until: Infinity });
          send({ op: "preview", sharing: open.sharing, change });
        }} />
      <button onClick={() => changed(draft) ? setLeaving(true) : setDraft(undefined)}>{de.back}</button>
    </>);
  }

  if (limits && data !== spent && (open || !fresh || !answer)) {
    const { decisions } = open ?? { decisions: null };
    const ready = decisions !== null && decisions !== "unread" && decisions.writable;
    return shown(<>
      {!ready && <>
        <p role="status">{de.draftExpired}</p>
        {toList(de.reload)}
      </>}
      <LimitsEditor draft={limits.draft} ready={ready && !wait} onDraft={next => setLimits({ ...limits, draft: next })}
        onPreview={change => {
          if (!open || !ready) return;
          setAsked(undefined);
          send({ op: "preview", sharing: open.sharing, change });
        }} />
      <button onClick={() => JSON.stringify(limits.draft) !== JSON.stringify(limits.start) ? setLeaving(true)
        : setLimits(undefined)}>{de.back}</button>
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
  if (answer.status === "decisions_applied") return shown(<>
    <p role="status">{answer.decisions.switch === null ? de.switchedOff : de.switchedOn}</p>
    {answer.decisions.switch !== null && <SwitchView decisions={answer.decisions} />}
    <div className="assistant-bar">{toList(de.list)}</div>
  </>);
  if (answer.status === "asking") {
    const { sharing, exact } = answer;
    // While a request is under way nothing is known about its end.
    const under = busy || repeats;
    return shown(<>
      <p role="status">{under ? de.asking : de.stillAsking}</p>
      <div className="assistant-bar">
        {!under && asked && performance.now() < asked.until && <button disabled={wait} onClick={() => {
          // The review may have ended since this was rendered.
          if (performance.now() >= asked.until) {
            setAsked(undefined);
            return;
          }
          setAsked({ ...asked, tries: 0 });
          send(again(sharing, exact));
        }}>{de.askAgain}</button>}
        {toList(de.list)}
      </div>
    </>);
  }
  if (answer.status === "protected" && answer.reason !== null) return notice(refusalNames[answer.reason]);
  if (answer.status !== "watches" && answer.status !== "review" && answer.status !== "decisions_review") {
    return notice(outcomes[answer.status]);
  }
  if (!fresh) return notice(de.expired);

  if (answer.status === "decisions_review") {
    const { sharing, exact, review, review_until, terms } = answer;
    const title = answer.limits === null ? de.switchOffTitle : de.switchOnTitle;
    return shown(<div role="group" aria-label={title}>
      <h3>{title}</h3>
      {answer.limits === null || terms === null ? <p>{de.turnsOff}</p> : <>
        <dl className="assistant-facts">
          <div><dt>{de.perDay}</dt><dd>{answer.limits.per_day}</dd></div>
          <LimitFacts limits={answer.limits} time_zone={terms.time_zone} />
          <div><dt>Modell</dt><dd>
            <bdi>{terms.provider}</bdi>, <bdi>{terms.model}</bdi>{terms.effort !== null && ` · ${terms.effort}`}
          </dd></div>
        </dl>
        <p>{de.decisionsData}</p>
        <p>{de.decisionsLasting}</p>
        <p>{de.decisionsEffect}</p>
      </>}
      <div className="assistant-bar">
        <button className="primary" disabled={wait} onClick={() => {
          setSpent(data);
          setLimits(undefined);
          setAsked(undefined);
          send({ op: "apply", sharing, change: exact, review, review_until });
        }}>{answer.limits === null ? de.confirmOff : de.confirmOn}</button>
        {toList(de.back)}
      </div>
    </div>);
  }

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
          const operation = { op: "apply", sharing, change: exact, review, review_until };
          setAsked({ operation, tries: 0, until: ends.current });
          send(operation);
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
      {answer.writable && <button disabled={wait} onClick={() => {
        setAsked(undefined);
        send({
          op: "preview", sharing: answer.sharing, change: { kind: "remove", id: row.id, expected: row.revision },
        });
      }}>{de.remove}</button>}
    </article>)}
    <DecisionsView decisions={answer.decisions} seen={seen} writable={answer.writable} wait={wait}
      onLimits={start => {
        const draft = startLimits(start);
        setLimits({ start: draft, draft });
      }}
      onOff={() => {
        setAsked(undefined);
        send({ op: "preview", sharing: answer.sharing, change: { kind: "decisions", change: { kind: "off" } } });
      }} />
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
