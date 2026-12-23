import { useEffect, useMemo, useState, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Decisions on finished results. A decision is only recorded: it starts,
// publishes and approves nothing. Every text of a result is foreign and only
// ever rendered as text. `item` and `review` are opaque handles of the bridge.
// Assistants on two servers can have the same name, so a result from another
// server is never shown without it.

type Decision = "accepted" | "rejected" | "clarification_requested";
type Gap = "missing" | "damaged" | "unconfirmed" | "open" | "failed" | "cancelled";
type OtherServers = "included" | "hidden" | "not_offered";
type Kind = "analysis" | "review";
type Row = {
  item: string; title: string | null; from: string | null; server: string | null; updated_at: string;
  open: boolean; can_open: boolean;
};
type Stored = {
  revision: string; decision: Decision; note: string | null; decided_at: string; receipt: string;
};
type Check = { criterion: string; outcome: string; note: string | null };
type Output = { findings: string[]; limitations: string[]; open_questions: string[]; checks: Check[] };
type Content =
  | { kind: "cycle"; objective: string; criteria: string[]; verified_criteria: number }
  | { kind: "contribution"; from: string; output: Output | null }
  | {
    kind: "peer"; from: string; server: string; work_kind: Kind; state: "completed"; receipt: string;
    output: Output | null;
  };
type Results = {
  status: "results"; valid_ms: number; partial: boolean; other_servers: OtherServers; rows: Row[];
};
type Result = {
  status: "result"; valid_ms: number; writable: boolean; peer: boolean; comparable: boolean;
  content: Content | null; current: Stored | null; history: Stored[];
};
// Without a text and a gap the text was too long for the comparison.
type Compared = {
  item: string; from: string; server: string | null; outcomes: string[]; output: Output | null; gap: Gap | null;
};
type Comparison = {
  status: "comparison"; valid_ms: number; partial: boolean; criteria: string[]; rows: Compared[];
};
type Review = {
  status: "review"; valid_ms: number; review: string; decision: Decision; note: string | null; peer: boolean;
};
type Answer =
  | Results
  | Result
  | Comparison
  | Review
  | { status: "saved"; replay: boolean; record: Stored; peer: boolean }
  | { status: "conflict"; gone: boolean }
  | { status: "missing"; reason: Gap | null }
  | {
    status: "protected" | "uncertain" | "changed" | "unavailable" | "no_comparison" | "compare_unsupported";
  };

const NOTE_BYTES = 1024;

const decisions: Record<Decision, string> = {
  accepted: "Angenommen", rejected: "Abgelehnt", clarification_requested: "Rückfrage gestellt",
};
const checks: Record<string, string> = { met: "Erfüllt", not_met: "Nicht erfüllt", unresolved: "Ungeklärt" };
const outcomes = {
  protected: "Es wurde nichts gespeichert. Die Prüfung ist nicht mehr gültig.",
  uncertain: "Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.",
  changed: "Die Ansicht ist nicht mehr aktuell. Es wurde nichts gespeichert.",
  unavailable: "Ergebnisse sind für dieses Gerät nicht verfügbar.",
  no_comparison: "Dieses Ergebnis hat keine Aufgabe, deren Antworten sich vergleichen lassen, oder es gibt es nicht mehr.",
  compare_unsupported: "Dieser Server kann Ergebnisse noch nicht vergleichen. Er braucht eine neuere harw-Version.",
};
const MISSING = "Für diese Arbeit gibt es kein geprüftes Ergebnis.";
const CONTENT_MISSING = "Der Inhalt kann hier nicht gezeigt werden.";
const gaps: Record<Gap, string> = {
  missing: "Auf deinem Server ist kein Text zu dieser Arbeit gespeichert.",
  damaged: "Der gespeicherte Text passt nicht zu seinem Beleg. Er wird nicht gezeigt.",
  unconfirmed: "Der Ausgang dieser Arbeit ist nicht bestätigt. Vielleicht gibt es ein Ergebnis.",
  open: "Diese Arbeit ist noch nicht fertig.",
  failed: "Diese Arbeit ist fehlgeschlagen. Es gibt kein Ergebnis.",
  cancelled: "Diese Arbeit wurde abgelehnt oder abgebrochen. Es gibt kein Ergebnis.",
};
const otherServers: Record<OtherServers, string | null> = {
  included: null,
  hidden: "Ergebnisse von anderen Servern sieht nur ein Gerät, das entscheiden darf.",
  not_offered:
    "Ergebnisse von anderen Servern sind auf diesem Server nicht verfügbar. Er braucht eine neuere harw-Version.",
};
const kinds: Record<Kind, string> = { analysis: "Analyse", review: "Prüfung" };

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

function gap(value: unknown): Gap {
  check(typeof value === "string" && Object.hasOwn(gaps, value));
  return value as Gap;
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
  if (content.kind === "peer") {
    const { work_kind, state } = content;
    check(work_kind === "analysis" || work_kind === "review");
    check(state === "completed");
    return {
      kind: "peer", from: filled(content.from), server: filled(content.server), work_kind, state,
      receipt: filled(content.receipt), output: maybe(content.output, readOutput),
    };
  }
  check(content.kind === "contribution");
  return { kind: "contribution", from: filled(content.from), output: maybe(content.output, readOutput) };
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    item: filled(row.item), title: maybe(row.title, filled), from: maybe(row.from, filled),
    server: maybe(row.server, filled), updated_at: date(row.updated_at), open: flag(row.open),
    can_open: flag(row.can_open),
  };
}

