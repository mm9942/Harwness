import { useEffect, useMemo, useState, type JSX } from "react";

import { isToken } from "@/lib/assistant";
import { CodeForm } from "../CodeForm";
import type { Slot, SlotProps } from "./slot";

// When and how the assistant may reach out. Less contact applies at once. More
// contact is previewed and then confirmed with a code of the enrolled device.
// Time zones are foreign text and only ever rendered as text.

const modes = ["off", "follow_ups", "personal"] as const;
type Mode = (typeof modes)[number];
type Change =
  | { kind: "mode"; mode: Mode }
  | { kind: "research"; enabled: boolean }
  | { kind: "interval"; hours: number };
type Quiet = { time_zone: string; from_minute: number; until_minute: number };
type Rules = {
  status: "rules"; valid_ms: number; writable: boolean; sharing: string; expected: string;
  mode: Mode; research: boolean; interval_hours: number;
  daily_limit: number | null; weekly_limit: number | null;
  quiet: Quiet | null; paused_until: string | null; topics: number; muted: number; next: string | null;
};
type Review = {
  status: "review"; valid_ms: number; sharing: string; expected: string; change: Change;
  review: string; review_until: string; handle: string;
};
type Answer =
  | Rules
  | Review
  | { status: "applied"; withdrawn: number | null }
  | { status: "unchanged" | "conflict" | "protected" | "uncertain" | "unavailable" };

