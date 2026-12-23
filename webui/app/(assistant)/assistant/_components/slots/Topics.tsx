import { useEffect, useMemo, useState, type JSX, type ReactNode } from "react";

import { isToken } from "@/lib/assistant";
import type { Slot, SlotProps } from "./slot";

// Research topics. Saving a text decides no hypothesis, and nothing here
// starts a check or grants network access. Every change is previewed by the
// host and then sent once. Topic texts, addresses, excerpts and proposals are
// foreign text and only ever rendered as text, never as a link. A draft lives
// in this view only. `sharing` belongs to the topics and `checks_sharing` to
// the finished checks: the two never replace each other.

const states = ["active", "paused", "closed"] as const;
type TopicState = (typeof states)[number];
const verdicts = ["open", "supported", "weakened", "rejected"] as const;
type Verdict = (typeof verdicts)[number];
const stances = ["for", "against"] as const;
type Stance = (typeof stances)[number];
const actors = ["owner", "assistant"] as const;
type Actor = (typeof actors)[number];
const evidenceStates = ["available", "withdrawn", "expired"] as const;
type EvidenceState = (typeof evidenceStates)[number];

type Row = {
  id: string; revision: string; title: string; state: TopicState; updated_at: string;
  next_review_at: string | null; questions: number; hypotheses: number; evidence: number;
  needs_review: boolean;
};
type Proposal = { status: Verdict; reason: string; proposed_at: string };
type Earlier = { status: Verdict; reason: string | null; at: string; by: Actor };
type Hypothesis = {
  id: string; statement: string; status: Verdict; reason: string | null; reviewed_at: string | null;
  supporting: number; opposing: number; unavailable: number; needs_review: boolean;
  proposal: Proposal | null; history: Earlier[];
};
type Topic = {
  row: Row; objective: string; questions: string[]; hypotheses: Hypothesis[];
  baseline: string | null; gaps: string[]; stopping: string[];
};
type Content = {
  title: string; objective: string; questions: string[]; hypotheses: { id: string; statement: string }[];
  baseline: string | null; gaps: string[]; next_review_at: string | null; stopping: string[];
};
type Edit =
  | { kind: "save"; content: Content }
  | { kind: "add_evidence"; hypothesis: string | null; stance: Stance | null; schedule: string; run: string }
  | { kind: "review_hypothesis"; hypothesis: string; status: Verdict; reason: string }
  | { kind: "set_state"; state: TopicState };
type Evidence = {
  hypothesis: string | null; stance: Stance | null; url: string | null; observed_at: string; state: EvidenceState;
};
type Check = { schedule: string; url: string | null; term: string | null; last_run_at: string | null };
type Finding = { run: string; url: string; observed_at: string; excerpt: string | null };

type Listed = {
  status: "topics"; valid_ms: number; writable: boolean; sharing: string; rows: Row[]; next: number | null;
};
type Opened = { status: "topic"; valid_ms: number; writable: boolean; sharing: string; topic: Topic };
type Review = {
  status: "review"; valid_ms: number; sharing: string; id: string; expected: string; edit: Edit;
  /** Exactly what the bridge sent. The confirmation repeats it unchanged. */
  exact: unknown; review: string; review_until: string;
};
type Answer =
  | Listed
  | Opened
  | Review
  | {
    status: "evidence"; valid_ms: number; sharing: string; id: string; revision: string;
    rows: Evidence[]; next: number | null;
  }
  | { status: "checks"; valid_ms: number; checks_sharing: string; rows: Check[]; next: number | null }
  | {
    status: "runs"; valid_ms: number; checks_sharing: string; schedule: string;
    rows: Finding[]; next: string | null;
  }
  | { status: "applied"; replay: boolean; newer: boolean }
  // `current` is null for a missing topic and absent if the host did not say.
  | { status: "conflict"; current?: string | null }
  | { status: "protected" | "uncertain" | "unavailable" | "checks_unavailable" };

const TITLE_BYTES = 256;
const BODY_BYTES = 2_048;
const LINE_BYTES = 512;
const REASON_BYTES = 256;
const ENTRIES = 8;

