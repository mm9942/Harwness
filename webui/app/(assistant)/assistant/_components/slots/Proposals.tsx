import { useEffect, useMemo, useRef, useState, type JSX, type ReactNode } from "react";

import { isProjectThread, isToken, type History, type Message as Shown } from "@/lib/assistant";
import type { MessageProps, Slot, SlotProps } from "./slot";

// Suggestions that the host read from the user's own messages. All words in
// them are foreign text and only ever rendered as text. A suggestion has no
// effect before its exact preview and one deliberate confirmation. Nothing is
// previewed or confirmed by opening or sending. A decision without an answer
// is never sent again, and only its state is read. Every conversation has its
// own suggestions, and an answer about another one is never shown.

const decisions = ["confirm", "dismiss", "retract"] as const;
type Decision = (typeof decisions)[number];
type Target = { kind: string; label: string };
type Rule = { kind: "daily" } | { kind: "weekdays"; days: string[] } | { kind: "month_day"; day: number };
type End = { kind: "until"; at: string } | { kind: "count"; runs: number };
type Repeat = { rule: Rule; end: End | null };
type Edit = { field: string; value: string | string[] | null };
type Wish =
  | { kind: "remember"; text: string; scope: string | null; context: string | null }
  | { kind: "skip_conversation" | "do_not_generalize" };
/** Null is a part that is still open or was not named. It is never zero. */
type Body =
  | { kind: "note"; text: string }
  | { kind: "checklist"; title: string | null; items: string[] }
  | {
    kind: "remind" | "reflect" | "briefing"; text: string; due_at: string | null; time_zone: string;
    repeat: Repeat | null;
  }
  | {
    kind: "survey"; target: Target | null; text: string; due_at: string | null; time_zone: string;
    repeat: Repeat | null;
  }
  | {
    kind: "research"; topic: string; url: string | null; due_at: string | null; time_zone: string;
    repeat: Repeat | null;
  }
  | { kind: "watch"; target: Target | null; condition: string; expires_at: string | null }
  | { kind: "plan"; objective: string }
  | { kind: "execute"; objective: string; workspace: string | null }
  | { kind: "correct"; target: Target; text: string }
  | { kind: "cancel"; target: Target | null }
  | { kind: "persona_patch"; fields: Edit[] }
  | { kind: "learning_wish"; wish: Wish };
type Row = {
  id: string; message: string;
  /** Null means that this page does not know the suggestion in full. */
  body: Body | null;
  state: string; question: string | null; candidates: Target[]; block: string | null;
  receipt: (Target & { recorded_at: string }) | null; expires_at: string;
  confirm: boolean; dismiss: boolean; retract: boolean;
  /** A decision was sent and has no final answer. */
  unsettled: boolean;
};
type Outcome = { kind: string; id: string | null; reason: string | null };
type Review = { review: string; id: string; decision: Decision; valid_ms: number };
type Answer = {
  /** Null is the main conversation. */
  thread: string | null;
  writable: boolean; partial: boolean; rows: Row[]; outcome: Outcome | null; review: Review | null;
};

/** Pauses before each look at a decision without an answer. Later the person asks. */
const delays = [2_000, 4_000, 8_000, 15_000, 30_000];
/** The host reads a message for suggestions only after its reply. */
const later = 4_000;
/** The first read for a message and exactly one later one. */
const reads = 2;
const attempts = 3;

