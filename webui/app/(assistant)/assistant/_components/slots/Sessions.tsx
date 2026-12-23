import { useEffect, useMemo, useRef, useState, type JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";
import { assistantInstruction, instructionLabel } from "@/lib/assistantInstruction";
import type { Slot, SlotProps } from "./slot";

// Other chats of the owner. Names, IDs and messages are foreign text and only
// ever rendered as text. `item` and `review` are opaque handles of the bridge.
// A change is sent once. Without an answer it is neither repeated nor offered
// again. Nothing here answers an approval.

type Operation = "steer" | "cancel";
type Rights = {
  observe: boolean; history: boolean; follow: boolean; notices: boolean; steer: boolean; cancel: boolean;
};
type Named = { name: string | null; id: string | null };
type Row = Named & { item: string; state: string | null; updated_at: string | null };
type Waiting = Named & { item: string | null; requested_at: string };
type Line =
  | { kind: "state"; sequence: string; at: string; state: string }
  | { kind: "message"; sequence: string; at: string | null; role: string; text: string; truncated: boolean };
type Chats = { status: "chats"; valid_ms: number; rows: Row[]; more: boolean; listed: boolean; every: boolean };
type Chat = Named & {
  status: "chat"; valid_ms: number; mode: "open" | "page" | "follow"; item: string; state: string | null;
  updated_at: string | null; created_at: string | null;
  can_steer: boolean; can_cancel: boolean; can_history: boolean; can_follow: boolean;
  messages: Line[] | null; older: boolean; ended: boolean; conflict: boolean;
};
type Notices = { status: "notices"; valid_ms: number; rows: Waiting[]; more: boolean };
type Review = Named & {
  status: "review"; valid_ms: number; item: string; review: string; operation: Operation; text: string | null;
};
type Receipt = Named & {
  status: "receipt"; item: string; operation: Operation; outcome: string; recorded_at: string; checkable: boolean;
};
type Plain = "busy" | "changed" | "gone" | "refused" | "unavailable";
type Single = "not_taken" | "uncertain" | "review_ended";
type Answer = { rights: Rights | null } & (
  | { status: "rights" }
  | Chats
  | Chat
  | Notices
  | Review
  | Receipt
  | { status: Single; item: string }
  | { status: Plain }
);

const TEXT_BYTES = 4096;
const LINES = 100;
/** Growing pauses while a change is only requested. Later the person asks. */
const delays = [2_000, 4_000, 8_000, 15_000, 30_000];
/** Pauses before each read while a chat is followed. */
const pauses = [0, 2_000, 3_000, 5_000, 8_000, 10_000, 15_000, 15_000, 15_000, 15_000];
/** The rights are asked at most this often without an answer. */
const ATTEMPTS = 3;
const PATIENCE = 20_000;

const operations: Record<Operation, string> = {
  steer: "Anweisung geben", cancel: "Laufende Antwort stoppen",
};
const confirms: Record<Operation, string> = {
  steer: "Diese Anweisung jetzt senden", cancel: "Diese Antwort jetzt stoppen",
};
const effects: Record<Operation, string> = {
  steer: "Die Anweisung erscheint im Chat und läuft mit den Rechten dieses Chats. Sie beantwortet keine Freigabe.",
  cancel: "Nur die laufende Antwort endet. Wartende Nachrichten bleiben, und keine Freigabe wird beantwortet.",
};
const requests: Record<Operation, string> = {
  steer: "Anweisung angefordert. Noch ist nicht bestätigt, dass der Chat sie hat.",
  cancel: "Stopp angefordert. Noch ist nicht bestätigt, dass der Chat angehalten hat.",
};
const unknown = "Der Ausgang ist unbekannt. Es wird nichts erneut gesendet. Sieh im Chat nach.";
const outcomes: Record<string, string> = {
  accepted: "Die Anweisung ist in der Warteschlange des Chats. Das zeigt nicht, dass sie befolgt wurde.",
  ended: "Gestoppt. Die laufende Antwort ist beendet. Wartende Nachrichten bleiben.",
  already_ended: "Es lief nichts mehr. Es wurde nichts gestoppt.",
  outcome_unknown: unknown,
};
const statuses: Record<Plain | Single, string> = {
  busy: "Der Host ist noch beschäftigt. Es wurde nichts geändert. Versuche es gleich erneut.",
  changed: "Die Ansicht ist nicht mehr aktuell. Es wurde nichts geändert.",
  gone: "Dieser Chat ist hier nicht mehr sichtbar, oder er steht weiter unten in der Liste.",
  refused: "Dafür hat dieses Gerät keine Freigabe. Es wurde nichts geändert.",
  unavailable: "Andere Chats sind von diesem Gerät gerade nicht erreichbar.",
  not_taken: "Der Chat kann das gerade nicht annehmen. Es wurde nichts geändert.",
  uncertain: unknown,
  review_ended: "Diese Prüfung ist abgelaufen. Es wurde nichts gesendet.",
};
const states: Record<string, string> = {
  idle: "Im Leerlauf", running: "Läuft", waiting_for_approval: "Wartet auf eine Freigabe",
  waiting_for_child: "Wartet auf einen anderen Agenten", queued: "In der Warteschlange",
  interrupted: "Unterbrochen", failed: "Fehlgeschlagen", closed: "Geschlossen", unknown: "Zustand unbekannt",
};
const roles: Record<string, string> = { user: "Du", assistant: "Agent" };
const approvalOnlyThere =
  "Dieser Chat wartet auf eine Freigabe. Beantworten lässt sie sich nur im Chat selbst.";

// An unknown word of a newer host is never shown as a known one.
function word(names: Record<string, string>, value: string): string {
  return Object.hasOwn(names, value) ? names[value]! : "Nicht unterstützt";
}
// A state that was not reported is neither idle nor closed.
function stateName(state: string | null): string {
  return word(states, state ?? "unknown");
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
function text(value: unknown): string {
  check(typeof value === "string" && value !== "");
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
// The host sends a number as text, because JavaScript would round it.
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
  check(value === "steer" || value === "cancel");
  return value;
}

function readRights(value: unknown): Rights {
  const rights = fields(value);
  return {
    observe: flag(rights.observe), history: flag(rights.history), follow: flag(rights.follow),
    notices: flag(rights.notices), steer: flag(rights.steer), cancel: flag(rights.cancel),
  };
}

// The bridge sends the ID exactly for a chat without a name.
function readNamed(value: Fields): Named {
  const found = { name: maybe(value.name, filled), id: maybe(value.id, filled) };
  check((found.name === null) !== (found.id === null));
  return found;
}

function readRow(value: unknown): Row {
  const row = fields(value);
  return {
    ...readNamed(row), item: filled(row.item), state: maybe(row.state, filled), updated_at: maybe(row.updated_at, date),
  };
}

function readWaiting(value: unknown): Waiting {
  const row = fields(value);
  return { ...readNamed(row), item: maybe(row.item, filled), requested_at: date(row.requested_at) };
}

function readLine(value: unknown): Line {
  const line = fields(value);
  if (line.kind === "state") {
    return { kind: "state", sequence: digits(line.sequence), at: date(line.at), state: filled(line.state) };
  }
  check(line.kind === "message");
  return {
    kind: "message", sequence: digits(line.sequence), at: maybe(line.at, date), role: filled(line.role),
    text: text(line.text), truncated: flag(line.truncated),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readSessions(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    const rights = maybe(answer.rights, readRights);
    switch (answer.status) {
      case "rights":
      case "busy":
      case "changed":
      case "gone":
      case "refused":
      case "unavailable":
        return { status: answer.status, rights };
      case "not_taken":
      case "uncertain":
      case "review_ended":
        return { status: answer.status, rights, item: filled(answer.item) };
      case "chats": {
        // Without the list the scopes of five rights name up to 32 chats each.
        const list = rows(answer.rows, 160, readRow);
        check(new Set(list.map(row => row.item)).size === list.length);
        return {
          status: "chats", rights, valid_ms: lifetime(answer.valid_ms), rows: list, more: flag(answer.more),
          listed: flag(answer.listed), every: flag(answer.every),
        };
      }
      case "chat": {
        const { mode } = answer;
        check(mode === "open" || mode === "page" || mode === "follow");
        return {
          status: "chat", rights, valid_ms: lifetime(answer.valid_ms), mode, ...readNamed(answer),
          item: filled(answer.item), state: maybe(answer.state, filled),
          updated_at: maybe(answer.updated_at, date), created_at: maybe(answer.created_at, date),
          can_steer: flag(answer.can_steer), can_cancel: flag(answer.can_cancel),
          can_history: flag(answer.can_history), can_follow: flag(answer.can_follow),
          messages: maybe(answer.messages, value => rows(value, 8, readLine)),
          older: flag(answer.older), ended: flag(answer.ended), conflict: flag(answer.conflict),
        };
      }
      case "notices": return {
        status: "notices", rights, valid_ms: lifetime(answer.valid_ms), rows: rows(answer.rows, 20, readWaiting),
        more: flag(answer.more),
      };
      case "review": {
        const found = { operation: operation(answer.operation), text: maybe(answer.text, filled) };
        // The person confirms only what is shown in full.
        check((found.operation === "steer") === (found.text !== null));
        return {
          status: "review", rights, valid_ms: lifetime(answer.valid_ms), ...readNamed(answer),
          item: filled(answer.item), review: filled(answer.review), ...found,
        };
      }
      case "receipt": return {
        status: "receipt", rights, ...readNamed(answer), item: filled(answer.item),
        operation: operation(answer.operation), outcome: filled(answer.outcome),
        recorded_at: date(answer.recorded_at), checkable: flag(answer.checkable),
      };
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

function useAnswer(state: SlotProps["state"]): { data: unknown; answer: Answer | undefined } {
  const data = state.domains?.sessions;
  const answer = useMemo(() => readSessions(data), [data]);
  return { data, answer };
}

function send(run: SlotProps["run"], step: Record<string, unknown>) {
  void run({ action: "domain", domain: "sessions", operation: step });
}

/** Whether the host has recorded a change that can still be checked. */
function checkable(answer: Answer | undefined): boolean {
  return answer?.status === "receipt" && answer.outcome === "requested" && answer.checkable;
}

// Always mounted and never visible. It asks for the rights and follows a
// requested change with a few growing pauses. It only reads.
function Follow({ session, state, busy, run }: SlotProps): JSX.Element | null {
  const { data, answer } = useAnswer(state);
  const attempts = useRef(0);
  const checks = useRef(0);
  const { domains } = session as SlotProps["session"] & { domains?: unknown };
  // Every read of this kind closes these views, here and in the bridge.
  const wait = busy || !!(state.notebook || state.management || state.setup || state.incidents);
  const reviewing = !!(state.settings || state.lifecycle || state.cycle);
  // These functions read at first. A read at the same time would be lost.
  const [patient, setPatient] = useState(true);
  useEffect(() => {
    const timer = window.setTimeout(() => setPatient(false), PATIENCE);
    return () => window.clearTimeout(timer);
  }, []);
  const first = patient && Array.isArray(domains) && ["work_list", "work_control"]
    .some(name => domains.includes(name) && state.domains?.[name] === undefined);
  const known = !!answer?.rights;
  const { pending } = session;
  useEffect(() => {
    if (known) attempts.current = 0;
    if (known || attempts.current >= ATTEMPTS || wait || first || reviewing || pending) return;
    const timer = window.setTimeout(() => {
      attempts.current += 1;
      send(run, { op: "rights" });
    }, attempts.current === 0 ? 0 : 3_000);
    return () => window.clearTimeout(timer);
  }, [known, wait, first, reviewing, pending, data, run]);
  const open = checkable(answer);
  useEffect(() => {
    if (!open) {
      checks.current = 0;
      return;
    }
    const delay = delays[checks.current];
    if (wait || delay === undefined) return;
    const timer = window.setTimeout(() => {
      checks.current += 1;
      send(run, { op: "check" });
    }, delay);
    return () => window.clearTimeout(timer);
  }, [open, wait, data, run]);
  return null;
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Name({ chat }: { chat: Named }) {
  return chat.name !== null ? <bdi>{chat.name}</bdi> : <>Chat ohne Namen · <bdi>{chat.id}</bdi></>;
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

type Common = { wait: boolean; run: SlotProps["run"] };

function Show({ item, wait, run }: Common & { item: string }) {
  return <button disabled={wait} onClick={() => send(run, { op: "open", item })}>Chat anzeigen</button>;
}

function List({ chats, wait, run }: Common & { chats: Chats }) {
  return <>
    {chats.listed && chats.rows.length === 0 && <p>Keine Chats</p>}
    {!chats.listed && chats.rows.length > 0 && <p>Name und Zustand sind für dieses Gerät nicht freigegeben.</p>}
    {chats.every && <p>Dieses Gerät darf jeden Chat öffnen, aber die Liste nicht sehen. Öffne einen Chat mit seiner ID
      über die Befehlszeile.</p>}
    {chats.rows.map(row => <article key={row.item}>
      <h4><Name chat={row} /></h4>
      {chats.listed && <p>{stateName(row.state)}{row.updated_at !== null
        && <> · Letzte Änderung <Time value={row.updated_at} /></>}</p>}
      <Show item={row.item} wait={wait} run={run} />
    </article>)}
    {chats.more && <div className="assistant-bar">
      <button disabled={wait} onClick={() => send(run, { op: "list", more: true })}>Nächste Seite</button>
    </div>}
  </>;
}

/** Which chats wait. Nothing here answers an approval. */
function Approvals({ notices, wait, run }: Common & { notices: Notices }) {
  return <>
    {notices.rows.length === 0 ? <p>Kein Chat wartet auf eine Freigabe.</p> : <p>{approvalOnlyThere}</p>}
    {notices.rows.map((row, index) => <article key={index}>
      <h4><Name chat={row} /></h4>
      <p>Wartet seit <Time value={row.requested_at} /></p>
      {row.item !== null && <Show item={row.item} wait={wait} run={run} />}
    </article>)}
    {notices.more && <div className="assistant-bar">
      <button disabled={wait} onClick={() => send(run, { op: "notices", more: true })}>Nächste Seite</button>
    </div>}
  </>;
}

function Entry({ line }: { line: Line }) {
  if (line.kind === "state") return <p>{stateName(line.state)} · <Time value={line.at} /></p>;
  const instruction = line.role === "user" ? assistantInstruction(line.text) : undefined;
  return <article>
    <p>{instruction === undefined ? word(roles, line.role) : instructionLabel} · {line.at === null
      ? "Zeit unbekannt" : <Time value={line.at} />}{line.truncated && " · Gekürzt"}</p>
    <DataBlock value={instruction ?? line.text} />
  </article>;
}

/** One chat with the messages read so far. After an older page newer messages
 *  are missing on display, so following cannot simply continue there. */
type View = { chat: Chat; lines: Line[]; older: boolean };

function merge(view: View | undefined, chat: Chat, older: boolean): View {
  const lines = chat.messages ?? [];
  if (chat.mode !== "follow" || view?.chat.item !== chat.item) {
    return { chat, lines, older: chat.mode === "page" && older };
  }
  const seen = new Set(view.lines.map(line => line.sequence));
  return {
    chat, lines: [...view.lines, ...lines.filter(line => !seen.has(line.sequence))].slice(-LINES), older: view.older,
  };
}

function Opened({ view, draft, onDraft, expired, following, onFollow, onPage, wait, run }: Common & {
  view: View; draft: string; onDraft: (text: string) => void; expired: boolean;
  following: boolean; onFollow: (on: boolean) => void; onPage: (older: boolean) => void;
}) {
  const { chat, lines } = view;
  const size = new TextEncoder().encode(draft).length;
  return <>
    <h4><Name chat={chat} /></h4>
    {chat.conflict && <p role="status">Es wurde nichts geändert. Der Chat ist nicht mehr wie angezeigt.</p>}
    <p>{stateName(chat.state)}{chat.updated_at !== null && <> · Letzte Änderung <Time value={chat.updated_at} /></>}
      {chat.created_at !== null && <> · Angelegt <Time value={chat.created_at} /></>}</p>
    {chat.state === "waiting_for_approval" && <p role="status">{approvalOnlyThere}</p>}
    {chat.ended && <p role="status">Dieser Chat ist beendet.</p>}
    {expired && !following && <p role="status">Dieser Stand ist nicht mehr aktuell.</p>}
    {chat.can_history && chat.messages === null
      && <p role="status">Die Nachrichten lassen sich gerade nicht lesen.</p>}
    {chat.can_history && chat.messages !== null && lines.length === 0 && <p>Keine Nachrichten</p>}
    {lines.map(line => <Entry key={line.sequence} line={line} />)}
    <div className="assistant-bar">
      {chat.can_history && chat.older && <button disabled={wait} onClick={() => onPage(true)}>Ältere Nachrichten</button>}
      {chat.can_history && <button disabled={wait} onClick={() => onPage(false)}>Neueste Nachrichten</button>}
      {chat.can_follow && !chat.ended && (following
        ? <button onClick={() => onFollow(false)}>Anhalten</button>
        : <button disabled={wait} onClick={() => onFollow(true)}>Mitverfolgen</button>)}
      <button disabled={wait} onClick={() => send(run, { op: "open", item: chat.item })}>Neu laden</button>
    </div>
    {following && <p role="status">Dieser Chat wird mitverfolgt. „Anhalten“ beendet nur das Mitverfolgen.</p>}
    {chat.can_cancel && <div className="assistant-bar">
      <button disabled={wait} onClick={() => send(run, { op: "preview", operation: "cancel", text: null })}>
        {operations.cancel}</button>
    </div>}
    {chat.can_steer && <>
      <label>Anweisung
        <textarea rows={4} value={draft} disabled={wait && !following} onChange={event => onDraft(event.target.value)} />
      </label>
      {size > TEXT_BYTES && <p role="status">Der Text ist zu lang: {size} von {TEXT_BYTES} Bytes.</p>}
      <button disabled={wait || draft.trim() === "" || size > TEXT_BYTES}
        onClick={() => send(run, { op: "preview", operation: "steer", text: draft })}>Prüfen</button>
    </>}
  </>;
}

function Confirm({ review, expired, wait, run }: Common & { review: Review; expired: boolean }) {
  // A confirmation leaves this page once, even if its answer never arrives.
  const [sent, setSent] = useState(false);
  const show = <div className="assistant-bar"><Show item={review.item} wait={wait} run={run} /></div>;
  if (sent) return wait ? <p role="status">Wird gesendet …</p> : <><p role="status">{unknown}</p>{show}</>;
  if (expired) return <><p role="status">{statuses.review_ended}</p>{show}</>;
  return <div role="group" aria-label="Änderung bestätigen">
    <h4>{operations[review.operation]}</h4>
    <p><Name chat={review} /></p>
    {review.text !== null && <DataBlock label="Anweisung" value={review.text} />}
    <p>{effects[review.operation]}</p>
    <button className="primary" disabled={wait} onClick={() => {
      setSent(true);
      send(run, { op: "apply", review: review.review });
    }}>{confirms[review.operation]}</button>
  </div>;
}

function Result({ receipt, wait, run }: Common & { receipt: Receipt }) {
  const requested = receipt.outcome === "requested";
  return <>
    <p role="status">{requested ? requests[receipt.operation] : word(outcomes, receipt.outcome)}</p>
    <p>{operations[receipt.operation]} · <Name chat={receipt} /> · <Time value={receipt.recorded_at} /></p>
    {requested && !receipt.checkable
      && <p>Diese Anfrage lässt sich nicht mehr prüfen. Sieh dir den Zustand des Chats an.</p>}
    <div className="assistant-bar">
      {checkable({ ...receipt, rights: null })
        && <button disabled={wait} onClick={() => send(run, { op: "check" })}>Prüfen, ob es bestätigt ist</button>}
      <Show item={receipt.item} wait={wait} run={run} />
    </div>
  </>;
}

function Sessions({ state, busy, run }: SlotProps): JSX.Element {
  const { data, answer } = useAnswer(state);
  const expired = useExpired(data, answer && "valid_ms" in answer ? answer.valid_ms : undefined);
  const [seen, setSeen] = useState<unknown>();
  const [view, setView] = useState<View>();
  // Whether the last requested page was an older one. A page from before this
  // view was opened may be one too.
  const [older, setOlder] = useState(true);
  // A typed instruction stays with its chat until it was sent.
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  // The next read while a chat is followed. Leaving this view ends it.
  const [step, setStep] = useState<number>();
  if (data !== seen) {
    setSeen(data);
    if (answer?.status === "chat") setView(merge(view, answer, older));
    else if (answer?.status === "chats" || answer?.status === "notices") setView(undefined);
    if (answer?.status !== "chat" || answer.mode === "open" || answer.ended || answer.item !== view?.chat.item) {
      setStep(undefined);
    }
    if (answer?.status === "receipt" || answer?.status === "uncertain") setDrafts({ ...drafts, [answer.item]: "" });
  }
  const pause = step === undefined ? undefined : pauses[step];
  const following = pause !== undefined;
  const behind = view?.older ?? false;
  useEffect(() => {
    if (step === undefined || pause === undefined || busy) return;
    const timer = window.setTimeout(() => {
      setStep(step + 1);
      setOlder(false);
      // New messages directly below an older page would hide a gap, so the
      // newest page replaces it first.
      send(run, behind ? { op: "history", older: false } : { op: "follow" });
    }, pause);
    return () => window.clearTimeout(timer);
  }, [step, pause, busy, behind, run]);

  const common = { wait: busy, run };
  const item = answer && "item" in answer ? answer.item : view?.chat.item;
  let current: JSX.Element | null = null;
  if (data !== undefined) {
    if (!answer) current = <p role="status">Die Antwort konnte nicht gelesen werden.</p>;
    else switch (answer.status) {
      case "rights": break;
      case "chats":
        current = expired ? <p role="status">Die Ansicht ist nicht mehr aktuell.</p> : <List chats={answer} {...common} />;
        break;
      case "notices":
        current = expired ? <p role="status">Die Ansicht ist nicht mehr aktuell.</p>
          : <Approvals notices={answer} {...common} />;
        break;
      case "chat": {
        const { item: open } = answer;
        current = view === undefined ? null : <Opened key={open} view={view} draft={drafts[open] ?? ""}
          onDraft={value => setDrafts(kept => ({ ...kept, [open]: value }))} expired={expired}
          following={following} onFollow={on => setStep(on ? 0 : undefined)} onPage={older => {
            setStep(undefined);
            setOlder(older);
            send(run, { op: "history", older });
          }} {...common} />;
        break;
      }
      case "review":
        current = <Confirm key={answer.review} review={answer} expired={expired} {...common} />;
        break;
      case "receipt": current = <Result receipt={answer} {...common} />; break;
      default: current = <>
        <p role="status">{statuses[answer.status]}</p>
        {item !== undefined && answer.status !== "gone" && answer.status !== "refused"
          && <div className="assistant-bar"><Show item={item} {...common} /></div>}
      </>;
    }
  }
  const rights = answer?.rights;
  return <>
    {current}
    <div className="assistant-bar">
      <button disabled={busy} onClick={() => send(run, { op: "list", more: false })}>Chats anzeigen</button>
      {rights?.notices && <button disabled={busy} onClick={() => send(run, { op: "notices", more: false })}>
        Offene Freigaben</button>}
    </div>
  </>;
}

/** Without any right this function shows nothing. */
function shown(state: SlotProps["state"]): boolean {
  const rights = readSessions(state.domains?.sessions)?.rights;
  return !!rights && Object.values(rights).some(Boolean);
}

export const sessions: Slot = { header: Follow, tab: { label: "Andere Chats", View: Sessions }, shown };