const de = {
  tab: "Recherche",
  show: "Themen anzeigen",
  reload: "Neu laden",
  list: "Zur Liste",
  back: "Zurück",
  next: "Nächste Seite",
  loading: "Wird geladen …",
  saving: "Wird gespeichert …",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  expired: "Der Stand ist nicht mehr aktuell. Lade ihn neu.",
  explained: "Ein Thema gibt keinen Netzzugriff frei und startet nichts. Das Prüfdatum plant nichts ein.",
  textDecides: "Das Speichern des Textes entscheidet keine Hypothese.",
  readOnly: "Dieses Gerät darf die Themen nur lesen.",
  pending: "Kläre zuerst die offene Nachricht im Chat.",
  empty: "Keine Themen vorhanden.",
  withClosed: "Auch geschlossene Themen zeigen",
  open: "Thema öffnen",
  create: "Neues Thema",
  none: "Keine Angabe",
  needsReview: "Braucht deine Prüfung",
  noDate: "Kein Prüfdatum",
  objective: "Ziel",
  questions: "Fragen",
  hypotheses: "Hypothesen",
  baseline: "Ausgangslage",
  gaps: "Offene Lücken",
  stopping: "Wann Schluss ist",
  title: "Titel",
  nextReview: "Nächste Prüfung",
  proposal: "Vorschlag der Assistenz, nicht entschieden",
  accept: "Vorschlag mit eigener Begründung übernehmen",
  judge: "Hypothese prüfen",
  history: "Frühere Stände",
  initial: "Anfangsstand, ohne Begründung",
  reason: "Begründung",
  ownReason: "Deine Begründung",
  reasonRule: "Eine Begründung ist nötig. Behältst du den jetzigen Stand, lehnst du einen Vorschlag ab.",
  evidence: "Belege zeigen",
  evidenceTitle: "Belege",
  noEvidence: "Noch keine Belege",
  noSource: "Quelle wird nicht mehr genannt",
  topicOnly: "Gehört nur zum Thema",
  goneHypothesis: "Eine Hypothese, die es nicht mehr gibt",
  addEvidence: "Beleg hinzufügen",
  checksExplained: "Wähle eine fertige Prüfung dieses Geräts. Es startet keine neue Prüfung.",
  noChecks: "Keine passende Prüfung auf dieser Seite",
  noRun: "Kein Lauf verzeichnet",
  runs: "Ergebnisse zeigen",
  noRuns: "Kein brauchbares Ergebnis auf dieser Seite",
  otherCheck: "Andere Prüfung wählen",
  excerpt: "Text der Seite, ungeprüft",
  use: "Dieses Ergebnis verwenden",
  side: "Wofür spricht es?",
  edit: "Text bearbeiten",
  add: "Eintrag hinzufügen",
  remove: "Entfernen",
  hypothesisRule: "Ein geänderter Wortlaut behält Stand und Belege. "
    + "Lege für eine andere Aussage eine neue Hypothese an.",
  fixed: "Bereits geprüft, vorgeschlagen oder belegt. Sie kann nicht entfernt werden.",
  incomplete: "Titel, Ziel und jeder angelegte Eintrag brauchen einen Text ohne Steuerzeichen.",
  preview: "Änderung prüfen",
  confirmTitle: "Diese Änderung speichern?",
  confirm: "Änderung speichern",
  created: "Ein neues Thema mit diesem Text",
  replaced: "Dieser Text ersetzt den ganzen bisherigen",
  removed: "Diese Hypothesen werden entfernt",
  discardQuestion: "Ungespeicherten Text verwerfen?",
  discard: "Verwerfen",
  waiting: "Du hast ungespeicherten Text. Öffne sein Thema, um fortzufahren.",
  draftExpired: "Dein Text ist noch da. Lade den Stand neu, bevor du fortfährst.",
  draftChanged: "Das Thema oder seine Freigabe wurde inzwischen geändert. "
    + "Dein Text kann es nicht überschreiben. Kopiere, was du brauchst.",
  applied: "Gespeichert.",
  replay: "Diese Änderung war bereits gespeichert.",
  newer: "Inzwischen gibt es eine neuere Revision.",
  gone: "Es wurde nichts gespeichert. Das Thema gibt es nicht mehr.",
  changed: "Der Stand oder die Freigabe hat sich geändert. Lade die Liste neu.",
};

const outcomes = {
  protected: "Es wurde nichts gespeichert. Das Thema ist geschlossen oder voll, eine Hypothese oder "
    + "ihr Beleg passt nicht, oder der Text enthält Zugangsdaten.",
  uncertain: "Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.",
  unavailable: "Diese Ansicht ist auf dem Server nicht freigegeben oder wird nicht unterstützt.",
  checks_unavailable: "Fertige Prüfungen können nicht gelesen werden. Das Thema bleibt nutzbar.",
};
const stateNames: Record<TopicState, string> = { active: "aktiv", paused: "pausiert", closed: "geschlossen" };
const verdictNames: Record<Verdict, string> = {
  open: "offen", supported: "gestützt", weakened: "geschwächt", rejected: "verworfen",
};
const stanceNames: Record<Stance, string> = { for: "Spricht für", against: "Spricht gegen" };
const actorNames: Record<Actor, string> = { owner: "Du", assistant: "Assistenz" };
const evidenceNames: Record<EvidenceState, string> = {
  available: "Verfügbar",
  withdrawn: "Zurückgezogen. Stützt keinen Schluss mehr.",
  expired: "Abgelaufen. Stützt keinen Schluss mehr.",
};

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
  check(/^(0|[1-9]\d{0,19})$/.test(found));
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

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    id: filled(row.id), revision: digits(row.revision), title: filled(row.title), state: one(states, row.state),
    updated_at: date(row.updated_at), next_review_at: maybe(row.next_review_at, date),
    questions: count(row.questions, 255), hypotheses: count(row.hypotheses, 255),
    evidence: count(row.evidence, 255), needs_review: flag(row.needs_review),
  };
}

function readHypothesis(value: unknown): Hypothesis {
  const row = fields(value);
  return {
    id: filled(row.id), statement: filled(row.statement), status: one(verdicts, row.status),
    reason: maybe(row.reason, filled), reviewed_at: maybe(row.reviewed_at, date),
    supporting: count(row.supporting, 255), opposing: count(row.opposing, 255),
    unavailable: count(row.unavailable, 255), needs_review: flag(row.needs_review),
    proposal: maybe(row.proposal, item => {
      const proposal = fields(item);
      return {
        status: one(verdicts, proposal.status), reason: filled(proposal.reason),
        proposed_at: date(proposal.proposed_at),
      };
    }),
    history: rows(row.history, 4, item => {
      const step = fields(item);
      return {
        status: one(verdicts, step.status), reason: maybe(step.reason, filled), at: date(step.at),
        by: one(actors, step.by),
      };
    }),
  };
}

