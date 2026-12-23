import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import { isProjectThread } from "@/lib/assistant";
import type { MessageProps, Slot, SlotProps } from "./slot";

// Starting, stopping, pausing, resuming and instructing a job. Titles, tasks
// and workspace names are foreign text and only ever rendered as text. `item`
// and `review` are opaque handles of the bridge. A change is sent once and
// afterwards only its receipt is read.

type Operation = "admit" | "cancel" | "steer" | "pause" | "resume";
type Outcome =
  | "admitted" | "requested" | "delivered" | "cancelled" | "paused" | "resumed" | "already_terminal" | "unconfirmed";
type Rights = { admit: boolean; cancel: boolean; steer: boolean };
type Row = {
  item: string; kind: string; title: string | null; state: string; waiting: string | null; updated_at: string;
};
type Job = {
  kind: string; title: string | null; state: string; revision: string;
  can_cancel: boolean; can_steer: boolean; can_pause: boolean; can_resume: boolean;
};
type Jobs = {
  status: "jobs"; valid_ms: number; rights: Rights; unsettled: boolean; listed: boolean; partial: boolean; rows: Row[];
};
type Opened = { status: "job"; valid_ms: number; rights: Rights; job: Job };
type Start = {
  status: "start"; valid_ms: number; rights: Rights; message: string; task: string | null; workspaces: string[];
};
type Review = {
  status: "review"; valid_ms: number; rights: Rights; review: string; operation: Operation;
  text: string | null; workspace: string | null; job: Job | null;
};
type Receipt = {
  status: "receipt"; rights: Rights; item: string; operation: Operation; outcome: Outcome;
  revision: string | null; recorded_at: string;
};
type Answer =
  | Jobs
  | Opened
  | Start
  | Review
  | Receipt
  | { status: "rights"; rights: Rights; unsettled: boolean }
  | { status: "no_receipt"; rights: Rights }
  | {
    status: "uncertain" | "busy" | "conflict" | "protected" | "changed" | "unavailable" | "settled" | "too_long"
      | "project" | "thread_refused";
  };

const TEXT_BYTES = 4096;
/** Growing pauses while a change is only requested. Later the person asks. */
const delays = [2_000, 4_000, 8_000, 15_000, 30_000];

