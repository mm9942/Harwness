import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";
import { validText } from "./Topics";

// What the background work of the assistant waits for. The question, its
// scope, title and workspace are foreign text: always complete and only ever
// rendered as text. An answer is reviewed with the full question again and
// confirmed with a code of the enrolled device. It is sent once. Afterwards
// only its state or a new list is read. Nothing of it is stored here.

const decisions = ["approve", "deny"] as const;
type Decision = (typeof decisions)[number];
const kinds = ["question", "approval"] as const;
const effects = ["note_to_workers", "recheck_only"] as const;
type Effect = (typeof effects)[number];
const reasons = ["question_incomplete", "question_too_long", "launch_unbound", "expired"] as const;
type Reason = (typeof reasons)[number];
const states = ["pending", "approved", "denied", "closed", "unknown"] as const;
type AnswerState = (typeof states)[number];

type Row = {
  /** Exactly one of these two is present. */
  approval_id: string | null; local_only: Reason | null;
  kind: (typeof kinds)[number]; title: string | null; question: string; workspace: string | null;
  scope: string | null; effect: Effect | null; created_at: string; expires_at: string | null;
  /** From the clock of the host. Null means that no expiry was reported. */
  expires_ms: number | null;
};
type Listed = {
  status: "approvals"; valid_ms: number; can_answer: boolean; rows: Row[]; next: string | null;
  /** Null means that the host could not count them. */
  pending: number | null;
};
type Review = {
  status: "review"; valid_ms: number; approval_id: string; decision: Decision; note: string | null; handle: string;
};
type Answer =
  | Listed
  | Review
  | { status: "state"; approval_id: string; state: AnswerState; decided_at: string | null }
  | { status: "answered"; approval_id: string; decision: Decision }
  | { status: "conflict"; approval_id: string }
  | { status: "uncertain"; approval_id: string }
  | { status: "protected" }
  | { status: "read_only" }
  | { status: "unavailable" };

const NOTE_BYTES = 4_096;
const attempts = 4;

const de = {
  tab: "Freigaben",
  heading: "Offene Freigaben",
  reload: "Liste neu laden",
  next: "Nächste Seite",
  loading: "Wird geladen …",
  sending: "Deine Antwort wird einmal gesendet …",
  unreadable: "Die Antwort konnte nicht gelesen werden.",
  expired: "Der Stand ist nicht mehr aktuell. Lade die Liste neu.",
  pendingMessage: "Kläre zuerst die offene Nachricht im Chat.",
  empty: "Nichts wartet auf deine Antwort.",
  pageEmpty: "Diese Seite zeigt keine offene Frage.",
  countUnknown: "Der Server weiß nicht, wie viele Fragen offen sind.",
  readOnly: "Dieses Gerät darf diese Fragen lesen, aber nicht beantworten.",
  untitled: "Auftrag ohne Titel",
  unreported: "nicht gemeldet",
  noExpiry: "Es wurde kein Ablauf gemeldet.",
  rowExpired: "Die Zeit für eine Antwort ist hier abgelaufen. Lade die Liste neu.",
  onCoordinator: "Beantworte diese Frage auf dem Koordinator.",
  approve: "Freigeben …",
  deny: "Ablehnen …",
  note: "Notiz (optional)",
  noteRule: "Die Notiz wird genau so gesendet, wie sie hier steht. Höchstens 4096 Bytes.",
  noteInvalid: "Die Notiz ist zu lang oder enthält unzulässige Zeichen.",
  noNote: "Es wird keine Notiz gesendet.",
  review: "Weiter zur Bestätigung",
  codeRefused: "Der Code wurde nicht angenommen. Es wurde nichts gesendet. Du kannst einen neuen Code eingeben.",
  uncertain: "Der Ausgang deiner Antwort ist unbekannt. Sie wird nicht erneut gesendet. Prüfe, was daraus wurde.",
  check: "Stand prüfen",
  decidedUnknown: "Der Zeitpunkt der Entscheidung wurde nicht gemeldet.",
};