const kindNames: Record<Body["kind"], string> = {
  note: "Notiz", checklist: "Checkliste", remind: "Erinnerung", research: "Recherche", watch: "Beobachtung",
  plan: "Plan", execute: "Auftrag", correct: "Korrektur im Gedächtnis", cancel: "Eintrag beenden",
  persona_patch: "Änderung der Persönlichkeit", learning_wish: "Lernwunsch",
  reflect: "Später noch einmal überlegen", briefing: "Regelmäßiger Überblick", survey: "Themenrecherche",
};
const stateNames: Record<string, string> = {
  pending: "Wartet auf deine Entscheidung", needs_answer: "Braucht noch eine Antwort",
  confirmed: "Bestätigt, noch nicht begonnen",
  started: "Wird gerade ausgeführt. Zurückziehen ist nicht mehr möglich.",
  applied: "Übernommen", failed: "Konnte nicht übernommen werden",
  uncertain: "Der Ausgang ist unbekannt. Es wird nicht wiederholt.",
  dismissed: "Verworfen", retracted: "Zurückgezogen", expired: "Abgelaufen",
};
const questions: Record<string, string> = {
  time: "Wann soll das geschehen?", source: "Welche Adresse ist gemeint?",
  schedule: "Welcher Termin ist gemeint?", target: "Welcher Eintrag ist gemeint?",
};
const blocks: Record<string, string> = {
  not_supported: "Der Server kann diesen Vorschlag nicht ausführen.",
  not_enrolled: "Dieses Gerät darf das noch nicht. Der Eigentümer kann es auf dem Server erlauben, "
    + "siehe harw uia capabilities.",
  paused: "Neue Arbeit ist gerade pausiert.",
  expired: "Die Zeit für diesen Vorschlag ist abgelaufen.",
};
const targetNames: Record<string, string> = {
  schedule: "Termin", work: "Auftrag", session: "Sitzung", goal: "Ziel", project: "Projekt",
  memory: "Gedächtniseintrag", note: "Notiz", persona: "Persönlichkeit", conversation: "Gespräch",
  watch: "Beobachtung", topic: "Recherchethema",
};
const conditions: Record<string, string> = {
  needs_input: "Eine Frage oder Freigabe wartet", completed: "Abschluss", failed: "Fehlschlag",
  stale: "Kein Fortschritt mehr", changed: "Jede Änderung",
};
const weekdays: Record<string, string> = {
  monday: "Montag", tuesday: "Dienstag", wednesday: "Mittwoch", thursday: "Donnerstag", friday: "Freitag",
  saturday: "Samstag", sunday: "Sonntag",
};
const scopes: Record<string, string> = {
  instance: "überall", converse: "in Gesprächen", explain: "in Erklärungen",
  explore_idea: "beim Erkunden von Ideen", draft: "in Entwürfen", plan: "in Plänen",
};
const wishes = {
  skip_conversation: "Dieses Gespräch bleibt aus Lernen und Gedächtnis heraus.",
  do_not_generalize: "Aus dieser Nachricht wird nichts Allgemeines abgeleitet.",
};
const personaFields: Record<string, string> = {
  name: "Name", self_description: "Selbstbeschreibung", gender: "Geschlecht", pronouns: "Pronomen",
  form_of_address: "Anrede der UIA", user_form_of_address: "Anrede für dich", language: "Sprache", age: "Alter",
  traits: "Eigenschaften", humor: "Humor", communication_style: "Kommunikationsstil",
  working_style: "Arbeitsstil", interests: "Interessen", relationship_style: "Beziehungsstil",
  initiative: "Initiative", anniversary: "Jahrestag",
};
const initiatives: Record<string, string> = {
  reactive: "Wartet auf deine Anfrage", proactive: "Macht eigene Vorschläge",
};
const anniversaries: Record<string, string> = {
  off: "Kein Hinweis", notify: "Hinweis gewünscht. Den Zeitplan gibst du weiterhin getrennt frei.",
};
const leaps: Record<string, string> = {
  february_28: "29. Februar zählt am 28. Februar", march_1: "29. Februar zählt am 1. März",
};
const outcomes: Record<string, string> = {
  changed: "Der Vorschlag hat sich geändert. Es wurde nichts bestätigt. Prüfe den aktuellen Stand.",
  refused: "Der Server hat das nicht zugelassen. Es wurde nichts geändert.",
  protected: "Dieses Gerät darf hier nicht entscheiden. Es wurde nichts geändert.",
  expired: "Die Prüfung ist abgelaufen. Es wurde nichts gesendet. Bitte erneut prüfen.",
  uncertain: "Die Antwort fehlt. Die Entscheidung wird nicht erneut gesendet.",
  unsettled: "Eine frühere Entscheidung ist noch offen. Prüfe zuerst ihren Stand.",
  not_received: "Der Server kennt diese Entscheidung noch nicht. Prüfe den Stand gleich noch einmal.",
  not_done: "Die Entscheidung ist nicht beim Server angekommen. Es wurde nichts geändert.",
  busy: "Der Server ist noch beschäftigt. Versuche es gleich erneut.",
  unavailable: "Die Vorschläge lassen sich gerade nicht lesen.",
};
const checks: Record<Decision, string> = {
  confirm: "Prüfen und bestätigen", dismiss: "Verwerfen", retract: "Zurückziehen",
};
const confirms: Record<Decision, string> = {
  confirm: "Jetzt bestätigen", dismiss: "Jetzt verwerfen", retract: "Jetzt zurückziehen",
};
const effects: Record<Decision, string> = {
  confirm: "Genau diese Wirkung wird einmal ausgeführt.",
  dismiss: "Der Vorschlag wird verworfen. Er bewirkt dann nichts.",
  retract: "Der Vorschlag wird zurückgezogen, solange er noch nicht begonnen hat.",
};
const unsupported = "Nicht unterstützt";
const stillOpen = "noch offen";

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
  check(typeof value === "string" && value.trim() !== "");
  return value;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function count(value: unknown, min: number, max: number): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= min && value <= max);
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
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
function known(names: Record<string, string>, value: unknown): string {
  const found = filled(value);
  check(Object.hasOwn(names, found));
  return found;
}
function list<T>(value: unknown, limit: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= limit);
  return value.map(item => read(item));
}
// The host leaves out a part that is still open or was not named.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === undefined || value === null ? null : read(value);
}