function readTopic(value: unknown): Topic {
  const topic = fields(value);
  return {
    row: readRow(topic.row), objective: filled(topic.objective), questions: rows(topic.questions, ENTRIES, filled),
    hypotheses: rows(topic.hypotheses, ENTRIES, readHypothesis), baseline: maybe(topic.baseline, filled),
    gaps: rows(topic.gaps, ENTRIES, filled), stopping: rows(topic.stopping, ENTRIES, filled),
  };
}

// The wire form of a change leaves out what is empty.
function readEdit(value: unknown): Edit {
  const edit = fields(value);
  switch (edit.kind) {
    case "save": {
      const content = fields(edit.content);
      const lines = (item: unknown) => rows(item ?? [], ENTRIES, filled);
      return {
        kind: "save",
        content: {
          title: filled(content.title), objective: filled(content.objective), questions: lines(content.questions),
          hypotheses: rows(content.hypotheses ?? [], ENTRIES, item => {
            const row = fields(item);
            return { id: filled(row.id), statement: filled(row.statement) };
          }),
          baseline: maybe(content.baseline ?? null, filled), gaps: lines(content.gaps),
          next_review_at: maybe(content.next_review_at ?? null, date), stopping: lines(content.stopping),
        },
      };
    }
    case "add_evidence": return {
      kind: "add_evidence", hypothesis: maybe(edit.hypothesis ?? null, filled),
      stance: maybe(edit.stance ?? null, item => one(stances, item)),
      schedule: filled(edit.schedule), run: filled(edit.run),
    };
    case "review_hypothesis": return {
      kind: "review_hypothesis", hypothesis: filled(edit.hypothesis), status: one(verdicts, edit.status),
      reason: filled(edit.reason),
    };
    case "set_state": return { kind: "set_state", state: one(states, edit.state) };
    default: throw Error();
  }
}

function readEvidence(value: unknown): Evidence {
  const row = fields(value);
  const found = {
    hypothesis: maybe(row.hypothesis, filled), stance: maybe(row.stance, item => one(stances, item)),
    url: maybe(row.url, filled), observed_at: date(row.observed_at), state: one(evidenceStates, row.state),
  };
  check((found.hypothesis === null) === (found.stance === null));
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readTopics(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const offset = (value: unknown) => maybe(value, item => count(item, 65_535));
    switch (answer.status) {
      case "protected":
      case "uncertain":
      case "unavailable":
      case "checks_unavailable":
        return { status: answer.status };
      case "applied":
        return { status: "applied", replay: flag(answer.replay), newer: flag(answer.newer) };
      case "conflict":
        return answer.current === undefined ? { status: "conflict" }
          : { status: "conflict", current: maybe(answer.current, digits) };
      case "topics": {
        const list = rows(answer.rows, 16, readRow);
        check(new Set(list.map(row => row.id)).size === list.length);
        return {
          status: "topics", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), rows: list, next: offset(answer.next),
        };
      }
      case "topic": return {
        status: "topic", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
        sharing: digits(answer.sharing), topic: readTopic(answer.topic),
      };
      case "evidence": return {
        status: "evidence", valid_ms: count(answer.valid_ms, 90_000), sharing: digits(answer.sharing),
        id: filled(answer.id), revision: digits(answer.revision), rows: rows(answer.rows, 8, readEvidence),
        next: offset(answer.next),
      };
      case "checks": return {
        status: "checks", valid_ms: count(answer.valid_ms, 90_000), checks_sharing: digits(answer.checks_sharing),
        rows: rows(answer.rows, 10, item => {
          const row = fields(item);
          return {
            schedule: filled(row.schedule), url: maybe(row.url, filled), term: maybe(row.term, filled),
            last_run_at: maybe(row.last_run_at, date),
          };
        }),
        next: offset(answer.next),
      };
      case "runs": return {
        status: "runs", valid_ms: count(answer.valid_ms, 90_000), checks_sharing: digits(answer.checks_sharing),
        schedule: filled(answer.schedule),
        rows: rows(answer.rows, 6, item => {
          const row = fields(item);
          return {
            run: filled(row.run), url: filled(row.url), observed_at: date(row.observed_at),
            excerpt: maybe(row.excerpt, filled),
          };
        }),
        next: maybe(answer.next, filled),
      };
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), sharing: digits(answer.sharing),
        id: filled(answer.id), expected: digits(answer.expected), edit: readEdit(answer.edit),
        exact: answer.edit, review: token(answer.review), review_until: date(answer.review_until),
      };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** The character rule and byte limits of the host. */
export function validText(text: string, limit: number, multiline: boolean): boolean {
  const checked = multiline ? text.replace(/[\n\t]/g, "") : text;
  return text.trim() !== "" && new TextEncoder().encode(text).length <= limit
    && !/[\p{Cc}\u061c\u200e\u200f\u2028-\u202e\u2066-\u206f]/u.test(checked);
}

/** Only an untouched hypothesis may leave the text. The host refuses others. */
function removable(row: Hypothesis): boolean {
  return row.status === "open" && row.reason === null && row.history.length === 0
    && row.proposal === null && row.supporting + row.opposing === 0;
}

function newId(): string {
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, "0")).join("");
}

