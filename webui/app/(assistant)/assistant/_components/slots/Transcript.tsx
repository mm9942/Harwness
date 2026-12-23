import { useEffect, useMemo, useState, type JSX } from "react";

import { recallPrefix } from "@/lib/assistantManagement";
import type { Slot, SlotProps } from "./slot";

// The encrypted copy lies on the connected device. This page only shows what
// the bridge sends and saves nothing in the browser. All texts are foreign
// and only ever rendered as text.

type Message = {
  id: string; role: "user" | "assistant"; text: string; opening: boolean;
  recorded_at: string | null; truncated: boolean;
};
export type OfflineCopy = {
  confirmed_at: string; name: string; thread_name: string | null; messages: Message[]; valid_ms: number;
};
type Status = { on: boolean; confirmed_at: string | null };

const maxMessages = 8;

type Fields = Record<string, unknown>;

function check(valid: boolean): asserts valid {
  if (!valid) throw Error();
}
function fields(value: unknown): Fields {
  check(typeof value === "object" && value !== null && !Array.isArray(value));
  return value as Fields;
}
function text(value: unknown): string {
  check(typeof value === "string" && value.length <= 16 * 1024);
  return value;
}
function filled(value: unknown): string {
  const found = text(value);
  check(found !== "");
  return found;
}
function flag(value: unknown): boolean {
  check(typeof value === "boolean");
  return value;
}
function date(value: unknown): string {
  const found = filled(value);
  check(/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?Z$/.test(found) && Number.isFinite(Date.parse(found)));
  return found;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}

function readMessage(value: unknown): Message {
  const row = fields(value);
  const { role } = row;
  check(role === "user" || role === "assistant");
  return {
    id: filled(row.id), role, text: text(row.text), opening: flag(row.opening),
    recorded_at: maybe(row.recorded_at, date), truncated: flag(row.truncated),
  };
}

/** `undefined` means that there is no readable copy. This never throws. */
export function readOfflineCopy(value: unknown): OfflineCopy | undefined {
  try {
    const copy = fields(value);
    const { messages, valid_ms } = copy;
    check(Array.isArray(messages) && messages.length <= maxMessages);
    check(typeof valid_ms === "number" && Number.isSafeInteger(valid_ms) && valid_ms > 0 && valid_ms <= 900_000);
    const rows = messages.map(readMessage);
    check(new Set(rows.map(row => row.id)).size === rows.length);
    return {
      confirmed_at: date(copy.confirmed_at), name: filled(copy.name),
      thread_name: maybe(copy.thread_name, filled), messages: rows, valid_ms,
    };
  } catch {
    return undefined;
  }
}

function readStatus(value: unknown): Status | undefined {
  try {
    const status = fields(value);
    const on = flag(status.on);
    const confirmed_at = maybe(status.confirmed_at, date);
    check(on || confirmed_at === null);
    return { on, confirmed_at };
  } catch {
    return undefined;
  }
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "medium" })}</time>;
}

/** The saved copy instead of the conversation. It offers no step at all. */
export function OfflineCopyView({ copy }: { copy: OfflineCopy }): JSX.Element {
  // A copy does not stay on the screen longer than the login it came with.
  const [ended, setEnded] = useState<OfflineCopy>();
  useEffect(() => {
    const timer = window.setTimeout(() => setEnded(copy), copy.valid_ms);
    return () => window.clearTimeout(timer);
  }, [copy]);

  if (ended === copy) return <p role="status">Die gespeicherte Kopie wird nicht mehr angezeigt.</p>;
  return <section aria-label="Offline-Kopie">
    <div role="status">
      <p><strong>Keine Verbindung zur UIA. Das ist eine gespeicherte Kopie und nicht der aktuelle Stand.
        Zuletzt bestätigt: <Time value={copy.confirmed_at} /></strong></p>
      <p>Senden und Ändern geht erst wieder mit Verbindung.</p>
    </div>
    <h2><bdi>{copy.name}</bdi></h2>
    {copy.thread_name !== null && <h3><bdi>{copy.thread_name}</bdi></h3>}
    {copy.messages.length === 0 && <p>Keine Nachrichten</p>}
    {copy.messages.map(message => <article key={message.id}>
      <p>
        <strong>{message.role === "user" ? "Du" : <bdi>{copy.name}</bdi>}</strong>
        {message.opening && " · Hat sich gemeldet"}
        {message.recorded_at !== null && <> · <Time value={message.recorded_at} /></>}
        {message.truncated && " · Gekürzt"}
      </p>
      <p style={{ whiteSpace: "pre-wrap", overflowWrap: "anywhere" }}><bdi>
        {message.role === "user" ? recallPrefix(message.text)?.text ?? message.text : message.text}
      </bdi></p>
    </article>)}
  </section>;
}

function Settings({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.transcript;
  const status = useMemo(() => readStatus(data), [data]);
  // The question belongs to exactly one answer and ends with it.
  const [asked, setAsked] = useState<{ data: unknown }>();
  const disabled = busy || session.pending;
  const send = (operation: Fields) => {
    setAsked(undefined);
    void run({ action: "domain", domain: "transcript", operation });
  };
  const load = (label: string) => <button disabled={disabled} onClick={() => send({ op: "open" })}>{label}</button>;

  if (!status) return <>
    {data !== undefined && <p role="status">Die Antwort konnte nicht gelesen werden.</p>}
    <div className="assistant-bar">{load("Status anzeigen")}</div>
  </>;
  if (!status.on && asked?.data === data) return <div role="group" aria-label="Offline-Kopie einschalten">
    <p>Offline-Kopie für diese UIA einschalten? Das verbundene Gerät speichert dann verschlüsselt die neuesten
      8 Nachrichten aus bis zu 8 Gesprächen, höchstens 7 Tage lang. Im Browser wird nichts gespeichert.</p>
    <p>Die Kopie wird gelöscht, wenn du sie ausschaltest, dich abmeldest oder der Zugriff endet.
      Wählst du eine andere UIA, werden die gespeicherten Nachrichten gelöscht.</p>
    <div className="assistant-bar">
      <button className="primary" disabled={disabled} onClick={() => send({ op: "set", on: true })}>Einschalten</button>
      <button disabled={disabled} onClick={() => setAsked(undefined)}>Abbrechen</button>
    </div>
  </div>;
  return <>
    <p role="status">{status.on ? "Die Offline-Kopie ist eingeschaltet." : "Die Offline-Kopie ist ausgeschaltet."}</p>
    {status.on && <p>{status.confirmed_at === null
      ? "Für dieses Gespräch ist noch nichts gespeichert. Lade den Verlauf neu, um die neuesten Nachrichten zu speichern."
      : <>Dieses Gespräch wurde zuletzt gespeichert: <Time value={status.confirmed_at} /></>}</p>}
    <p>Die Kopie erscheint, wenn der Server die UIA nicht erreicht. Ohne Verbindung zum Server zeigt diese Seite nichts an.</p>
    <div className="assistant-bar">
      {status.on
        ? <button disabled={disabled} onClick={() => send({ op: "set", on: false })}>Ausschalten und löschen</button>
        : <button disabled={disabled} onClick={() => setAsked({ data })}>Einschalten</button>}
      {load("Neu laden")}
    </div>
  </>;
}

export const transcript: Slot = { tab: { label: "Offline-Kopie", View: Settings } };