function readTarget(value: unknown): Target {
  const target = fields(value);
  return { kind: filled(target.kind), label: filled(target.label) };
}

/** A target of a known kind. A decision must never rest on an unknown one. */
function knownTarget(value: unknown): Target {
  const target = readTarget(value);
  known(targetNames, target.kind);
  return target;
}

function readRepeat(value: unknown): Repeat {
  const repeat = fields(value);
  const rule = fields(repeat.rule);
  return {
    rule: rule.kind === "daily" ? { kind: "daily" }
      : rule.kind === "weekdays" ? { kind: "weekdays", days: list(rule.days, 7, day => known(weekdays, day)) }
        : { kind: one(["month_day"], rule.kind), day: count(rule.day, 1, 31) },
    end: maybe(repeat.end, value => {
      const end = fields(value);
      return end.kind === "until" ? { kind: "until", at: date(end.at) }
        : { kind: one(["count"], end.kind), runs: count(end.runs, 1, 65_535) };
    }),
  };
}

function day(value: unknown): string {
  const [year, month, date] = filled(value).split("-");
  check(!!year && !!month && !!date);
  return `${date}.${month}.${year}`;
}

function readAge(value: unknown): string {
  const age = fields(value);
  const zone = () => `${filled(age.time_zone)} · ${word(leaps, known(leaps, age.leap_day))}`;
  switch (age.mode) {
    case "unspecified": return "Kein Alter";
    case "fixed": return `Immer ${count(age.years, 0, 9_999)} Jahre`;
    case "birth_date": return `Geburtsdatum ${day(age.birth_date)} · ${zone()}`;
    case "anchored": {
      const birthday = maybe(age.birthday, value => {
        const found = fields(value);
        return `Geburtstag am ${count(found.day, 1, 31)}.${count(found.month, 1, 12)}.`;
      }) ?? "Geburtstag am Stichtag";
      return `${count(age.years, 0, 9_999)} Jahre am ${day(age.as_of_local_date)} · ${birthday} · ${zone()}`;
    }
    default: throw Error();
  }
}

/** The new value in words. Null uses the inherited value again. */
function readEdit(value: unknown): Edit {
  const row = fields(value);
  const field = known(personaFields, row.field);
  const edit = fields(row.edit);
  if (edit.kind === "inherit") return { field, value: null };
  check(edit.kind === "set");
  const found = fields(edit.value);
  switch (found.kind) {
    case "text": return { field, value: filled(found.text) };
    case "labels": return { field, value: list(found.labels, 256, filled) };
    case "age": return { field, value: readAge(found.age) };
    case "initiative": return { field, value: word(initiatives, known(initiatives, found.initiative)) };
    case "anniversary": return { field, value: word(anniversaries, known(anniversaries, found.anniversary)) };
    default: throw Error();
  }
}