// One entry of a list. A new hypothesis gets a random id, so it can never
// inherit the status and evidence of an earlier one.
type Line = { id: string; text: string; fixed: boolean };
type TextDraft = {
  kind: "text"; base: Opened | null; title: string; objective: string; baseline: string;
  questions: Line[]; hypotheses: Line[]; gaps: Line[]; stopping: Line[]; next_review_at: string | null;
};
type VerdictDraft = {
  kind: "verdict"; base: Opened; hypothesis: Hypothesis; initial: Verdict; status: Verdict; reason: string;
};
type Draft = TextDraft | VerdictDraft;

export function startText(base: Opened | null): TextDraft {
  const lines = (texts: string[] = []) => texts.map(text => ({ id: newId(), text, fixed: false }));
  const topic = base?.topic;
  return {
    kind: "text", base, title: topic?.row.title ?? "", objective: topic?.objective ?? "",
    baseline: topic?.baseline ?? "", questions: lines(topic?.questions),
    hypotheses: (topic?.hypotheses ?? []).map(row => ({ id: row.id, text: row.statement, fixed: !removable(row) })),
    gaps: lines(topic?.gaps), stopping: lines(topic?.stopping), next_review_at: topic?.row.next_review_at ?? null,
  };
}

/** The complete text. Unchanged values keep their exact form. */
export function contentOf(draft: TextDraft): Content {
  const texts = (lines: Line[]) => lines.map(line => line.text);
  return {
    title: draft.title, objective: draft.objective, questions: texts(draft.questions),
    hypotheses: draft.hypotheses.map(line => ({ id: line.id, statement: line.text })),
    baseline: draft.baseline.trim() === "" ? null : draft.baseline, gaps: texts(draft.gaps),
    next_review_at: draft.next_review_at, stopping: texts(draft.stopping),
  };
}

function validContent(content: Content): boolean {
  const lines = [content.questions, content.gaps, content.stopping, content.hypotheses.map(row => row.statement)];
  return validText(content.title, TITLE_BYTES, false) && validText(content.objective, BODY_BYTES, true)
    && (content.baseline === null || validText(content.baseline, BODY_BYTES, true))
    && lines.every(list => list.length <= ENTRIES && list.every(text => validText(text, LINE_BYTES, false)));
}

function changed(draft: Draft): boolean {
  if (draft.kind === "verdict") return draft.status !== draft.initial || draft.reason !== "";
  return JSON.stringify(contentOf(draft)) !== JSON.stringify(contentOf(startText(draft.base)));
}

