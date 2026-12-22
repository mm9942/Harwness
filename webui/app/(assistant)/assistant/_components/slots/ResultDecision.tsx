import { useEffect, useMemo, useState, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Decisions on finished results. A decision is only recorded: it starts,
// publishes and approves nothing. Every text of a result is foreign and only
// ever rendered as text. `item` and `review` are opaque handles of the bridge.

type Decision = "accepted" | "rejected" | "clarification_requested";
type Row = { item: string; title: string | null; from: string | null; updated_at: string; open: boolean };
type Stored = {
  revision: string; decision: Decision; note: string | null; decided_at: string; receipt: string;
};
type Check = { criterion: string; outcome: string; note: string | null };
type Output = { findings: string[]; limitations: string[]; open_questions: string[]; checks: Check[] };
type Content =
  | { kind: "cycle"; objective: string; criteria: string[]; verified_criteria: number }
  | { kind: "contribution"; from: string; output: Output | null };
type Results = { status: "results"; valid_ms: number; partial: boolean; rows: Row[] };
type Result = {
  status: "result"; valid_ms: number; writable: boolean; content: Content | null;
  current: Stored | null; history: Stored[];
};
type Review = { status: "review"; valid_ms: number; review: string; decision: Decision; note: string | null };
type Answer =
  | Results
  | Result
  | Review
  | { status: "saved"; replay: boolean; record: Stored }
  | { status: "conflict"; gone: boolean }
  | { status: "protected" | "uncertain" | "missing" | "changed" | "unavailable" };

const NOTE_BYTES = 1024;

const decisions: Record<Decision, string> = {
  accepted: "Angenommen", rejected: "Abgelehnt", clarification_requested: "Rückfrage gestellt",
};
const checks: Record<string, string> = { met: "Erfüllt", not_met: "Nicht erfüllt", unresolved: "Ungeklärt" };
const outcomes = {
  protected: "Es wurde nichts gespeichert. Die Prüfung ist nicht mehr gültig.",
  uncertain: "Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.",
  missing: "Für diese Arbeit gibt es kein geprüftes Ergebnis.",
  changed: "Die Ansicht ist nicht mehr aktuell. Es wurde nichts gespeichert.",
  unavailable: "Ergebnisse sind für dieses Gerät nicht verfügbar.",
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
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}
function rows<T>(value: unknown, limit: number, read: (item: unknown) => T): T[] {
  check(Array.isArray(value) && value.length <= limit);
  return value.map(read);
}
function lifetime(value: unknown): number {
  check(typeof value === "number" && Number.isSafeInteger(value) && value >= 0 && value <= 90_000);
  return value;
}
function decision(value: unknown): Decision {
  check(value === "accepted" || value === "rejected" || value === "clarification_requested");
  return value;
}

function readStored(value: unknown): Stored {
  const row = fields(value);
  const found = {
    revision: digits(row.revision), decision: decision(row.decision), note: maybe(row.note, filled),
    decided_at: date(row.decided_at), receipt: filled(row.receipt),
  };
  check(found.decision !== "clarification_requested" || found.note !== null);
  return found;
}

function readOutput(value: unknown): Output {
  const output = fields(value);
  return {
    findings: rows(output.findings, 16, filled), limitations: rows(output.limitations, 8, filled),
    open_questions: rows(output.open_questions, 8, filled),
    checks: rows(output.checks, 8, item => {
      const row = fields(item);
      return { criterion: filled(row.criterion), outcome: filled(row.outcome), note: maybe(row.note, filled) };
    }),
  };
}

function readContent(value: unknown): Content {
  const content = fields(value);
  if (content.kind === "cycle") {
    const { verified_criteria } = content;
    check(typeof verified_criteria === "number" && Number.isSafeInteger(verified_criteria) && verified_criteria > 0);
    return {
      kind: "cycle", objective: filled(content.objective), criteria: rows(content.criteria, 32, filled),
      verified_criteria,
    };
  }
  check(content.kind === "contribution");
  return { kind: "contribution", from: filled(content.from), output: maybe(content.output, readOutput) };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    item: filled(row.item), title: maybe(row.title, filled), from: maybe(row.from, filled),
    updated_at: date(row.updated_at), open: flag(row.open),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readResultDecision(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "protected":
      case "uncertain":
      case "missing":
      case "changed":
      case "unavailable":
        return { status: answer.status };
      case "conflict": return { status: "conflict", gone: flag(answer.gone) };
      case "results": {
        const list = rows(answer.rows, 20, readRow);
        check(new Set(list.map(row => row.item)).size === list.length);
        return {
          status: "results", valid_ms: lifetime(answer.valid_ms), partial: flag(answer.partial), rows: list,
        };
      }
      case "result": return {
        status: "result", valid_ms: lifetime(answer.valid_ms), writable: flag(answer.writable),
        content: maybe(answer.content, readContent), current: maybe(answer.current, readStored),
        history: rows(answer.history, 8, readStored),
      };
      case "review": {
        const found = { decision: decision(answer.decision), note: maybe(answer.note, filled) };
        check(found.decision !== "clarification_requested" || found.note !== null);
        return { status: "review", valid_ms: lifetime(answer.valid_ms), review: filled(answer.review), ...found };
      }
      case "saved":
        return { status: "saved", replay: flag(answer.replay), record: readStored(answer.record) };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** Only a draft. The person sends it in the chat, or does not. */
export function followUp(note: string): string {
  return `Rückfrage zu einem deiner Ergebnisse:\n${note}`;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function name(row: Row): JSX.Element {
  if (row.title !== null) return <bdi>{row.title}</bdi>;
  if (row.from !== null) return <>Beitrag von <bdi>{row.from}</bdi></>;
  return <>Ergebnis</>;
}

function Entries({ label, values }: { label: string; values: string[] }) {
  return values.length === 0 ? null : <>
    <h5>{label}</h5>
    <ul>{values.map((value, index) => <li key={index} className="harw-data-block-text"><bdi>{value}</bdi></li>)}</ul>
  </>;
}

function Shown({ content }: { content: Content | null }) {
  if (content === null) return <p>Der Inhalt kann hier nicht gezeigt werden.</p>;
  if (content.kind === "cycle") return <>
    <h4>Ziel</h4>
    <p className="harw-data-block-text"><bdi>{content.objective}</bdi></p>
    <p>{content.verified_criteria === 1 ? "1 Prüfung" : `${content.verified_criteria} Prüfungen`} bestanden</p>
    <ul>{content.criteria.map(criterion => <li key={criterion}><bdi>{criterion}</bdi></li>)}</ul>
  </>;
  const { from, output } = content;
  return <>
    <h4>Beitrag von <bdi>{from}</bdi></h4>
    {output === null ? <p>Nur eine Datei wurde geprüft. Es gibt keinen Text.</p> : <section
      aria-label="Ungeprüfter Text der anderen Assistenz">
      <p><strong>Ungeprüfter Text der anderen Assistenz</strong></p>
      <Entries label="Erkenntnisse" values={output.findings} />
      <Entries label="Einschränkungen" values={output.limitations} />
      <Entries label="Offene Fragen" values={output.open_questions} />
      {output.checks.length > 0 && <>
        <h5>Eigene Einschätzung</h5>
        <ul>{output.checks.map(row => <li key={row.criterion}>
          <bdi>{row.criterion}</bdi>: {Object.hasOwn(checks, row.outcome) ? checks[row.outcome] : "Nicht unterstützt"}
          {row.note !== null && <> · <bdi>{row.note}</bdi></>}
        </li>)}</ul>
      </>}
    </section>}
  </>;
}

function Entry({ record }: { record: Stored }) {
  return <>
    <dl className="assistant-facts">
      <div><dt>Entscheidung</dt><dd>{decisions[record.decision]}</dd></div>
      <div><dt>Zeit</dt><dd><Time value={record.decided_at} /></dd></div>
      <div><dt>Revision</dt><dd>{record.revision}</dd></div>
      <div><dt>Beleg</dt><dd><code>{record.receipt}</code></dd></div>
    </dl>
    {record.note !== null && <p className="harw-data-block-text"><bdi>{record.note}</bdi></p>}
  </>;
}

function ResultDecision({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.result_decision;
  const answer = useMemo(() => readResultDecision(data), [data]);
  // Both belong to exactly one answer and end with it.
  const [expired, setExpired] = useState<unknown>();
  const [draft, setDraft] = useState<{ data: unknown; note: string }>();
  const [copied, setCopied] = useState<{ data: unknown; done: boolean }>();
  const valid = answer && "valid_ms" in answer ? answer.valid_ms : undefined;
  useEffect(() => {
    if (valid === undefined) return;
    const timer = window.setTimeout(() => setExpired(data), valid);
    return () => window.clearTimeout(timer);
  }, [valid, data]);
  const wait = busy || session.pending;
  const send = (operation: Record<string, unknown>) => {
    setDraft(undefined);
    void run({ action: "domain", domain: "result_decision", operation });
  };
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={wait} onClick={() => send({ op: "list" })}>{label}</button>
  </div>;

  if (data === undefined) return busy ? <p role="status">Wird geladen …</p> : load("Ergebnisse anzeigen");
  if (!answer) return <><p role="status">Die Antwort konnte nicht gelesen werden.</p>{load("Neu laden")}</>;
  if (answer.status === "conflict") return <>
    <p role="status">Es wurde nichts gespeichert. {answer.gone
      ? "Dieses Ergebnis ist nicht mehr verfügbar."
      : "Das Ergebnis oder seine Entscheidung hat sich geändert."}</p>
    {load("Neu laden")}
  </>;
  if (answer.status === "saved") {
    const { record, replay } = answer;
    const message = record.decision === "clarification_requested" && record.note !== null
      ? followUp(record.note) : undefined;
    const copy = copied?.data === data ? copied : undefined;
    return <>
      <p role="status">{replay ? "Diese Entscheidung war bereits gespeichert." : "Entscheidung gespeichert."}</p>
      <Entry record={record} />
      {message !== undefined && <>
        <label>Vorbereitete Nachricht
          <textarea readOnly rows={4} value={message} />
        </label>
        <p>Es wurde nichts gesendet. Kopiere den Text und sende ihn selbst im Chat.</p>
        <button onClick={() => {
          // The clipboard is missing without a secure context.
          Promise.resolve().then(() => navigator.clipboard.writeText(message)).then(
            () => setCopied({ data, done: true }),
            () => setCopied({ data, done: false }),
          );
        }}>Text kopieren</button>
        {copy && <p role="status">{copy.done
          ? "Kopiert." : "Kopieren ist nicht möglich. Markiere den Text und kopiere ihn selbst."}</p>}
      </>}
      {load("Zur Liste")}
    </>;
  }
  if (answer.status !== "results" && answer.status !== "result" && answer.status !== "review") return <>
    <p role="status">{outcomes[answer.status]}</p>
    {load("Neu laden")}
  </>;
  if (data === expired) return <><p role="status">Die Ansicht ist abgelaufen.</p>{load("Neu laden")}</>;
  if (answer.status === "results") return <>
    {answer.partial && <p role="status">Nicht alle Ergebnisse konnten gelesen oder gezeigt werden.</p>}
    {answer.rows.length === 0 && !answer.partial && <p>Keine fertigen Ergebnisse</p>}
    {answer.rows.map(row => <article key={row.item}>
      <h4>{name(row)}</h4>
      <p>{row.open ? "Entscheidung offen" : "Entschieden"} · <Time value={row.updated_at} /></p>
      <button disabled={wait} onClick={() => send({ op: "open", item: row.item })}>Ergebnis öffnen</button>
    </article>)}
    {load("Neu laden")}
  </>;
  if (answer.status === "review") return <div role="group" aria-label="Entscheidung bestätigen">
    <h4>{decisions[answer.decision]}</h4>
    {answer.note === null ? <p>Keine Notiz</p> : <p className="harw-data-block-text"><bdi>{answer.note}</bdi></p>}
    <p>Eine Entscheidung startet, veröffentlicht und genehmigt nichts.</p>
    <div className="assistant-bar">
      <button className="primary" disabled={wait} onClick={() => send({ op: "apply", review: answer.review })}>
        Diese Entscheidung speichern
      </button>
      <button disabled={wait} onClick={() => send({ op: "list" })}>Abbrechen</button>
    </div>
  </div>;

  const note = draft?.data === data ? draft.note : "";
  const size = new TextEncoder().encode(note).length;
  const blank = note.trim() === "";
  const preview = (choice: Decision) => send({ op: "preview", decision: choice, note: blank ? null : note });
  return <>
    <Shown content={answer.content} />
    <h4>{answer.current === null ? "Entscheidung offen" : "Aktuelle Entscheidung"}</h4>
    {answer.current !== null && <Entry record={answer.current} />}
    {answer.history.length > 0 && <details>
      <summary>Frühere Entscheidungen</summary>
      {answer.history.map(record => <article key={record.receipt}><Entry record={record} /></article>)}
    </details>}
    <p>Eine Entscheidung startet, veröffentlicht und genehmigt nichts.</p>
    {answer.writable ? <>
      <label>Notiz
        <textarea rows={3} value={note} disabled={wait}
          onChange={event => setDraft({ data, note: event.target.value })} />
      </label>
      <p role="status">{size > NOTE_BYTES
        ? `Die Notiz ist zu lang: ${size} von ${NOTE_BYTES} Bytes.`
        : "Für eine Rückfrage ist eine Notiz erforderlich."}</p>
      <div className="assistant-bar">
        <button disabled={wait || size > NOTE_BYTES} onClick={() => preview("accepted")}>Annehmen</button>
        <button disabled={wait || size > NOTE_BYTES} onClick={() => preview("rejected")}>Ablehnen</button>
        <button disabled={wait || blank || size > NOTE_BYTES}
          onClick={() => preview("clarification_requested")}>Rückfrage stellen</button>
      </div>
    </> : <p>Dieses Gerät kann Ergebnisse nur ansehen.</p>}
    {load("Zur Liste")}
  </>;
}

export const resultDecision: Slot = { tab: { label: "Ergebnisse", View: ResultDecision } };