function readWish(value: unknown): Wish {
  const wish = fields(value);
  return wish.kind === "remember" ? {
    kind: "remember", text: filled(wish.text), scope: maybe(wish.scope, scope => known(scopes, scope)),
    context: maybe(wish.context, filled),
  } : { kind: one(["skip_conversation", "do_not_generalize"], wish.kind) };
}

function readBody(value: unknown): Body {
  const body = fields(value);
  const timed = () => ({
    due_at: maybe(body.due_at, date), time_zone: filled(body.time_zone), repeat: maybe(body.repeat, readRepeat),
  });
  switch (body.kind) {
    case "note": return { kind: "note", text: filled(body.text) };
    case "checklist": return {
      kind: "checklist", title: maybe(body.title, filled), items: list(body.items, 32, filled),
    };
    case "remind": case "reflect": case "briefing": return {
      kind: body.kind, text: filled(body.text), ...timed(),
    };
    case "survey": return {
      kind: "survey", target: maybe(body.target, knownTarget), text: filled(body.text), ...timed(),
    };
    case "research": return {
      kind: "research", topic: filled(body.topic), url: maybe(body.url, filled), ...timed(),
    };
    case "watch": return {
      kind: "watch", target: maybe(body.target, knownTarget), condition: known(conditions, body.condition),
      expires_at: maybe(body.expires_at, date),
    };
    case "plan": return { kind: "plan", objective: filled(body.objective) };
    case "execute": return {
      kind: "execute", objective: filled(body.objective), workspace: maybe(body.workspace, filled),
    };
    case "correct": return { kind: "correct", target: knownTarget(body.target), text: filled(body.text) };
    case "cancel": return { kind: "cancel", target: maybe(body.target, knownTarget) };
    case "persona_patch": {
      const edits = list(body.fields, 256, readEdit);
      check(edits.length > 0);
      return { kind: "persona_patch", fields: edits };
    }
    case "learning_wish": return { kind: "learning_wish", wish: readWish(body.wish) };
    default: throw Error();
  }
}

/** What this page cannot show in full never gets a confirmation. */
function readKnown(row: Fields, state: string): Body | null {
  try {
    check(Object.hasOwn(stateNames, state));
    return readBody(row.body);
  } catch {
    return null;
  }
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const state = filled(row.state);
  const body = readKnown(row, state);
  return {
    id: filled(row.id), message: filled(row.message), body, state, question: maybe(row.question, filled),
    candidates: list(row.candidates, 8, readTarget), block: maybe(row.block, filled),
    receipt: maybe(row.receipt, value => ({ ...readTarget(value), recorded_at: date(fields(value).recorded_at) })),
    expires_at: date(row.expires_at), confirm: flag(row.confirm) && body !== null, dismiss: flag(row.dismiss),
    retract: flag(row.retract), unsettled: flag(row.unsettled),
  };
}

/** `undefined` means unreadable or not offered. This never throws. */
export function readProposals(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    if (answer.status !== "proposals") return undefined;
    const rows = list(answer.rows, 256, readRow);
    check(new Set(rows.map(row => row.id)).size === rows.length);
    return {
      thread: maybe(answer.thread, filled), writable: flag(answer.writable), partial: flag(answer.partial), rows,
      outcome: maybe(answer.outcome, value => {
        const outcome = fields(value);
        return {
          kind: filled(outcome.kind), id: maybe(outcome.id, filled), reason: maybe(outcome.reason, filled),
        };
      }),
      review: maybe(answer.review, value => {
        const review = fields(value);
        return {
          review: token(review.review), id: filled(review.id), decision: one(decisions, review.decision),
          valid_ms: count(review.valid_ms, 0, 90_000),
        };
      }),
    };
  } catch {
    return undefined;
  }
}