/** Whether this answer is the exact stand the draft was started from. */
function fits(draft: Draft, answer: Answer | undefined): boolean {
  if (draft.base === null) return answer?.status === "topics" && answer.writable;
  const { sharing, topic: { row } } = draft.base;
  return answer?.status === "topic" && answer.writable && answer.sharing === sharing
    && answer.topic.row.id === row.id && answer.topic.row.revision === row.revision;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Entries({ label, values }: { label: string; values: string[] }) {
  return <>
    <h4>{label}</h4>
    {values.length === 0 ? <p>{de.none}</p>
      : <ul>{values.map((value, index) => <li key={index}><bdi>{value}</bdi></li>)}</ul>}
  </>;
}

function Body({ label, value }: { label: string; value: string | null }) {
  return <>
    <h4>{label}</h4>
    {value === null ? <p>{de.none}</p> : <pre className="assistant-note-body">{value}</pre>}
  </>;
}

function RowFacts({ row }: { row: Row }) {
  return <dl className="assistant-facts">
    <div><dt>Zustand</dt><dd>{stateNames[row.state]}{row.needs_review && ` · ${de.needsReview}`}</dd></div>
    <div><dt>Letzte Änderung</dt><dd><Time value={row.updated_at} /></dd></div>
    <div><dt>{de.nextReview}</dt><dd>{row.next_review_at === null ? de.noDate : <Time value={row.next_review_at} />}</dd></div>
    <div><dt>Fragen, Hypothesen, Belege</dt><dd>{row.questions}, {row.hypotheses}, {row.evidence}</dd></div>
  </dl>;
}

function HypothesisView({ row }: { row: Hypothesis }) {
  const { proposal } = row;
  return <>
    <h5><bdi>{row.statement}</bdi></h5>
    <dl className="assistant-facts">
      <div><dt>Stand</dt><dd>{verdictNames[row.status]}{row.needs_review && ` · ${de.needsReview}`}</dd></div>
      {row.reason !== null && <div><dt>{de.reason}</dt><dd><bdi>{row.reason}</bdi></dd></div>}
      {row.reviewed_at !== null && <div><dt>Entschieden</dt><dd><Time value={row.reviewed_at} /></dd></div>}
      <div><dt>Belege dafür</dt><dd>{row.supporting}</dd></div>
      <div><dt>Belege dagegen</dt><dd>{row.opposing}</dd></div>
      {row.unavailable > 0 && <div><dt>Davon nicht mehr verfügbar</dt><dd>{row.unavailable}</dd></div>}
    </dl>
    {proposal && <section aria-label={de.proposal}>
      <p><strong>{de.proposal}: {verdictNames[proposal.status]}</strong> · <Time value={proposal.proposed_at} /></p>
      <p><bdi>{proposal.reason}</bdi></p>
    </section>}
    {row.history.length > 0 && <details>
      <summary>{de.history}</summary>
      <ol>{row.history.map((step, index) => <li key={index}>
        {verdictNames[step.status]} · <Time value={step.at} /> · {actorNames[step.by]}
        {" · "}{step.reason === null ? de.initial : <bdi>{step.reason}</bdi>}
      </li>)}</ol>
    </details>}
  </>;
}

function ContentView({ content }: { content: Content }) {
  return <>
    <Body label={de.title} value={content.title} />
    <Body label={de.objective} value={content.objective} />
    <Entries label={de.questions} values={content.questions} />
    <Entries label={de.hypotheses} values={content.hypotheses.map(row => row.statement)} />
    <Body label={de.baseline} value={content.baseline} />
    <Entries label={de.gaps} values={content.gaps} />
    <h4>{de.nextReview}</h4>
    <p>{content.next_review_at === null ? de.noDate : <Time value={content.next_review_at} />}</p>
    <Entries label={de.stopping} values={content.stopping} />
    <p>{de.textDecides}</p>
  </>;
}

type Picked = Finding & { schedule: string };

function side(topic: Topic, hypothesis: string | null, stance: Stance | null): ReactNode {
  if (hypothesis === null || stance === null) return de.topicOnly;
  const found = topic.hypotheses.find(row => row.id === hypothesis);
  return <>{stanceNames[stance]}: {found ? <bdi>{found.statement}</bdi> : de.goneHypothesis}</>;
}

/** The whole change in words. Undefined if it does not match what was opened:
 * then nobody can judge it and it is not offered. */
function describe(review: Review, opened: Opened | undefined, picked: Picked | undefined): ReactNode | undefined {
  const { edit } = review;
  if (review.expected === "0") return edit.kind !== "save" ? undefined
    : <><p>{de.created}</p><ContentView content={edit.content} /></>;
  const topic = opened?.topic;
  if (!topic || topic.row.id !== review.id || topic.row.revision !== review.expected) return undefined;
  switch (edit.kind) {
    case "save": {
      const removed = topic.hypotheses.filter(row => !edit.content.hypotheses.some(kept => kept.id === row.id));
      return <>
        <p>{de.replaced}</p>
        <ContentView content={edit.content} />
        {removed.length > 0 && <Entries label={de.removed} values={removed.map(row => row.statement)} />}
      </>;
    }
    case "set_state": return <p><bdi>{topic.row.title}</bdi> · Neuer Zustand: {stateNames[edit.state]}</p>;
    case "review_hypothesis": {
      const found = topic.hypotheses.find(row => row.id === edit.hypothesis);
      return found && <>
        <p><bdi>{found.statement}</bdi></p>
        <p>Neuer Stand: {verdictNames[edit.status]}</p>
        <p>{de.reason}: <bdi>{edit.reason}</bdi></p>
      </>;
    }
    case "add_evidence": return picked?.run !== edit.run || picked.schedule !== edit.schedule ? undefined : <>
      <p>{de.addEvidence}: <bdi>{picked.url}</bdi> · <Time value={picked.observed_at} /></p>
      <p>{side(topic, edit.hypothesis, edit.stance)}</p>
    </>;
  }
}

function LinesField({ label, lines, readOnly, onLines }: {
  label: string; lines: Line[]; readOnly: boolean; onLines: (lines: Line[]) => void;
}) {
  return <fieldset>
    <legend>{label}</legend>
    {lines.map((line, index) => <div key={line.id}>
      <input aria-label={`${label} ${index + 1}`} value={line.text} readOnly={readOnly} autoComplete="off"
        onChange={event => {
          const text = event.target.value;
          onLines(lines.map(item => item.id === line.id ? { ...item, text } : item));
        }} />
      {line.fixed ? <p>{de.fixed}</p> : !readOnly && <button type="button" aria-label={`${label} ${index + 1}: ${de.remove}`}
        onClick={() => onLines(lines.filter(item => item.id !== line.id))}>{de.remove}</button>}
    </div>)}
    {!readOnly && <button type="button" disabled={lines.length >= ENTRIES}
      onClick={() => onLines([...lines, { id: `h-${newId()}`, text: "", fixed: false }])}>{de.add}</button>}
  </fieldset>;
}

/** The local day of an instant for a date field. */
function dayOf(value: string | null): string {
  if (value === null) return "";
  const at = new Date(value);
  const pad = (part: number, size: number) => String(part).padStart(size, "0");
  return `${pad(at.getFullYear(), 4)}-${pad(at.getMonth() + 1, 2)}-${pad(at.getDate(), 2)}`;
}

function TextEditor({ draft, readOnly, ready, onDraft, onPreview }: {
  draft: TextDraft; readOnly: boolean; ready: boolean; onDraft: (draft: TextDraft) => void;
  onPreview: (content: Content) => void;
}) {
  const content = contentOf(draft);
  const valid = validContent(content);
  const change = (part: Partial<TextDraft>) => onDraft({ ...draft, ...part });
  return <>
    <label>{de.title}
      <input value={draft.title} readOnly={readOnly} autoComplete="off"
        onChange={event => change({ title: event.target.value })} />
    </label>
    <label>{de.objective}
      <textarea rows={4} value={draft.objective} readOnly={readOnly}
        onChange={event => change({ objective: event.target.value })} />
    </label>
    <LinesField label={de.questions} lines={draft.questions} readOnly={readOnly}
      onLines={questions => change({ questions })} />
    <LinesField label={de.hypotheses} lines={draft.hypotheses} readOnly={readOnly}
      onLines={hypotheses => change({ hypotheses })} />
    <p>{de.hypothesisRule}</p>
    <label>{de.baseline}
      <textarea rows={3} value={draft.baseline} readOnly={readOnly}
        onChange={event => change({ baseline: event.target.value })} />
    </label>
    <LinesField label={de.gaps} lines={draft.gaps} readOnly={readOnly} onLines={gaps => change({ gaps })} />
    <LinesField label={de.stopping} lines={draft.stopping} readOnly={readOnly}
      onLines={stopping => change({ stopping })} />
    <label>{de.nextReview}
      <input type="date" value={dayOf(draft.next_review_at)} readOnly={readOnly} onChange={event => {
        const day = event.target.value;
        // An untouched field keeps the exact instant of the host.
        const at = day === "" ? null : new Date(`${day}T00:00:00`);
        if (at === null || Number.isFinite(at.getTime())) change({ next_review_at: at && at.toISOString() });
      }} />
    </label>
    <p>{de.explained} {de.textDecides}</p>
    {!valid && <p role="status">{de.incomplete}</p>}
    <button className="primary" disabled={!ready || !valid || !changed(draft)}
      onClick={() => onPreview(content)}>{de.preview}</button>
  </>;
}

function VerdictEditor({ draft, readOnly, ready, onDraft, onPreview }: {
  draft: VerdictDraft; readOnly: boolean; ready: boolean; onDraft: (draft: VerdictDraft) => void;
  onPreview: () => void;
}) {
  return <>
    <HypothesisView row={draft.hypothesis} />
    <label>Dein Stand
      <select value={draft.status} disabled={readOnly}
        onChange={event => onDraft({ ...draft, status: one(verdicts, event.target.value) })}>
        {verdicts.map(status => <option key={status} value={status}>{verdictNames[status]}</option>)}
      </select>
    </label>
    <label>{de.ownReason}
      <input value={draft.reason} readOnly={readOnly} autoComplete="off"
        onChange={event => onDraft({ ...draft, reason: event.target.value })} />
    </label>
    <p>{de.reasonRule}</p>
    <button className="primary" disabled={!ready || !validText(draft.reason, REASON_BYTES, false)}
      onClick={onPreview}>{de.preview}</button>
  </>;
}

function TopicsView({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.topics;
  const answer = useMemo(() => readTopics(data), [data]);
  // Each belongs to exactly one answer and ends with it.
  const [expired, setExpired] = useState<unknown>();
  const [spent, setSpent] = useState<unknown>();
  // Whether the last confirmed change is the one of the draft.
  const [drafted, setDrafted] = useState(false);
  const [chosen, setChosen] = useState<{ data: unknown; run: Picked }>();
  // The topic behind its evidence, checks and preview.
  const [opened, setOpened] = useState<Opened>();
  const [picked, setPicked] = useState<Picked>();
  const [draft, setDraft] = useState<Draft>();
  const [leaving, setLeaving] = useState<() => void>();
  const [closed, setClosed] = useState(false);
  if (answer?.status === "topic" && opened !== answer) setOpened(answer);
  // A waiting text of another topic stays.
  if (answer?.status === "applied" && draft && drafted) setDraft(undefined);
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid);
    return () => window.clearTimeout(timer);
  }, [valid, data]);

  const wait = busy || session.pending;
  const fresh = data !== undefined && data !== expired;
  const send = (operation: Record<string, unknown>) => {
    void run({ action: "domain", domain: "topics", operation });
  };
  const list = (withClosed = closed) => {
    setClosed(withClosed);
    send({ op: "page", sharing: null, offset: 0, closed: withClosed });
  };
  const reopen = (topic: Opened) => send({ op: "open", sharing: topic.sharing, id: topic.topic.row.id });
  const leave = (action: () => void) => {
    if (draft && changed(draft)) setLeaving(() => action);
    else action();
  };
  const toList = (label: string) => <button disabled={wait} onClick={() => list()}>{label}</button>;
  const toTopic = opened && <button disabled={wait} onClick={() => reopen(opened)}>Zum Thema</button>;

  const shown = (content: ReactNode) => <section className="assistant-details">
    <h2>{de.tab}</h2>
    {session.pending && <p role="status">{de.pending}</p>}
    {content}
  </section>;
  const notice = (text: string, topic = false) => shown(<>
    <p role="status">{text}</p>
    <div className="assistant-bar">{topic && toTopic}{toList(de.list)}</div>
  </>);

  if (leaving) return shown(<div role="group" aria-label={de.discardQuestion}>
    <p>{de.discardQuestion}</p>
    <div className="assistant-bar">
      <button onClick={() => {
        setLeaving(undefined);
        setDraft(undefined);
        leaving();
      }}>{de.discard}</button>
      <button onClick={() => setLeaving(undefined)}>{de.back}</button>
    </div>
  </div>);

  // A text waits here while its answer expired or was lost.
  const ready = !!draft && fresh && fits(draft, answer);
  const lost = !fresh || !answer;
  // Its own topic in another revision: the text can only be copied.
  const own = answer?.status === "topic" && draft?.base?.topic.row.id === answer.topic.row.id;
  const reviewing = fresh && answer?.status === "review";
  if (draft && data !== spent && !reviewing && (ready || lost || own)) {
    const { base } = draft;
    const readOnly = own && fresh && !ready;
    const preview = (edit: unknown) => {
      if (!answer || !("sharing" in answer)) return;
      send({
        op: "preview", sharing: answer.sharing, id: base === null ? null : base.topic.row.id,
        expected: base === null ? "0" : base.topic.row.revision, edit,
      });
    };
    return shown(<>
      {readOnly && <p role="status">{de.draftChanged}</p>}
      {lost && <>
        <p role="status">{de.draftExpired}</p>
        <button disabled={wait} onClick={() => base === null ? list() : reopen(base)}>{de.reload}</button>
      </>}
      {draft.kind === "text"
        ? <TextEditor draft={draft} readOnly={readOnly} ready={ready && !wait} onDraft={setDraft}
          onPreview={content => {
            const { baseline, next_review_at, ...rest } = content;
            preview({
              kind: "save",
              content: {
                ...rest, ...(baseline === null ? {} : { baseline }),
                ...(next_review_at === null ? {} : { next_review_at }),
              },
            });
          }} />
        : <VerdictEditor draft={draft} readOnly={readOnly} ready={ready && !wait} onDraft={setDraft}
          onPreview={() => preview({
            kind: "review_hypothesis", hypothesis: draft.hypothesis.id, status: draft.status, reason: draft.reason,
          })} />}
      <button onClick={() => leave(() => setDraft(undefined))}>{de.back}</button>
    </>);
  }

  if (data === undefined) return shown(busy ? <p role="status">{de.loading}</p> : toList(de.show));
  if (!answer) return notice(de.unreadable);
  // A confirmation is sent once. Whatever happened to its answer, only a new
  // read may follow.
  if (data === spent) return busy ? shown(<p role="status">{de.saving}</p>) : notice(outcomes.uncertain, true);
  switch (answer.status) {
    case "protected": return notice(outcomes.protected, true);
    case "uncertain": return notice(outcomes.uncertain, true);
    case "checks_unavailable": return notice(outcomes.checks_unavailable, true);
    case "unavailable": return notice(outcomes.unavailable);
    case "applied": return notice(
      [answer.replay ? de.replay : de.applied, ...(answer.newer ? [de.newer] : [])].join(" "), true,
    );
    case "conflict": return answer.current === undefined ? notice(de.changed)
      : answer.current === null ? notice(de.gone)
        : notice(`Es wurde nichts gespeichert. Das Thema steht jetzt bei Revision ${answer.current}.`, true);
  }
  if (!fresh) return notice(de.expired, answer.status !== "topics" && opened !== undefined);
  const waiting = draft && answer.status !== "review" && <p role="status">{de.waiting}</p>;

  if (answer.status === "topics") return shown(<>
    <p>{de.explained}{!answer.writable && ` ${de.readOnly}`}</p>
    {waiting}
    <label className="assistant-recovery">
      <input type="checkbox" checked={closed} disabled={wait} onChange={event => list(event.target.checked)} />
      {de.withClosed}
    </label>
    {answer.rows.length === 0 && <p>{de.empty}</p>}
    {answer.rows.map(row => <article key={row.id}>
      <h3><bdi>{row.title}</bdi></h3>
      <RowFacts row={row} />
      <button disabled={wait}
        onClick={() => send({ op: "open", sharing: answer.sharing, id: row.id })}>{de.open}</button>
    </article>)}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => send({
        op: "page", sharing: answer.sharing, offset: answer.next, closed,
      })}>{de.next}</button>}
      {answer.writable && <button disabled={wait}
        onClick={() => leave(() => setDraft(startText(null)))}>{de.create}</button>}
      {toList(de.reload)}
    </div>
  </>);

  if (answer.status === "topic") {
    const { topic, sharing, writable } = answer;
    const { row } = topic;
    // A closed topic only accepts being reopened.
    const editable = writable && row.state !== "closed";
    const change = (edit: Edit) => send({ op: "preview", sharing, id: row.id, expected: row.revision, edit });
    const judge = (hypothesis: Hypothesis, status: Verdict) => leave(() => setDraft({
      kind: "verdict", base: answer, hypothesis, initial: status, status, reason: "",
    }));
    const setState = (label: string, next: TopicState) => <button disabled={wait}
      onClick={() => change({ kind: "set_state", state: next })}>{label}</button>;
    return shown(<>
      {waiting}
      <h3><bdi>{row.title}</bdi></h3>
      {!writable && <p>{de.readOnly}</p>}
      <RowFacts row={row} />
      <Body label={de.objective} value={topic.objective} />
      <Entries label={de.questions} values={topic.questions} />
      <h4>{de.hypotheses}</h4>
      {topic.hypotheses.length === 0 && <p>{de.none}</p>}
      {topic.hypotheses.map(hypothesis => <article key={hypothesis.id}>
        <HypothesisView row={hypothesis} />
        {editable && <div className="assistant-bar">
          {hypothesis.proposal && <button disabled={wait}
            onClick={() => judge(hypothesis, hypothesis.proposal!.status)}>{de.accept}</button>}
          <button disabled={wait} onClick={() => judge(hypothesis, hypothesis.status)}>{de.judge}</button>
        </div>}
      </article>)}
      <Body label={de.baseline} value={topic.baseline} />
      <Entries label={de.gaps} values={topic.gaps} />
      <Entries label={de.stopping} values={topic.stopping} />
      <p>{de.explained}</p>
      <div className="assistant-bar">
        <button disabled={wait}
          onClick={() => send({ op: "evidence", sharing, id: row.id, offset: 0 })}>{de.evidence}</button>
        {editable && <>
          <button disabled={wait} onClick={() => send({ op: "checks", sharing: null, offset: 0 })}>{de.addEvidence}</button>
          <button disabled={wait} onClick={() => leave(() => setDraft(startText(answer)))}>{de.edit}</button>
        </>}
        {writable && <>
          {row.state === "active" && setState("Pausieren", "paused")}
          {row.state === "paused" && setState("Fortsetzen", "active")}
          {row.state === "closed" ? setState("Wieder öffnen", "active") : setState("Schließen", "closed")}
        </>}
        <button disabled={wait} onClick={() => reopen(answer)}>{de.reload}</button>
        {toList(de.list)}
      </div>
    </>);
  }

  // Everything below continues the opened topic. Another visit has none.
  if (answer.status === "review") {
    const words = describe(answer, opened, picked);
    const { sharing, id, expected, exact, review, review_until } = answer;
    if (words === undefined) return notice(de.unreadable);
    return shown(<div role="group" aria-label={de.confirmTitle}>
      <h3>{de.confirmTitle}</h3>
      {words}
      <p>{de.explained}</p>
      <div className="assistant-bar">
        <button className="primary" disabled={wait} onClick={() => {
          setSpent(data);
          setDrafted(!!draft && (draft.base === null ? expected === "0" : draft.base.topic.row.id === id));
          send({ op: "apply", sharing, id, expected, edit: exact, review, review_until });
        }}>{de.confirm}</button>
        <button disabled={wait}
          onClick={() => expected === "0" || !opened ? list() : reopen(opened)}>{de.back}</button>
      </div>
    </div>);
  }
  if (!opened) return notice(de.unreadable);
  const { topic } = opened;
  if (answer.status === "evidence") {
    // The statements of another revision do not fit this page.
    if (answer.id !== topic.row.id || answer.revision !== topic.row.revision) return notice(de.expired, true);
    return shown(<>
      <h3>{de.evidenceTitle}: <bdi>{topic.row.title}</bdi></h3>
      {answer.rows.length === 0 && <p>{de.noEvidence}</p>}
      {answer.rows.map((row, index) => <article key={index}>
        <p>{row.url === null ? de.noSource : <bdi>{row.url}</bdi>} · <Time value={row.observed_at} /></p>
        <p>{side(topic, row.hypothesis, row.stance)}</p>
        <p>{evidenceNames[row.state]}</p>
      </article>)}
      <div className="assistant-bar">
        {answer.next !== null && <button disabled={wait} onClick={() => send({
          op: "evidence", sharing: answer.sharing, id: answer.id, offset: answer.next,
        })}>{de.next}</button>}
        {toTopic}
      </div>
    </>);
  }
  if (answer.status === "checks") return shown(<>
    <h3>{de.addEvidence}: <bdi>{topic.row.title}</bdi></h3>
    <p>{de.checksExplained}</p>
    {answer.rows.length === 0 && <p>{de.noChecks}</p>}
    {answer.rows.map(row => <article key={row.schedule}>
      <p>{row.url === null ? de.noSource : <bdi>{row.url}</bdi>}</p>
      {row.term !== null && <p>Suchbegriff: <bdi>{row.term}</bdi></p>}
      <p>{row.last_run_at === null ? de.noRun : <>Letzter Lauf: <Time value={row.last_run_at} /></>}</p>
      <button disabled={wait} onClick={() => send({
        op: "runs", sharing: answer.checks_sharing, schedule: row.schedule, after: null,
      })}>{de.runs}</button>
    </article>)}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => send({
        op: "checks", sharing: answer.checks_sharing, offset: answer.next,
      })}>{de.next}</button>}
      {toTopic}
    </div>
  </>);

  const pick = chosen?.data === data ? chosen.run : undefined;
  const add = (result: Picked, hypothesis: string | null, stance: Stance | null) => {
    setPicked(result);
    // The topic has its own sharing revision, not the one of the checks.
    send({
      op: "preview", sharing: opened.sharing, id: topic.row.id, expected: topic.row.revision,
      edit: {
        kind: "add_evidence", schedule: result.schedule, run: result.run,
        ...(hypothesis === null || stance === null ? {} : { hypothesis, stance }),
      },
    });
  };
  return shown(<>
    <h3>{de.addEvidence}: <bdi>{topic.row.title}</bdi></h3>
    {answer.rows.length === 0 && <p>{de.noRuns}</p>}
    {answer.rows.filter(row => !pick || pick.run === row.run).map(row => <article key={row.run}>
      <p><bdi>{row.url}</bdi> · <Time value={row.observed_at} /></p>
      {row.excerpt !== null && <>
        <h4>{de.excerpt}</h4>
        <pre className="assistant-note-body">{row.excerpt}</pre>
      </>}
      {!pick && <button disabled={wait} onClick={() => setChosen({
        data, run: { ...row, schedule: answer.schedule },
      })}>{de.use}</button>}
    </article>)}
    {pick && <div role="group" aria-label={de.side}>
      <h4>{de.side}</h4>
      <button disabled={wait} onClick={() => add(pick, null, null)}>{de.topicOnly}</button>
      {topic.hypotheses.map(row => stances.map(stance => <button key={`${row.id} ${stance}`} disabled={wait}
        onClick={() => add(pick, row.id, stance)}>{stanceNames[stance]}: <bdi>{row.statement}</bdi></button>))}
      <button onClick={() => setChosen(undefined)}>{de.back}</button>
    </div>}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => send({
        op: "runs", sharing: answer.checks_sharing, schedule: answer.schedule, after: answer.next,
      })}>{de.next}</button>}
      <button disabled={wait}
        onClick={() => send({ op: "checks", sharing: null, offset: 0 })}>{de.otherCheck}</button>
      {toTopic}
    </div>
  </>);
}

export const topics: Slot = { tab: { label: de.tab, View: TopicsView } };