const operations: Record<Operation, string> = {
  admit: "Auftrag starten", cancel: "Auftrag beenden", steer: "Anweisung geben",
  pause: "Auftrag pausieren", resume: "Auftrag fortsetzen",
};
const confirms: Record<Operation, string> = {
  admit: "Jetzt starten", cancel: "Jetzt beenden", steer: "Jetzt senden", pause: "Jetzt pausieren", resume: "Jetzt fortsetzen",
};
const effects: Record<Operation, string> = {
  admit: "Der Auftrag arbeitet nur in diesem Arbeitsbereich und in den Grenzen des Hosts.",
  cancel: "Ein beendeter Auftrag kann nicht weiterlaufen. Was er schon getan hat, bleibt.",
  steer: "Der nächste Schritt des Auftrags erhält die Anweisung. Sie gibt keine Rechte und kein Budget dazu.",
  pause: "Der Auftrag hält am nächsten sicheren Punkt an. Sein Zeitbudget läuft während der Pause weiter.",
  resume: "Der Auftrag läuft nach seiner Pause weiter. Das beantwortet keine Frage des Auftrags.",
};
const outcomes: Record<Exclude<Outcome, "requested">, string> = {
  admitted: "Der Auftrag wurde gestartet.",
  delivered: "Der nächste Schritt hat die Anweisung. Das zeigt nicht, dass der Auftrag sie befolgt hat.",
  cancelled: "Beendet. Der Host hat das Ende des Auftrags bestätigt.",
  paused: "Pausiert. Das Zeitbudget läuft weiter.",
  resumed: "Der Auftrag läuft weiter.",
  already_terminal: "Der Auftrag war schon zu Ende. Es wurde nichts geändert.",
  unconfirmed: "Der Ausgang ist unbekannt. Die Änderung wird nicht wiederholt. Prüfe den Stand des Auftrags.",
};
const requests: Record<Operation, string> = {
  admit: "Angefordert. Der Start ist noch nicht bestätigt.",
  cancel: "Beenden angefordert. Noch ist nicht bestätigt, dass der Auftrag zu Ende ist.",
  steer: "Die Anweisung wartet auf den nächsten Schritt des Auftrags.",
  pause: "Pause angefordert. Der Auftrag läuft bis zum nächsten sicheren Punkt.",
  resume: "Fortsetzen angefordert. Es ist noch nicht bestätigt.",
};
const statuses = {
  uncertain: "Die Antwort fehlt. Die Änderung wird nicht erneut gesendet. Prüfe, was daraus wurde.",
  busy: "Der Host ist noch beschäftigt. Versuche es gleich erneut.",
  conflict: "Es wurde nichts geändert. Der Auftrag ist nicht mehr wie angezeigt.",
  protected: "Es wurde nichts geändert. Der Host hat das nicht zugelassen.",
  changed: "Die Ansicht ist nicht mehr aktuell. Es wurde nichts geändert.",
  unavailable: "Aufträge lassen sich von diesem Gerät gerade nicht steuern.",
  settled: "Es gibt keine offene Anfrage.",
  too_long: "Diese Nachricht ist zu lang, um daraus einen Auftrag zu starten.",
  no_receipt: "Der Host hat keinen Beleg zu dieser Anfrage. Es wurde nichts getan.",
  project: "Aus dem Gespräch eines Projekts mit eigenem Gedächtnis lässt sich kein Auftrag starten. Öffne dafür ein "
    + "anderes Gespräch.",
  thread_refused: "Es wurde nichts gestartet, auch nicht im Hauptgespräch. Der Host hat keinen Auftrag aus diesem "
    + "Gespräch angenommen. Vielleicht ist er dafür zu alt, oder das Gespräch, der Arbeitsbereich oder die Prüfung hat "
    + "sich geändert.",
};
// These belong to the assistant. Every other answer belongs to its conversation.
const common: readonly string[] = [
  "jobs", "job", "receipt", "rights", "uncertain", "busy", "no_receipt", "settled",
];
const kinds: Record<string, string> = { cycle: "Arbeitszyklus", job: "Hintergrundauftrag" };
const states: Record<string, string> = {
  scheduled: "Geplant", pending: "Vorgemerkt", ready: "Bereit", running: "Läuft",
  outcome_unknown: "Ergebnis offen", blocked: "Blockiert", completed: "Abgeschlossen",
  failed: "Fehlgeschlagen", timed_out: "Zeitlimit erreicht", cancelled: "Abgebrochen", skipped: "Ausgelassen",
};
const waits: Record<string, string> = {
  question: "Antwort auf eine Frage", approval: "Freigabe", budget: "Budget",
  owner_budget: "Budget des Eigentümers", capacity: "Freie Kapazität", paused: "Ende der Pause",
  not_due: "Fälligkeit",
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
function date(value: unknown): string {
  const found = filled(value);
  check(Number.isFinite(Date.parse(found)));
  return found;
}
// The host sends a revision as text, because JavaScript would round it.
function digits(value: unknown): string {
  const found = filled(value);
  check(/^(?:0|[1-9]\d{0,19})$/.test(found));
  return found;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function rows<T>(value: unknown, limit: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= limit);
  return value.map(item => read(item));
}
function lifetime(value: unknown): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= 90_000);
  return value;
}
function operation(value: unknown): Operation {
  const found = filled(value);
  check(Object.hasOwn(operations, found));
  return found as Operation;
}
function outcome(value: unknown): Outcome {
  const found = filled(value);
  check(found === "requested" || Object.hasOwn(outcomes, found));
  return found as Outcome;
}

function readRights(value: unknown): Rights {
  const rights = fields(value);
  return { admit: flag(rights.admit), cancel: flag(rights.cancel), steer: flag(rights.steer) };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    item: filled(row.item), kind: filled(row.kind), title: maybe(row.title, filled), state: filled(row.state),
    waiting: maybe(row.waiting, filled), updated_at: date(row.updated_at),
  };
}