const kindNames = { question: "Der Auftrag stellt eine Frage.", approval: "Der Auftrag bittet um eine Freigabe." };
const effectNames: Record<Effect, string> = {
  note_to_workers: "Eine Notiz geht an die Arbeiter dieses Auftrags. Sie kann an das freigegebene Modell gesendet werden.",
  recheck_only: "Nach einer Freigabe prüft der Auftrag nur seine Voraussetzungen erneut. Eine Notiz liest niemand, "
    + "deshalb gibt es hier keine.",
};
const effectUnknown = "Der Server hat nicht gemeldet, was mit einer Notiz geschieht.";
const reasonNames: Record<Reason, string> = {
  question_incomplete: "Die hier gezeigte Frage ist nicht vollständig.",
  question_too_long: "Die Frage ist zu lang, um sie hier vollständig zu zeigen.",
  launch_unbound: "Dieser Auftrag ist nicht an seinen ursprünglichen Start gebunden.",
  expired: "Die Zeit dieses Auftrags ist aufgebraucht. Eine Freigabe kann ihn nicht fortsetzen.",
};
const meanings: Record<Decision, string> = {
  approve: "Du erlaubst genau diesen einen Schritt dieses Auftrags. Eine spätere Frage braucht eine eigene Antwort.",
  deny: "Dieser Auftrag endet endgültig. Danach kann er nicht weiterlaufen.",
};
const confirms: Record<Decision, string> = {
  approve: "Diesen Schritt jetzt freigeben", deny: "Diesen Auftrag jetzt beenden",
};
const stateNames: Record<AnswerState, string> = {
  pending: "Es wurde keine Antwort gespeichert. Lade die Liste, um neu zu entscheiden.",
  approved: "Die Freigabe ist gespeichert. Das heißt noch nicht, dass der Auftrag weiterläuft.",
  denied: "Die Ablehnung ist gespeichert. Der Auftrag endet.",
  closed: "Diese Frage ist nicht mehr offen. Dazu ist keine Antwort von hier bekannt.",
  unknown: "Der Server kann nicht sagen, ob die Antwort gewirkt hat. Behandle sie als unbekannt.",
};
const outcomes = {
  conflict: "Es wurde nichts geändert. Die Frage ist nicht mehr wie angezeigt. Lade die Liste neu.",
  protected: "Es wurde nichts geändert. Dieses Gerät darf nicht antworten.",
};
const unavailable = "Freigaben sind auf dem Server nicht freigegeben, werden nicht unterstützt "
  + "oder sind gerade nicht verfügbar.";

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
function token(value: unknown): string {
  check(isToken(value));
  return value;
}
function one<T extends string>(known: readonly T[], value: unknown): T {
  const found = known.find(item => item === value);
  check(found !== undefined);
  return found;
}
// An unknown value arrives as null and stays unknown. A missing one is unreadable.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}