const intervals = [24, 48, 72, 168, 720];
const modeNames: Record<Mode, string> = {
  off: "Nur auf Anfrage", follow_ups: "Freigegebene Nachfragen", personal: "Eigene Initiative",
};
const outcomes = {
  unchanged: "Das gilt bereits.",
  conflict: "Die Kontaktregeln haben sich inzwischen geändert. Lade sie neu.",
  protected: "Für dieses Gerät nicht erlaubt, oder ein Schritt fehlt. "
    + "Lege zuerst auf dem Server Ruhezeiten fest und gib dieses Gerät frei.",
  uncertain: "Das Ergebnis ist unbekannt. Lade die Regeln neu, bevor du etwas änderst.",
  unavailable: "Diese Ansicht ist auf dem Server nicht freigegeben oder wird nicht unterstützt.",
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
function hours(value: unknown): number {
  const found = count(value, 720);
  check(found >= 24);
  return found;
}
function mode(value: unknown): Mode {
  const found = modes.find(known => known === value);
  check(found !== undefined);
  return found;
}
// An unknown value arrives as null and stays unknown.
function maybe<T>(value: unknown, read: (item: unknown) => T): T | null {
  return value === null ? null : read(value);
}

function readChange(value: unknown): Change {
  const change = fields(value);
  switch (change.kind) {
    case "mode": return { kind: "mode", mode: mode(change.mode) };
    case "research": return { kind: "research", enabled: flag(change.enabled) };
    case "interval": return { kind: "interval", hours: hours(change.hours) };
    default: throw Error();
  }
}

function readQuiet(value: unknown): Quiet {
  const quiet = fields(value);
  return {
    time_zone: filled(quiet.time_zone),
    from_minute: count(quiet.from_minute, 1439), until_minute: count(quiet.until_minute, 1439),
  };
}

/** `undefined` means unreadable. This never throws. */
export function readContact(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "unchanged":
      case "conflict":
      case "protected":
      case "uncertain":
      case "unavailable":
        return { status: answer.status };
      case "applied":
        return { status: "applied", withdrawn: maybe(answer.withdrawn, value => count(value, 65_535)) };
      case "review":
        return {
          status: "review", valid_ms: count(answer.valid_ms, 90_000),
          sharing: digits(answer.sharing), expected: digits(answer.expected),
          change: readChange(answer.change), review: token(answer.review),
          review_until: date(answer.review_until), handle: token(answer.handle),
        };
      case "rules": {
        const topics = count(answer.topics, 32);
        return {
          status: "rules", valid_ms: count(answer.valid_ms, 90_000), writable: flag(answer.writable),
          sharing: digits(answer.sharing), expected: digits(answer.expected),
          mode: mode(answer.mode), research: flag(answer.research), interval_hours: hours(answer.interval_hours),
          daily_limit: maybe(answer.daily_limit, value => count(value, 255)),
          weekly_limit: maybe(answer.weekly_limit, value => count(value, 255)),
          quiet: maybe(answer.quiet, readQuiet), paused_until: maybe(answer.paused_until, date),
          topics, muted: count(answer.muted, topics), next: maybe(answer.next, filled),
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

function raises(rules: Rules, change: Change): boolean {
  switch (change.kind) {
    case "mode": return modes.indexOf(change.mode) > modes.indexOf(rules.mode);
    case "research": return change.enabled && !rules.research;
    case "interval": return change.hours < rules.interval_hours;
  }
}

/** The exact effect, shown before the confirmation. */
function effect(change: Change): string {
  switch (change.kind) {
    case "mode": return change.mode === "personal"
      ? "Der Assistent darf zu den von dir erlaubten Themen selbst ein Gespräch beginnen."
      : change.mode === "follow_ups"
        ? "Der Assistent darf zu einzeln freigegebenen Themen nachfragen."
        : "Der Assistent meldet sich nur auf Anfrage.";
    case "research": return change.enabled
      ? "Der Assistent darf eigene Recherche ohne Anfrage teilen. Er erhält dadurch keinen neuen Zugriff."
      : "Der Assistent teilt eigene Recherche nur auf Anfrage.";
    case "interval": return `Der Assistent darf sich nach ${change.hours} Stunden wieder melden.`;
  }
}

function clock(minute: number): string {
  return `${String(Math.floor(minute / 60)).padStart(2, "0")}:${String(minute % 60).padStart(2, "0")}`;
}

function Facts({ rules }: { rules: Rules }) {
  const { quiet, paused_until } = rules;
  return <dl className="assistant-facts">
    <div><dt>Kontakt</dt><dd>{modeNames[rules.mode]}</dd></div>
    <div><dt>Recherche ohne Anfrage</dt><dd>{rules.research ? "erlaubt" : "aus"}</dd></div>
    <div><dt>Mindestabstand</dt><dd>{rules.interval_hours} Stunden</dd></div>
    <div><dt>Nachrichten pro Tag</dt><dd>{rules.daily_limit ?? "nicht festgelegt"}</dd></div>
    <div><dt>Nachrichten pro Woche</dt><dd>{rules.weekly_limit ?? "nicht festgelegt"}</dd></div>
    <div><dt>Ruhezeiten</dt><dd>{quiet === null
      ? "Keine ständigen Ruhezeiten. Lege sie auf dem Server fest."
      : <>{clock(quiet.from_minute)}–{clock(quiet.until_minute)} · <bdi>{quiet.time_zone}</bdi></>}</dd></div>
    {paused_until !== null && <div><dt>Pausiert bis</dt><dd>
      <time dateTime={paused_until}>
        {new Date(paused_until).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}
      </time>
    </dd></div>}
    <div><dt>Themen</dt><dd>{rules.topics === 0
      ? "Keine. Themen erlaubst du auf dem Server."
      : `${rules.topics}, davon stummgeschaltet: ${rules.muted}`}</dd></div>
  </dl>;
}

function choices(rules: Rules): { label: string; change: Change }[] {
  return [
    ...modes.filter(value => value !== rules.mode)
      .map(value => ({ label: `Kontakt: ${modeNames[value]}`, change: { kind: "mode", mode: value } as const })),
    {
      label: rules.research ? "Recherche ohne Anfrage ausschalten" : "Recherche ohne Anfrage erlauben",
      change: { kind: "research", enabled: !rules.research },
    },
    ...intervals.filter(value => value !== rules.interval_hours)
      .map(value => ({
        label: `Mindestens ${value} Stunden warten`, change: { kind: "interval", hours: value } as const,
      })),
  ];
}

function Contact({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.contact;
  const answer = useMemo(() => readContact(data), [data]);
  // Belongs to exactly one answer and ends with it.
  const [expired, setExpired] = useState<unknown>();
  useEffect(() => {
    if (answer?.status !== "rules" && answer?.status !== "review") return;
    const timer = window.setTimeout(() => setExpired(data), answer.valid_ms);
    return () => window.clearTimeout(timer);
  }, [answer, data]);
  const wait = busy || session.pending;
  const send = (operation: Record<string, unknown>, code?: string) => {
    void run({ action: "domain", domain: "contact", operation }, code);
  };
  const read = (sharing: string | null, after: string | null) => send({ op: "inspect", sharing, after });
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={wait} onClick={() => read(null, null)}>{label}</button>
  </div>;

  if (data === undefined) return load("Kontaktregeln anzeigen");
  if (!answer) return <><p role="status">Die Antwort konnte nicht gelesen werden.</p>{load("Neu laden")}</>;
  if (answer.status === "applied") return <>
    <p role="status">Die Kontaktregeln wurden geändert.
      {answer.withdrawn !== null && ` Zurückgezogene wartende Nachrichten: ${answer.withdrawn}.`}</p>
    {load("Neu laden")}
  </>;
  if (answer.status !== "rules" && answer.status !== "review") return <>
    <p role="status">{outcomes[answer.status]}</p>
    {load("Neu laden")}
  </>;
  if (data === expired) return <>
    <p role="status">Die Ansicht ist nicht mehr aktuell.</p>
    {load("Neu laden")}
  </>;
  if (answer.status === "review") {
    const { sharing, expected, change, review, review_until, handle } = answer;
    return <div role="group" aria-label="Mehr Kontakt erlauben">
      <p>{effect(change)} Ruhezeiten und Grenzen gelten weiter.</p>
      <p>Prüfsumme <code>{handle}</code></p>
      <CodeForm review={handle} host={session.host} label="Erlauben" disabled={wait}
        onCode={code => send({ op: "apply", sharing, expected, change, review, review_until, handle }, code)} />
      <div className="assistant-bar">
        <button disabled={wait} onClick={() => read(null, null)}>Verwerfen</button>
      </div>
    </div>;
  }
  return <>
    <Facts rules={answer} />
    <p>Gewünschte Erinnerungen kommen unabhängig von diesen Regeln.
      {!answer.writable && " Dieses Gerät darf die Regeln nur ansehen."}</p>
    {answer.writable && <div className="assistant-bar">
      {choices(answer).map(({ label, change }) => <button key={label} disabled={wait} onClick={() => send({
        op: raises(answer, change) ? "preview" : "reduce",
        sharing: answer.sharing, expected: answer.expected, change,
      })}>{label}</button>)}
    </div>}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => read(answer.sharing, answer.next)}>
        Weitere Themen
      </button>}
      <button disabled={wait} onClick={() => read(null, null)}>Neu laden</button>
    </div>
  </>;
}

export const contact: Slot = { section: { label: "Kontaktregeln", View: Contact } };