function readJob(value: unknown): Job {
  const job = fields(value);
  return {
    kind: filled(job.kind), title: maybe(job.title, filled), state: filled(job.state), revision: digits(job.revision),
    can_cancel: flag(job.can_cancel), can_steer: flag(job.can_steer),
    can_pause: flag(job.can_pause), can_resume: flag(job.can_resume),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readWorkControl(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "uncertain":
      case "busy":
      case "conflict":
      case "protected":
      case "changed":
      case "unavailable":
      case "settled":
      case "too_long":
      case "project":
      case "thread_refused":
        return { status: answer.status };
      case "no_receipt": return { status: "no_receipt", rights: readRights(answer.rights) };
      case "rights":
        return { status: "rights", rights: readRights(answer.rights), unsettled: flag(answer.unsettled) };
      case "jobs": {
        const list = rows(answer.rows, 40, readRow);
        check(new Set(list.map(row => row.item)).size === list.length);
        return {
          status: "jobs", valid_ms: lifetime(answer.valid_ms), rights: readRights(answer.rights),
          unsettled: flag(answer.unsettled), listed: flag(answer.listed), partial: flag(answer.partial), rows: list,
        };
      }
      case "job": return {
        status: "job", valid_ms: lifetime(answer.valid_ms), rights: readRights(answer.rights), job: readJob(answer.job),
      };
      case "start": return {
        status: "start", valid_ms: lifetime(answer.valid_ms), rights: readRights(answer.rights),
        message: filled(answer.message), task: maybe(answer.task, filled), workspaces: rows(answer.workspaces, 4, filled),
      };
      case "review": {
        const found = {
          operation: operation(answer.operation), text: maybe(answer.text, filled),
          workspace: maybe(answer.workspace, filled), job: maybe(answer.job, readJob),
        };
        // The person confirms only what is shown in full.
        check((found.operation === "admit" || found.operation === "steer") === (found.text !== null));
        check((found.operation === "admit") === (found.workspace !== null));
        check((found.operation === "admit") === (found.job === null));
        return {
          status: "review", valid_ms: lifetime(answer.valid_ms), rights: readRights(answer.rights),
          review: filled(answer.review), ...found,
        };
      }
      case "receipt": return {
        status: "receipt", rights: readRights(answer.rights), item: filled(answer.item),
        operation: operation(answer.operation), outcome: outcome(answer.outcome),
        revision: maybe(answer.revision, digits), recorded_at: date(answer.recorded_at),
      };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** The conversation on display. After a switch the history is missing for a moment. */
function conversation(state: SlotProps["state"]): string | null {
  return state.threads ? state.threads.current : state.history?.thread ?? null;
}

function useAnswer(state: SlotProps["state"]): { data: unknown; answer: Answer | undefined } {
  const data = state.domains?.work_control;
  const answer = useMemo(() => readWorkControl(data), [data]);
  // The last answer stays after a change of the conversation. A preview or a
  // refusal of the former one then counts as missing.
  if (answer && !common.includes(answer.status)
    && (data as { thread?: unknown }).thread !== conversation(state)) return { data: undefined, answer: undefined };
  return { data, answer };
}

function send(run: SlotProps["run"], step: Record<string, unknown>) {
  void run({ action: "domain", domain: "work_control", operation: step });
}

// The rights belong to the assistant. A sent message or another conversation
// drops the last answer, but not them. The host checks every start again.
const admitting = new Set<string>();

function admits(selection: string | null | undefined, answer: Answer | undefined): boolean {
  if (!selection) return false;
  if (answer && "rights" in answer) {
    if (answer.rights.admit) admitting.add(selection);
    else admitting.delete(selection);
  }
  return admitting.has(selection);
}

/** Whether a sent change still has no final answer. */
function open(answer: Answer): boolean {
  return answer.status === "uncertain" || (answer.status === "receipt" && answer.outcome === "requested");
}

// Always mounted and never visible. It asks once for the rights and follows a
// sent change with a few growing pauses. It only reads.
function Follow({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const { data, answer } = useAnswer(state);
  // Recorded here too, because no message may be on display.
  admits(session.selection, answer);
  const asked = useRef(false);
  const following = useRef(false);
  const attempt = useRef(0);
  const { domains } = session as SlotProps["session"] & { domains?: unknown };
  // Every read of this kind closes these views, here and in the bridge.
  const elsewhere = !!(state.notebook || state.management || state.setup || state.incidents);
  const wait = busy || elsewhere;
  // The job list reads at first. A second read at the same time would be lost.
  const first = Array.isArray(domains) && domains.includes("work_list") && state.domains?.work_list === undefined;
  const reviewing = !!(state.settings || state.lifecycle || state.cycle);
  useEffect(() => {
    if (asked.current || wait || first || reviewing || session.pending || data !== undefined) return;
    asked.current = true;
    send(run, { op: "rights" });
  }, [wait, first, reviewing, session.pending, data, run]);
  useEffect(() => {
    if (!answer) return;
    if (open(answer)) following.current = true;
    else if (answer.status !== "busy") {
      following.current = false;
      attempt.current = 0;
    }
    const delay = delays[attempt.current];
    if (!following.current || wait || delay === undefined) return;
    const timer = window.setTimeout(() => {
      attempt.current += 1;
      send(run, { op: "receipt" });
    }, delay);
    return () => window.clearTimeout(timer);
  }, [answer, wait, run]);
  return null;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Name({ job }: { job: { kind: string; title: string | null } }) {
  return <>{word(kinds, job.kind)}{job.title !== null && <> · <bdi>{job.title}</bdi></>}</>;
}

/** Whether exactly this answer has ended. */
function useExpired(data: unknown, valid_ms: number | undefined): boolean {
  const [expired, setExpired] = useState<unknown>();
  useEffect(() => {
    if (valid_ms === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid_ms);
    return () => window.clearTimeout(timer);
  }, [data, valid_ms]);
  return data !== undefined && data === expired;
}

/** One text for new work or an instruction. It is previewed and never sent directly. */
function Text({ label, initial, wait, onReview }: {
  label: string; initial: string; wait: boolean; onReview: (text: string) => void;
}) {
  const [text, setText] = useState(initial);
  const size = new TextEncoder().encode(text).length;
  return <>
    <label>{label}
      <textarea rows={4} value={text} disabled={wait} onChange={event => setText(event.target.value)} />
    </label>
    {size > TEXT_BYTES && <p role="status">Der Text ist zu lang: {size} von {TEXT_BYTES} Bytes.</p>}
    <button disabled={wait || text.trim() === "" || size > TEXT_BYTES} onClick={() => onReview(text)}>Prüfen</button>
  </>;
}

function Prepare({ start, wait, run }: { start: Start; wait: boolean; run: SlotProps["run"] }) {
  const [chosen, setChosen] = useState(start.workspaces[0]);
  if (chosen === undefined) return <p>Der Host hat keinen Arbeitsbereich für neue Aufträge freigegeben.</p>;
  return <>
    <label>Arbeitsbereich
      <select value={chosen} disabled={wait} onChange={event => setChosen(event.target.value)}>
        {start.workspaces.map(name => <option key={name} value={name}>{name}</option>)}
      </select>
    </label>
    {start.task === null && <p>Deine Nachricht ist zu lang für eine Aufgabe. Schreibe eine kürzere.</p>}
    <Text label="Aufgabe" initial={start.task ?? ""} wait={wait}
      onReview={text => send(run, { op: "preview", operation: "admit", text, workspace: chosen })} />
  </>;
}

function Controls({ job, wait, run }: { job: Job; wait: boolean; run: SlotProps["run"] }) {
  const preview = (step: Operation, text: string | null) =>
    send(run, { op: "preview", operation: step, text, workspace: null });
  if (!job.can_cancel && !job.can_steer && !job.can_pause && !job.can_resume) {
    return <p>Dieses Gerät kann an diesem Auftrag gerade nichts ändern.</p>;
  }
  return <>
    {job.can_pause && <p>{effects.pause}</p>}
    <div className="assistant-bar">
      {job.can_pause && <button disabled={wait} onClick={() => preview("pause", null)}>Pausieren</button>}
      {job.can_resume && <button disabled={wait} onClick={() => preview("resume", null)}>Fortsetzen</button>}
      {job.can_cancel && <button disabled={wait} onClick={() => preview("cancel", null)}>Beenden</button>}
    </div>
    {job.can_steer && <Text label="Anweisung" initial="" wait={wait} onReview={text => preview("steer", text)} />}
  </>;
}

function Confirm({ review, expired, wait, run }: {
  review: Review; expired: boolean; wait: boolean; run: SlotProps["run"];
}) {
  if (expired) return <p role="status">Die Vorschau ist abgelaufen. Es wurde nichts gesendet.</p>;
  return <div role="group" aria-label="Änderung bestätigen">
    <h4>{operations[review.operation]}</h4>
    {review.job !== null && <p><Name job={review.job} /> · {word(states, review.job.state)}</p>}
    {review.workspace !== null && <p>Arbeitsbereich: <bdi>{review.workspace}</bdi></p>}
    {review.text !== null && <p className="harw-data-block-text"><bdi>{review.text}</bdi></p>}
    <p>{effects[review.operation]}</p>
    <button className="primary" disabled={wait} onClick={() => send(run, { op: "apply", review: review.review })}>
      {confirms[review.operation]}
    </button>
  </div>;
}

function Result({ receipt, wait, run }: { receipt: Receipt; wait: boolean; run: SlotProps["run"] }) {
  return <>
    <p role="status">{receipt.outcome === "requested" ? requests[receipt.operation] : outcomes[receipt.outcome]}</p>
    <p>{operations[receipt.operation]} · <Time value={receipt.recorded_at} /></p>
    <div className="assistant-bar">
      {receipt.outcome === "requested" && <Look wait={wait} run={run} />}
      <button disabled={wait} onClick={() => send(run, { op: "open", item: receipt.item })}>Auftrag anzeigen</button>
    </div>
  </>;
}

function Look({ wait, run }: { wait: boolean; run: SlotProps["run"] }) {
  return <button disabled={wait} onClick={() => send(run, { op: "receipt" })}>Anfrage prüfen</button>;
}

/** How new work starts from this view. The chat also offers it at single messages. */
function Begin({ session, state, busy, run }: SlotProps) {
  const current = conversation(state);
  if (current === null) return <p>Einen Auftrag startest du an einer deiner Nachrichten im Chat.</p>;
  if (isProjectThread(current)) return <p>{statuses.project}</p>;
  const history = state.history?.thread === current ? state.history : undefined;
  const own = (history?.messages ?? [])
    .filter(message => message.role === "user" && !message.truncated && message.more === null).reverse();
  return <>
    <p>Um aus diesem Gespräch einen Auftrag zu starten, wähle hier eine deiner Nachrichten. Gezeigt werden nur
      vollständige Nachrichten, die im Chat geladen sind.</p>
    {(!history || own.length === 0) && <p>Im Chat ist keine vollständige eigene Nachricht geladen.</p>}
    {history && own.map(message => <article key={message.id}>
      <p className="harw-data-block-text"><bdi>{message.text}</bdi></p>
      <button disabled={busy || session.pending}
        onClick={() => send(run, { op: "start", head: history.head, message: message.id })}>Auftrag starten</button>
    </article>)}
  </>;
}

function List({ jobs, ...props }: SlotProps & { jobs: Jobs }) {
  const { busy: wait, run } = props;
  const controls = jobs.rights.cancel || jobs.rights.steer;
  return <>
    {jobs.unsettled && <><p role="status">Deine letzte Anfrage ist noch nicht bestätigt.</p><Look wait={wait} run={run} /></>}
    {jobs.rights.admit && <Begin {...props} />}
    {!jobs.listed && <p role="status">Die Liste der Aufträge ist gerade nicht verfügbar.</p>}
    {jobs.partial && <p role="status">Diese Liste ist unvollständig.</p>}
    {controls && jobs.listed && !jobs.partial && jobs.rows.length === 0 && <p>Keine laufenden oder wartenden Aufträge</p>}
    {jobs.rows.map(row => <article key={row.item}>
      <h4><Name job={row} /></h4>
      <p>{word(states, row.state)}{row.waiting !== null && ` · Wartet auf: ${word(waits, row.waiting)}`} · <Time
        value={row.updated_at} /></p>
      <button disabled={wait} onClick={() => send(run, { op: "open", item: row.item })}>Auftrag öffnen</button>
    </article>)}
  </>;
}

/** The current answer. A change needs its own preview, so an old view stays harmless. */
function Current(props: SlotProps): JSX.Element | null {
  const { state, busy, run } = props;
  const { data, answer } = useAnswer(state);
  const expired = useExpired(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  // The text inputs belong to exactly one answer.
  const [version, setVersion] = useState({ data, count: 0 });
  if (version.data !== data) setVersion({ data, count: version.count + 1 });
  if (data === undefined) return null;
  if (!answer) return <p role="status">Die Antwort konnte nicht gelesen werden.</p>;
  switch (answer.status) {
    case "rights": return answer.unsettled
      ? <><p role="status">Deine letzte Anfrage ist noch nicht bestätigt.</p><Look wait={busy} run={run} /></> : null;
    case "jobs": return expired ? <p role="status">Die Ansicht ist nicht mehr aktuell.</p>
      : <List {...props} jobs={answer} />;
    case "job": return <>
      <h4><Name job={answer.job} /></h4>
      <p>{word(states, answer.job.state)} · Revision {answer.job.revision}</p>
      {expired && <p role="status">Dieser Stand ist nicht mehr aktuell.</p>}
      <Controls key={version.count} job={answer.job} wait={busy} run={run} />
    </>;
    case "start": return <Prepare key={version.count} start={answer} wait={busy} run={run} />;
    case "review": return <Confirm review={answer} expired={expired} wait={busy} run={run} />;
    case "receipt": return <Result receipt={answer} wait={busy} run={run} />;
    case "uncertain": return <><p role="status">{statuses.uncertain}</p><Look wait={busy} run={run} /></>;
    default: return <p role="status">{statuses[answer.status]}</p>;
  }
}

function WorkControl(props: SlotProps): JSX.Element {
  const { state, busy, run } = props;
  const { data } = useAnswer(state);
  const load = <div className="assistant-bar">
    <button disabled={busy} onClick={() => send(run, { op: "list" })}>Laufende und wartende Aufträge</button>
  </div>;
  return data === undefined ? load : <><Current {...props} />{load}</>;
}

// Only an own message that is shown in full can start work. The bridge reads
// its text again and never takes it from here.
function FromMessage(props: MessageProps): JSX.Element | null {
  const { message, session, state, busy, run } = props;
  const { answer } = useAnswer(state);
  const admit = admits(session.selection, answer);
  const [mine, setMine] = useState(false);
  const [seen, setSeen] = useState<Answer>();
  if (answer !== undefined && answer !== seen) {
    setSeen(answer);
    // The answers after this start belong to it until something else is opened.
    if (answer.status === "start") setMine(answer.message === message.id);
    else if (answer.status === "jobs" || answer.status === "job" || answer.status === "rights") setMine(false);
  }
  const head = state.history?.head;
  if (message.role !== "user" || message.truncated || message.more !== null) return null;
  if (!admit || head === undefined) return null;
  // The host starts no work from an archived conversation.
  const current = conversation(state);
  if (state.threads?.rows?.some(row => row.thread === current && row.archived)) return null;
  return <>
    <button disabled={busy || session.pending}
      onClick={() => send(run, { op: "start", head, message: message.id })}>Auftrag starten</button>
    {mine && <Current {...props} />}
  </>;
}

export const workControl: Slot = {
  header: Follow, message: FromMessage, tab: { label: "Aufträge steuern", View: WorkControl },
  named: true,
};