function readRow(value: unknown): Row {
  const row = fields(value);
  const found: Row = {
    approval_id: maybe(row.approval_id, filled), local_only: maybe(row.local_only, item => one(reasons, item)),
    kind: one(kinds, row.kind), title: maybe(row.title, filled), question: filled(row.question),
    workspace: maybe(row.workspace, filled), scope: maybe(row.scope, filled),
    effect: maybe(row.effect, item => one(effects, item)), created_at: date(row.created_at),
    expires_at: maybe(row.expires_at, date),
    expires_ms: maybe(row.expires_ms, item => count(item, Number.MAX_SAFE_INTEGER)),
  };
  check((found.approval_id === null) !== (found.local_only === null));
  check(found.approval_id === null || found.scope !== null);
  check((found.expires_at === null) === (found.expires_ms === null));
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readApprovals(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "protected":
      case "read_only":
      case "unavailable":
        return { status: answer.status };
      case "conflict":
      case "uncertain":
        return { status: answer.status, approval_id: filled(answer.approval_id) };
      case "answered": return {
        status: "answered", approval_id: filled(answer.approval_id), decision: one(decisions, answer.decision),
      };
      case "state": return {
        status: "state", approval_id: filled(answer.approval_id), state: one(states, answer.state),
        decided_at: maybe(answer.decided_at, date),
      };
      case "review": return {
        status: "review", valid_ms: count(answer.valid_ms, 90_000), approval_id: filled(answer.approval_id),
        decision: one(decisions, answer.decision), note: maybe(answer.note, filled), handle: token(answer.handle),
      };
      case "approvals": {
        check(Array.isArray(answer.rows) && answer.rows.length <= 8);
        const rows = answer.rows.map(readRow);
        const ids = rows.flatMap(row => row.approval_id ?? []);
        check(new Set(ids).size === ids.length);
        const pending = maybe(answer.pending, item => count(item, 4_294_967_295));
        check(pending === null || pending >= rows.length);
        return {
          status: "approvals", valid_ms: count(answer.valid_ms, 90_000), can_answer: flag(answer.can_answer), rows,
          next: maybe(answer.next, filled), pending,
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** Nobody reads the note of a denial or of a mere recheck. */
export function takesNote(decision: Decision, effect: Effect | null): boolean {
  return decision === "approve" && effect !== "recheck_only";
}

/** Null means that an answer has no end of its own. */
function rowEnd(row: Row, since: number): number | null {
  return row.expires_ms === null ? null : since + row.expires_ms;
}

// A view opened later must not restart the clock of an answer.
const seen = new WeakMap<object, number>();

function seenAt(data: unknown): number {
  const now = performance.now();
  if (typeof data !== "object" || data === null) return now;
  const since = seen.get(data) ?? now;
  seen.set(data, since);
  return since;
}

function useEnded(until: number | null): boolean {
  const [ended, setEnded] = useState<number | null>(null);
  useEffect(() => {
    if (until === null) return;
    const left = until - performance.now();
    // The browser cannot wait longer, and the login ends long before.
    if (left > 2_147_483_647) return;
    const timer = window.setTimeout(() => setEnded(until), Math.max(0, left));
    return () => window.clearTimeout(timer);
  }, [until]);
  return until !== null && ended === until;
}

function readList(run: SlotProps["run"], after: string | null) {
  void run({ action: "domain", domain: "approvals", operation: { op: "page", after } });
}

// `run` silently drops a call while another one is active. Only a new answer
// ends this read, and it gives up after a few attempts.
function useFirstPage(wanted: boolean, data: unknown, run: SlotProps["run"]) {
  const asked = useRef<{ data: unknown; tries: number }>({ data: undefined, tries: 0 });
  useEffect(() => {
    const tries = asked.current.data === data ? asked.current.tries : 0;
    if (!wanted || tries >= attempts) return;
    const timer = window.setTimeout(() => {
      asked.current = { data, tries: tries + 1 };
      readList(run, null);
    }, 0);
    return () => window.clearTimeout(timer);
  }, [wanted, data, run]);
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

/** Everything the approval ID commits to. The question is never shortened. */
function Facts({ row, decision }: { row: Row; decision?: Decision }) {
  return <>
    <h3>{row.title === null ? de.untitled : <bdi>{row.title}</bdi>}</h3>
    <p>{kindNames[row.kind]}</p>
    <pre className="assistant-note-body"><bdi>{row.question}</bdi></pre>
    <dl className="assistant-facts">
      <div><dt>Arbeitsbereich</dt><dd>{row.workspace === null ? de.unreported : <bdi>{row.workspace}</bdi>}</dd></div>
      <div><dt>Genauer Umfang</dt><dd>
        {row.scope === null ? de.unreported : <pre className="assistant-note-body"><bdi>{row.scope}</bdi></pre>}
      </dd></div>
      {decision !== "deny" && <div><dt>Wirkung einer Notiz</dt><dd>
        {row.effect === null ? effectUnknown : effectNames[row.effect]}
      </dd></div>}
      <div><dt>Gefragt</dt><dd><Time value={row.created_at} /></dd></div>
      <div><dt>Beantwortbar bis</dt><dd>
        {row.expires_at === null ? de.noExpiry : <Time value={row.expires_at} />}
      </dd></div>
      {row.approval_id !== null && <div><dt>Freigabe-ID</dt><dd><code>{row.approval_id}</code></dd></div>}
    </dl>
  </>;
}

function RowView({ row, since, writable, wait, onChoose }: {
  row: Row; since: number; writable: boolean; wait: boolean; onChoose: (decision: Decision) => void;
}) {
  const ended = useEnded(rowEnd(row, since));
  return <li>
    <Facts row={row} />
    {row.local_only !== null ? <p>{reasonNames[row.local_only]} {de.onCoordinator}</p>
      : writable && (ended ? <p>{de.rowExpired}</p> : <div className="assistant-bar">
        <button disabled={wait} onClick={() => onChoose("approve")}>{de.approve}</button>
        <button disabled={wait} onClick={() => onChoose("deny")}>{de.deny}</button>
      </div>)}
  </li>;
}

/** An unknown number is said as such and never looks like an empty list. */
function Counted({ list }: { list: Listed }) {
  const { rows, next, pending } = list;
  return <>
    {rows.length === 0 && <p>{next !== null || (pending ?? 0) > 0 ? de.pageEmpty : de.empty}</p>}
    {pending === null ? <p>{de.countUnknown}</p>
      : pending > 0 && <p>{pending === 1 ? "1 offene Frage" : `${pending} offene Fragen`}</p>}
    {!list.can_answer && <p>{de.readOnly}</p>}
  </>;
}

/** The chosen row stays here complete, so the review never depends on a list. */
type Draft = { row: Row; id: string; decision: Decision; note: string; until: number | null };
/** One answer that was given to `run`. It is never given again after it may
 * have been sent. `before` is the answer on display at that moment. */
type Sent = { id: string; before: unknown } & (
  | { phase: "sending" | "refused" | "open" }
  // Kept, because a later read replaces the answer it came from.
  | { phase: "done"; text: string }
);

/** The result of one answer in words, or undefined while it is not known. */
function resultText(answer: Answer | undefined): string | undefined {
  switch (answer?.status) {
    case "answered": return stateNames[answer.decision === "approve" ? "approved" : "denied"];
    case "conflict":
    case "protected":
      return outcomes[answer.status];
    default: return undefined;
  }
}

/** What an answer proves once `run` has ended. Only a refused code is known to
 * have sent nothing while the data stays the same. */
function settle({ id, before }: Sent, data: unknown, answer: Answer | undefined, notice: string | undefined): Sent {
  if (data === before) return { id, before, phase: notice === "review" ? "refused" : "open" };
  const text = answer?.status === "unavailable" ? `Es wurde nichts gesendet. ${unavailable}` : resultText(answer);
  return text === undefined ? { id, before: data, phase: "open" } : { id, before: data, phase: "done", text };
}

function noteOf(draft: Draft): string | null {
  return takesNote(draft.decision, draft.row.effect) && draft.note.trim() !== "" ? draft.note : null;
}

function ApprovalsView({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.approvals;
  const answer = useMemo(() => readApprovals(data), [data]);
  const since = useMemo(() => seenAt(data), [data]);
  const timed = answer?.status === "approvals" || answer?.status === "review" ? since + answer.valid_ms : null;
  const ended = useEnded(timed);
  const [draft, setDraft] = useState<Draft | null>(null);
  const [sent, setSent] = useState<Sent | null>(null);
  const draftEnded = useEnded(draft?.until ?? null);
  // An answer of an earlier visit to this view is read again, except for one
  // whose outcome is open.
  const [initial] = useState(() => ({ data, again: answer?.status !== "uncertain" }));

  if (sent?.phase === "sending" && !busy) {
    setSent(settle(sent, data, answer, state.notice));
  } else if (sent === null && answer?.status === "uncertain") {
    setSent({ id: answer.approval_id, before: data, phase: "open" });
  } else if (sent !== null && sent.phase !== "sending" && answer?.status === "approvals" && data !== sent.before) {
    // A new list takes the place of what was known about the answer.
    setSent(null);
    setDraft(null);
  }

  const wait = busy || session.pending;
  const wanted = data === undefined || (initial.again && data === initial.data);
  useFirstPage(!wait && wanted && sent === null && draft === null, data, run);

  function send(operation: Record<string, unknown>, code?: string) {
    void run({ action: "domain", domain: "approvals", operation }, code);
  }
  function load(after: string | null) {
    setDraft(null);
    readList(run, after);
  }
  const reload = <button disabled={busy} onClick={() => load(null)}>{de.reload}</button>;
  const blocked = session.pending && <p>{de.pendingMessage}</p>;

  let body: JSX.Element;
  if (sent?.phase === "sending") {
    body = <p role="status">{de.sending}</p>;
  } else if (sent?.phase === "open") {
    const found = answer?.status === "state" && answer.approval_id === sent.id ? answer : undefined;
    const open = found === undefined || found.state === "unknown";
    body = <>
      <p role="alert">{found ? stateNames[found.state] : de.uncertain}</p>
      {(found?.state === "approved" || found?.state === "denied") && <p>
        {found.decided_at === null ? de.decidedUnknown : <>Entschieden: <Time value={found.decided_at} /></>}
      </p>}
      <div className="assistant-bar">
        {open && <button disabled={busy} onClick={() => send({ op: "inspect", approval_id: sent.id })}>{de.check}</button>}
        {reload}
      </div>
    </>;
  } else if (sent?.phase === "done") {
    body = <>
      <p role="status">{sent.text}</p>
      {data !== sent.before && <p>{answer?.status === "unavailable" ? unavailable : de.unreadable}</p>}
      <div className="assistant-bar">{reload}</div>
    </>;
  } else if (draft !== null) {
    const { row, id, decision } = draft;
    const note = noteOf(draft);
    const valid = draft.note.trim() === "" || validText(draft.note, NOTE_BYTES, true);
    // Only the review of exactly this answer may be confirmed.
    const reviewed = answer?.status === "review" && answer.approval_id === id && answer.decision === decision
      && answer.note === note ? answer : undefined;
    // The question was answered or withdrawn before anything was sent.
    const gone = answer?.status === "state" && answer.approval_id === id ? stateNames[answer.state] : undefined;
    const problem = gone ?? (answer?.status === "read_only" ? de.readOnly
      : answer?.status === "unavailable" ? unavailable : answer === undefined ? de.unreadable : undefined);
    body = <div role="group" aria-label={de.heading}>
      <Facts row={row} decision={decision} />
      <p><strong>{meanings[decision]}</strong></p>
      {draftEnded ? <p role="alert">{de.rowExpired}</p> : reviewed ? <>
        {note === null ? <p>{de.noNote}</p> : <>
          <p>Diese Notiz wird gesendet:</p>
          <pre className="assistant-note-body"><bdi>{note}</bdi></pre>
        </>}
        <p>Prüfsumme <code>{reviewed.handle}</code></p>
        {sent?.phase === "refused" && <p role="alert">{de.codeRefused}</p>}
        {ended ? <p role="alert">Diese Bestätigung ist abgelaufen. Es wurde nichts gesendet.</p>
          : <CodeForm review={reviewed.handle} host={session.host} label={confirms[decision]} disabled={wait}
            onCode={code => {
              setSent({ id, before: data, phase: "sending" });
              send({ op: "answer", approval_id: id, decision, note, handle: reviewed.handle }, code);
            }} />}
      </> : problem === undefined && takesNote(decision, row.effect) ? <label>
        {de.note}
        <textarea rows={4} value={draft.note} disabled={wait} aria-invalid={!valid}
          onChange={event => setDraft({ ...draft, note: event.target.value })} />
        <small>{valid ? de.noteRule : de.noteInvalid}</small>
      </label> : problem === undefined && <p>{de.noNote}</p>}
      {problem !== undefined && !draftEnded && <p role="alert">{problem}</p>}
      {blocked}
      <div className="assistant-bar">
        {!draftEnded && gone === undefined && answer?.status !== "read_only" && (!reviewed || ended)
          && <button disabled={wait || !valid}
            onClick={() => {
              setSent(null);
              send({ op: "review", approval_id: id, decision, note });
            }}>{de.review}</button>}
        {reload}
      </div>
    </div>;
  } else if (answer?.status === "approvals" && !ended) {
    const { rows, next, can_answer } = answer;
    body = <>
      <Counted list={answer} />
      {can_answer && blocked}
      <ul>
        {rows.map((row, index) => <RowView key={row.approval_id ?? `local-${index}`} row={row} since={since}
          writable={can_answer} wait={wait} onChoose={decision => {
            if (row.approval_id === null) return;
            setSent(null);
            setDraft({ row, id: row.approval_id, decision, note: "", until: rowEnd(row, since) });
          }} />)}
      </ul>
      <div className="assistant-bar">
        {next !== null && <button disabled={busy} onClick={() => load(next)}>{de.next}</button>}
        {reload}
      </div>
    </>;
  } else {
    const text = answer?.status === "approvals" || answer?.status === "review" ? de.expired
      : answer?.status === "unavailable" ? unavailable : answer?.status === "read_only" ? de.readOnly
        : answer?.status === "state" ? stateNames[answer.state]
          : resultText(answer) ?? (data !== undefined ? de.unreadable : undefined);
    body = <>
      <p role="status">{text ?? (busy ? de.loading : blocked ? de.pendingMessage : de.loading)}</p>
      <div className="assistant-bar">{reload}</div>
    </>;
  }
  return <section className="assistant-details">
    <h2>{de.heading}</h2>
    {body}
  </section>;
}

// Approvals that wait for the owner.
export const approvals: Slot = { tab: { label: de.tab, View: ApprovalsView } };