/** The message below which a suggestion stands: the reply to its source, or
 * the source itself. Undefined means that the source is not on display. */
export function anchorOf(
  messages: readonly Pick<Shown, "id" | "role" | "opening">[], source: string,
): string | undefined {
  const at = messages.findIndex(message => message.id === source);
  if (at < 0) return undefined;
  const reply = messages[at + 1];
  return reply?.role === "assistant" && !reply.opening ? reply.id : source;
}

function useAnswer(state: SlotProps["state"]): { data: unknown; answer: Answer | undefined } {
  const data = state.domains?.proposals;
  const answer = useMemo(() => readProposals(data), [data]);
  // The last answer stays after a change of the conversation. It then counts
  // as missing, so that the list is read again.
  if (answer && answer.thread !== (state.history?.thread ?? null)) return { data: undefined, answer: undefined };
  return { data, answer };
}

function send(run: SlotProps["run"], step: Record<string, unknown>) {
  void run({ action: "domain", domain: "proposals", operation: step });
}

// A card that is shown again must not restart the clock of its review.
const seen = new WeakMap<object, number>();

function seenAt(data: unknown): number {
  const now = Date.now();
  if (typeof data !== "object" || data === null) return now;
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return since;
}

function useEnded(until: number): boolean {
  const [ended, setEnded] = useState<number>();
  useEffect(() => {
    const timer = window.setTimeout(() => setEnded(until), Math.max(0, until - Date.now()));
    return () => window.clearTimeout(timer);
  }, [until]);
  return ended === until;
}

/** The time zone of the suggestion counts, not the one of this device. */
function zoned(value: string, zone: string): string {
  try {
    const time = new Date(value).toLocaleString("de-DE", { timeZone: zone, dateStyle: "full", timeStyle: "short" });
    return `${time} (${zone})`;
  } catch {
    return `${value} (${zone})`;
  }
}