function readCompared(value: unknown, criteria: number): Compared {
  const row = fields(value);
  const found = {
    item: filled(row.item), from: filled(row.from), server: maybe(row.server, filled),
    outcomes: rows(row.outcomes, 8, filled), output: maybe(row.output, readOutput), gap: maybe(row.gap, gap),
  };
  check(found.gap === null ? found.outcomes.length === criteria : found.outcomes.length === 0 && found.output === null);
  return found;
}

function unique(list: { item: string }[]) {
  check(new Set(list.map(row => row.item)).size === list.length);
}

/** `undefined` means unreadable. This never throws. */
export function readResultDecision(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "protected":
      case "uncertain":
      case "changed":
      case "unavailable":
      case "no_comparison":
      case "compare_unsupported":
        return { status: answer.status };
      case "missing": return { status: "missing", reason: maybe(answer.reason, gap) };
      case "conflict": return { status: "conflict", gone: flag(answer.gone) };
      case "results": {
        const list = rows(answer.rows, 20, readRow);
        unique(list);
        const { other_servers } = answer;
        check(other_servers === "included" || other_servers === "hidden" || other_servers === "not_offered");
        return {
          status: "results", valid_ms: lifetime(answer.valid_ms), partial: flag(answer.partial), other_servers,
          rows: list,
        };
      }
      case "comparison": {
        const criteria = rows(answer.criteria, 8, filled);
        const list = rows(answer.rows, 8, row => readCompared(row, criteria.length));
        check(list.length > 0);
        unique(list);
        return {
          status: "comparison", valid_ms: lifetime(answer.valid_ms), partial: flag(answer.partial), criteria,
          rows: list,
        };
      }
      case "result": return {
        status: "result", valid_ms: lifetime(answer.valid_ms), writable: flag(answer.writable),
        peer: flag(answer.peer), comparable: flag(answer.comparable),
        content: maybe(answer.content, readContent), current: maybe(answer.current, readStored),
        history: rows(answer.history, 8, readStored),
      };
      case "review": {
        const found = { decision: decision(answer.decision), note: maybe(answer.note, filled) };
        check(found.decision !== "clarification_requested" || found.note !== null);
        return {
          status: "review", valid_ms: lifetime(answer.valid_ms), review: filled(answer.review), ...found,
          peer: flag(answer.peer),
        };
      }
      case "saved":
        return {
          status: "saved", replay: flag(answer.replay), record: readStored(answer.record), peer: flag(answer.peer),
        };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

/** Only a draft. The person sends it in the chat, or does not. */
export function followUp(note: string, peer: boolean): string {
  return `Rückfrage zu ${peer ? "einem Ergebnis von einem anderen Server" : "einem deiner Ergebnisse"}:\n${note}`;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Server({ name }: { name: string | null }) {
  return name === null ? null : <> · Server <bdi>{name}</bdi></>;
}

function Sender({ from, server }: { from: string; server: string | null }) {
  return <>Beitrag von <bdi>{from}</bdi><Server name={server} /></>;
}

function name(row: Row): JSX.Element {
  if (row.title !== null) return <><bdi>{row.title}</bdi><Server name={row.server} /></>;
  if (row.from !== null) return <Sender from={row.from} server={row.server} />;
  return <>Ergebnis<Server name={row.server} /></>;
}

function Effect({ peer }: { peer: boolean }) {
  return <>
    <p>Eine Entscheidung startet, veröffentlicht und genehmigt nichts.</p>
    {peer && <PeerEffect />}
  </>;
}

function PeerEffect() {
  return <p>Die Entscheidung bleibt auf deinem Server und ändert auf dem anderen nichts. Ein angenommenes Ergebnis
    kann deine Assistenz im Chat verwenden.</p>;
}

function Entries({ label, values }: { label: string; values: string[] }) {
  return values.length === 0 ? null : <>
    <h5>{label}</h5>
    <ul>{values.map((value, index) => <li key={index} className="harw-data-block-text"><bdi>{value}</bdi></li>)}</ul>
  </>;
}

function outcome(value: string): string {
  return Object.hasOwn(checks, value) ? checks[value]! : "Nicht unterstützt";
}

function Foreign({ output }: { output: Output }) {
  return <section aria-label="Ungeprüfter Text der anderen Assistenz">
    <p><strong>Ungeprüfter Text der anderen Assistenz</strong></p>
    <Entries label="Erkenntnisse" values={output.findings} />
    <Entries label="Einschränkungen" values={output.limitations} />
    <Entries label="Offene Fragen" values={output.open_questions} />
    {output.checks.length > 0 && <>
      <h5>Eigene Einschätzung</h5>
      <ul>{output.checks.map(row => <li key={row.criterion}>
        <bdi>{row.criterion}</bdi>: {outcome(row.outcome)}
        {row.note !== null && <> · <bdi>{row.note}</bdi></>}
      </li>)}</ul>
    </>}
  </section>;
}

function Shown({ content }: { content: Content | null }) {
  if (content === null) return <p>{CONTENT_MISSING}</p>;
  if (content.kind === "cycle") return <>
    <h4>Ziel</h4>
    <p className="harw-data-block-text"><bdi>{content.objective}</bdi></p>
    <p>{content.verified_criteria === 1 ? "1 Prüfung" : `${content.verified_criteria} Prüfungen`} bestanden</p>
    <ul>{content.criteria.map(criterion => <li key={criterion}><bdi>{criterion}</bdi></li>)}</ul>
  </>;
  if (content.kind === "peer") return <>
    <h4><Sender from={content.from} server={content.server} /></h4>
    <p>{kinds[content.work_kind]} · Als fertig gemeldet</p>
    <p>Beleg des anderen Servers <code>{content.receipt}</code></p>
    {content.output === null ? <p>{CONTENT_MISSING}</p> : <Foreign output={content.output} />}
  </>;
  const { from, output } = content;
  return <>
    <h4><Sender from={from} server={null} /></h4>
    {output === null ? <p>Nur eine Datei wurde geprüft. Es gibt keinen Text.</p> : <Foreign output={output} />}
  </>;
}

/** Judges nothing and offers no decision. Each one needs its opened result. */
function Answers({ answer, wait, open }: { answer: Comparison; wait: boolean; open: (item: string) => void }) {
  const { criteria, partial, rows: list } = answer;
  return <>
    <p>Jede Antwort ist eine ungeprüfte Aussage ihrer Assistenz. Hier wird nicht entschieden, welche stimmt.</p>
    {partial && <p role="status">Es gibt weitere Antworten, oder einige waren nicht lesbar.</p>}
    {!partial && list.length === 1 && <p>Zu dieser Aufgabe gibt es noch keine andere Antwort.</p>}
    {criteria.map((criterion, index) => {
      const says = (value: string) => list.some(row => row.outcomes[index] === value);
      return <section key={criterion}>
        <h4><bdi>{criterion}</bdi>{says("met") && says("not_met") && <> · Widerspruch</>}</h4>
        <ul>{list.map(row => {
          const found = row.outcomes[index];
          return <li key={row.item}>
            <Sender from={row.from} server={row.server} />: {found === undefined ? "kein Ergebnis" : outcome(found)}
          </li>;
        })}</ul>
      </section>;
    })}
    {list.map((row, index) => <article key={row.item}>
      <h4>{index + 1} · <Sender from={row.from} server={row.server} /></h4>
      {row.gap !== null ? <p>{gaps[row.gap]}</p> : <>
        {row.output === null
          ? <p>Dieser Text ist zu lang für den Vergleich. Öffne das Ergebnis, um ihn zu lesen.</p>
          : <Foreign output={row.output} />}
        <button disabled={wait} onClick={() => open(row.item)}>Ergebnis öffnen</button>
      </>}
    </article>)}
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
  const open = (item: string) => send({ op: "open", item });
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
    const { record, replay, peer } = answer;
    const message = record.decision === "clarification_requested" && record.note !== null
      ? followUp(record.note, peer) : undefined;
    const copy = copied?.data === data ? copied : undefined;
    return <>
      <p role="status">{replay ? "Diese Entscheidung war bereits gespeichert." : "Entscheidung gespeichert."}</p>
      <Entry record={record} />
      {peer && <PeerEffect />}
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
  if (answer.status === "missing") return <>
    <p role="status">{answer.reason === null ? MISSING : gaps[answer.reason]}</p>
    {load("Neu laden")}
  </>;
  if (!("valid_ms" in answer)) return <>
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
      {row.can_open && <button disabled={wait} onClick={() => open(row.item)}>Ergebnis öffnen</button>}
    </article>)}
    {otherServers[answer.other_servers] !== null && <p>{otherServers[answer.other_servers]}</p>}
    {load("Neu laden")}
  </>;
  if (answer.status === "comparison") return <>
    <Answers answer={answer} wait={wait} open={open} />
    {load("Zur Liste")}
  </>;
  if (answer.status === "review") return <div role="group" aria-label="Entscheidung bestätigen">
    <h4>{decisions[answer.decision]}</h4>
    {answer.note === null ? <p>Keine Notiz</p> : <p className="harw-data-block-text"><bdi>{answer.note}</bdi></p>}
    <Effect peer={answer.peer} />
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
    {answer.peer && <p>Das kommt von einem anderen Server. Es ist ein ungeprüfter Hinweis, kein Nachweis.</p>}
    <Shown content={answer.content} />
    {answer.comparable && <div className="assistant-bar">
      <button disabled={wait} onClick={() => send({ op: "compare" })}>Mit den anderen Antworten vergleichen</button>
    </div>}
    <h4>{answer.current === null ? "Entscheidung offen" : "Aktuelle Entscheidung"}</h4>
    {answer.current !== null && <Entry record={answer.current} />}
    {answer.history.length > 0 && <details>
      <summary>Frühere Entscheidungen</summary>
      {answer.history.map(record => <article key={record.receipt}><Entry record={record} /></article>)}
    </details>}
    <Effect peer={answer.peer} />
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