function repeated({ rule, end }: Repeat, zone: string): string {
  const rhythm = rule.kind === "daily" ? "Jeden Tag"
    : rule.kind === "weekdays" ? `Jede Woche: ${rule.days.map(day => word(weekdays, day)).join(", ")}`
      : `Jeden Monat am ${rule.day}.`;
  return `${rhythm} · ${end === null ? "kein Ende genannt"
    : end.kind === "until" ? `bis ${zoned(end.at, zone)}` : end.runs === 1 ? "einmal" : `${end.runs}-mal`}`;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Text({ children }: { children: string }) {
  return <p className="harw-data-block-text"><bdi>{children}</bdi></p>;
}

function Fact({ name, children }: { name: string; children: ReactNode }) {
  return <div><dt>{name}</dt><dd>{children}</dd></div>;
}

function TargetText({ target }: { target: Target }) {
  return <>{word(targetNames, target.kind)}: <bdi>{target.label}</bdi></>;
}

/** Without a repetition something happens once. Where it always `repeats`, that part is still open. */
function When({ body, repeats }: {
  body: { due_at: string | null; time_zone: string; repeat: Repeat | null }; repeats?: boolean;
}) {
  return <>
    <Fact name="Zeit">{body.due_at === null ? stillOpen
      : <time dateTime={body.due_at}><bdi>{zoned(body.due_at, body.time_zone)}</bdi></time>}</Fact>
    {body.repeat !== null ? <Fact name="Wiederholung"><bdi>{repeated(body.repeat, body.time_zone)}</bdi></Fact>
      : repeats && <Fact name="Wiederholung">{stillOpen}</Fact>}
  </>;
}

/** The whole effect. No text is ever shortened here. */
function Effect({ body }: { body: Body }): JSX.Element {
  switch (body.kind) {
    case "note": return <Text>{body.text}</Text>;
    case "checklist": return <>
      {body.title !== null && <p><strong><bdi>{body.title}</bdi></strong></p>}
      <ul>{body.items.map((item, index) => <li key={index}><bdi>{item}</bdi></li>)}</ul>
    </>;
    case "remind": case "reflect": case "briefing": return <>
      <Text>{body.text}</Text>
      <dl className="assistant-facts"><When body={body} repeats={body.kind === "briefing"} /></dl>
    </>;
    case "survey": return <>
      <Text>{body.text}</Text>
      <dl className="assistant-facts">
        <Fact name="Thema">{body.target === null ? stillOpen : <TargetText target={body.target} />}</Fact>
        <When body={body} />
      </dl>
    </>;
    case "research": return <>
      <Text>{body.topic}</Text>
      <dl className="assistant-facts">
        <Fact name="Adresse">{body.url === null ? stillOpen : <bdi>{body.url}</bdi>}</Fact>
        <When body={body} />
      </dl>
    </>;
    case "watch": return <dl className="assistant-facts">
      <Fact name="Ziel">{body.target === null ? stillOpen : <TargetText target={body.target} />}</Fact>
      <Fact name="Meldet">{word(conditions, body.condition)}</Fact>
      <Fact name="Dauer">{body.expires_at === null ? "bis du sie entfernst" : <>bis <Time value={body.expires_at} /></>}</Fact>
    </dl>;
    case "plan": return <Text>{body.objective}</Text>;
    case "execute": return <>
      <Text>{body.objective}</Text>
      <dl className="assistant-facts">
        <Fact name="Arbeitsbereich">{body.workspace === null ? "nicht genannt" : <bdi>{body.workspace}</bdi>}</Fact>
      </dl>
    </>;
    case "correct": return <>
      <dl className="assistant-facts"><Fact name="Eintrag"><TargetText target={body.target} /></Fact></dl>
      <p>Neuer Text:</p>
      <Text>{body.text}</Text>
    </>;
    case "cancel": return <dl className="assistant-facts">
      <Fact name="Wird beendet">{body.target === null ? stillOpen : <TargetText target={body.target} />}</Fact>
    </dl>;
    case "persona_patch": return <dl className="assistant-facts">{body.fields.map(({ field, value }) =>
      <Fact key={field} name={word(personaFields, field)}>{value === null ? "Geerbten Wert verwenden"
        : typeof value === "string" ? <bdi>{value}</bdi>
          : value.length === 0 ? "Bewusst leer"
            : <ul>{value.map(label => <li key={label}><bdi>{label}</bdi></li>)}</ul>}</Fact>)}</dl>;
    case "learning_wish": {
      const { wish } = body;
      return wish.kind !== "remember" ? <p>{wishes[wish.kind]}</p> : <>
        <Text>{wish.text}</Text>
        {(wish.scope !== null || wish.context !== null) && <dl className="assistant-facts">
          {wish.scope !== null && <Fact name="Gilt">{word(scopes, wish.scope)}</Fact>}
          {wish.context !== null && <Fact name="Zusammenhang"><bdi>{wish.context}</bdi></Fact>}
        </dl>}
      </>;
    }
  }
}

/** Kinds whose entries also have a view of their own. The one for learning
 * changes only the main conversation. */
function hasEditor(body: Body, named: boolean): boolean {
  return ["persona_patch", "watch", "cancel", "execute"].includes(body.kind)
    || (!named && body.kind === "learning_wish" && body.wish.kind === "skip_conversation");
}

function Change({ body, named }: { body: Body; named: boolean }) {
  return <p>Schreibe es im Chat so, wie du es möchtest, und verwirf dann diesen Vorschlag.
    {hasEditor(body, named) && " Du kannst den Eintrag auch in seinem eigenen Bereich der Verwaltung ändern."}</p>;
}

function outcomeText({ kind, reason }: Outcome): string | undefined {
  if (!Object.hasOwn(outcomes, kind)) return undefined;
  return outcomes[kind]! + (reason === null ? "" : ` ${word(blocks, reason)}`);
}

function Confirm({ review, data, busy, run }: {
  review: Review; data: unknown; busy: boolean; run: SlotProps["run"];
}) {
  const until = useMemo(() => seenAt(data) + review.valid_ms, [data, review.valid_ms]);
  const ended = useEnded(until);
  return <div role="group" aria-label="Entscheidung bestätigen">
    {ended ? <p role="status">Die Prüfung ist abgelaufen. Bitte erneut prüfen.</p> : <>
      <p>{effects[review.decision]}</p>
      <p>Gültig noch bis {new Date(until).toLocaleTimeString("de-DE")}</p>
    </>}
    <div className="assistant-bar">
      {!ended && <button className="primary" disabled={busy}
        onClick={() => send(run, { op: "apply", review: review.review })}>{confirms[review.decision]}</button>}
      <button disabled={busy} onClick={() => send(run, { op: "list" })}>Abbrechen</button>
    </div>
  </div>;
}

function Card({ row, answer, data, busy, run }: {
  row: Row; answer: Answer; data: unknown; busy: boolean; run: SlotProps["run"];
}): JSX.Element {
  const [changing, setChanging] = useState(false);
  const { body } = row;
  const waits = row.state === "pending" || row.state === "needs_answer";
  // A confirmation needs the whole effect on display.
  const review = answer.review?.id === row.id && (body !== null || answer.review.decision !== "confirm")
    ? answer.review : null;
  const result = answer.outcome?.id === row.id ? outcomeText(answer.outcome) : undefined;
  const unanswered = row.unsettled && waits;
  return <article>
    <h4>Vorschlag{body !== null && `: ${kindNames[body.kind]}`}</h4>
    {body === null ? <p>Dieser Vorschlag wird von dieser Seite nicht unterstützt.</p> : <Effect body={body} />}
    <p role="status">{word(stateNames, row.state)}</p>
    {row.state === "applied" && <p>Das bestätigt nur die Übernahme, nicht das Ergebnis.</p>}
    {row.receipt !== null && <p>
      <TargetText target={row.receipt} /> · Beleg vom <Time value={row.receipt.recorded_at} />
    </p>}
    {row.question !== null && <>
      <p>{word(questions, row.question)}</p>
      {row.candidates.length > 0 && <ul>{row.candidates.map((target, index) =>
        <li key={index}><TargetText target={target} /></li>)}</ul>}
      <p>Antworte darauf mit einer neuen Nachricht im Chat.</p>
    </>}
    {waits && row.block !== null && <p>{word(blocks, row.block)}</p>}
    {waits && <p><small>Der Vorschlag gilt bis <Time value={row.expires_at} />.</small></p>}
    {result !== undefined && <p role="status">{result}</p>}
    {unanswered && answer.outcome?.id !== row.id && <p role="status">{outcomes.uncertain}</p>}
    {row.unsettled && <button disabled={busy} onClick={() => send(run, { op: "status", id: row.id })}>Stand prüfen</button>}
    {!answer.writable && <p>Dieses Gerät darf Vorschläge nur lesen.</p>}
    {review !== null ? <Confirm review={review} data={data} busy={busy} run={run} />
      : answer.writable && !row.unsettled && <>
        <div className="assistant-bar">
          {decisions.filter(decision => row[decision]).map(decision => <button key={decision} disabled={busy}
            onClick={() => send(run, { op: "preview", id: row.id, decision })}>{checks[decision]}</button>)}
          {waits && body !== null && <button disabled={busy} aria-expanded={changing}
            onClick={() => setChanging(open => !open)}>Ändern</button>}
        </div>
        {waits && body !== null && changing && <Change body={body} named={answer.thread !== null} />}
      </>}
  </article>;
}

/** The conversation of a project has no suggestions. */
function shownHistory({ history }: SlotProps["state"]): History | undefined {
  return isProjectThread(history?.thread) ? undefined : history;
}

/** The views that every read closes, here and in the bridge. */
function isElsewhere(state: SlotProps["state"]): boolean {
  return !!(state.notebook || state.management || state.setup || state.incidents || state.settings
    || state.lifecycle || state.cycle);
}

// `run` silently drops a call while another one is active. Only a new answer
// ends a read, and it gives up after a few attempts.
function useList(wanted: boolean, newest: string | undefined, data: unknown, run: SlotProps["run"]) {
  const progress = useRef<{ newest?: string; done: number; tries: number; asked: boolean; before: unknown }>({
    done: 0, tries: 0, asked: false, before: undefined,
  });
  useEffect(() => {
    if (newest === undefined) return;
    const answered = progress.current.asked && data !== progress.current.before && data !== undefined;
    // After a new message or without its former answer everything starts again.
    if (progress.current.newest !== newest
      || (data === undefined && (progress.current.done > 0 || progress.current.before !== undefined))) {
      progress.current = { newest, done: 0, tries: 0, asked: false, before: undefined };
    } else if (answered) {
      progress.current = { newest, done: progress.current.done + 1, tries: 0, asked: false, before: undefined };
    }
    const now = progress.current;
    if (!wanted || now.done >= reads || now.tries >= attempts) return;
    const timer = window.setTimeout(() => {
      progress.current = { ...now, tries: now.tries + 1, asked: true, before: data };
      send(run, { op: "list" });
    }, now.done === 0 && now.tries === 0 ? 0 : later);
    return () => window.clearTimeout(timer);
  }, [wanted, newest, data, run]);
}

/** Follows a decision without an answer with a few growing pauses. It only reads. */
function useFollow(wanted: boolean, answer: Answer | undefined, run: SlotProps["run"]) {
  const looks = useRef(new Map<string, number>());
  useEffect(() => {
    if (!answer) return;
    const open = answer.rows.filter(row => row.unsettled).map(row => row.id);
    for (const id of looks.current.keys()) if (!open.includes(id)) looks.current.delete(id);
    if (!wanted) return;
    const id = open.find(id => (looks.current.get(id) ?? 0) < delays.length);
    if (id === undefined) return;
    const look = looks.current.get(id) ?? 0;
    const timer = window.setTimeout(() => {
      looks.current.set(id, look + 1);
      send(run, { op: "status", id });
    }, delays[look]);
    return () => window.clearTimeout(timer);
  }, [wanted, answer, run]);
}

// Always mounted. It reads the list and shows what does not stand below a
// message. Every step in the bridge ends an open review, so it waits for one.
function Header({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const { data, answer } = useAnswer(state);
  const history = shownHistory(state);
  // An answer that says "unsupported" or is unreadable ends the reading.
  const refused = data !== undefined && !answer;
  const wanted = !!history && !refused && !busy && !session.pending && !answer?.review && !isElsewhere(state);
  useList(wanted, history?.messages.at(-1)?.id, data, run);
  useFollow(wanted, answer, run);
  if (!answer || !history) return null;
  // The page puts no functions below the messages of a named conversation, so
  // all of its suggestions stand here.
  const named = answer.thread !== null;
  const rest = named ? answer.rows
    : answer.rows.filter(row => anchorOf(history.messages, row.message) === undefined);
  const { outcome } = answer;
  const orphan = outcome !== null && answer.rows.length > 0 && !answer.rows.some(row => row.id === outcome.id)
    ? outcomeText(outcome) : undefined;
  if (rest.length === 0 && !answer.partial && orphan === undefined) return null;
  return <>
    {orphan !== undefined && <p role="status">{orphan}</p>}
    {(rest.length > 0 || answer.partial) && <details className="assistant-document" open={named}>
      <summary>{named ? "Vorschläge aus diesem Gespräch" : "Vorschläge zu früheren Nachrichten"} ({rest.length})</summary>
      {rest.map(row => <Card key={row.id} row={row} answer={answer} data={data} busy={busy} run={run} />)}
      {answer.partial && <p>Es gibt weitere Vorschläge, die hier nicht gezeigt werden.</p>}
    </details>}
  </>;
}

function Message({ message, state, busy, run }: MessageProps): JSX.Element | null {
  const { data, answer } = useAnswer(state);
  const history = shownHistory(state);
  // The header shows those of a named conversation.
  if (!answer || !history || answer.thread !== null) return null;
  const rows = answer.rows.filter(row => anchorOf(history.messages, row.message) === message.id);
  if (rows.length === 0) return null;
  return <>{rows.map(row => <Card key={row.id} row={row} answer={answer} data={data} busy={busy} run={run} />)}</>;
}

// Suggestions for the owner to decide on.
export const proposals: Slot = { header: Header, message: Message };
