import { useEffect, useMemo, useState, type JSX } from "react";

import type { Slot, SlotProps } from "./slot";

// Devices that may use the assistant. This view lists them and ends the access
// of a device. It never gives a right. Names are foreign text and only ever
// rendered as text. `next` is an opaque selector of the host.

type Row = {
  device: string; node: string; label: string | null; fingerprint: string; state: string; rights: string[];
  revision: string | null; expires_at: string | null; until_revoked: boolean; changed_at: string | null;
  current: boolean; can_revoke: boolean;
};
type List = { status: "devices"; can_manage: boolean; valid_ms: number; rows: Row[]; next: string | null };
type Answer =
  | List
  | { status: "revoked"; device: string; revision: string }
  | { status: "conflict" | "protected" | "uncertain" | "unavailable" };

const unsupported = "Nicht unterstützt";

const states: Record<string, string> = {
  missing: "Kein Zugriff", active: "Zugriff erlaubt", expired: "Abgelaufen", revoked: "Entzogen",
  stale: "Gerätebindung geändert", dormant: "Ruht, kein Owner-Gerät",
};
const rightNames: Record<string, string> = {
  discover: "UIA auswählen", read_conversation: "Verlauf lesen", send_message: "Nachrichten senden",
  configure: "Freigegebenes Modell auswählen", observe_activity: "Auftrag mit Referenz prüfen",
  delegate_tasks: "Genehmigte Aufträge delegieren", read_persona_revision: "Persona-Revision lesen",
  manage_lifecycle: "Pausieren und fortsetzen", cancel_tasks: "Aufträge abbrechen",
  steer_tasks: "Aufträge steuern", answer_approvals: "Freigaben beantworten", manage_devices: "Geräte verwalten",
};
const outcomes = {
  conflict: "Der Eintrag wurde inzwischen geändert. Lade die Liste neu.",
  protected: "Dieser Zugriff lässt sich hier nicht entziehen.",
  uncertain: "Das Ergebnis ist unbekannt. Lade die Liste neu, bevor du etwas änderst.",
  unavailable: "Der Server unterstützt diese Ansicht nicht.",
};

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

function readRow(value: unknown): Row {
  const row = fields(value);
  check(Array.isArray(row.rights) && row.rights.length <= 32);
  const found: Row = {
    device: filled(row.device), node: filled(row.node), label: maybe(row.label, filled),
    fingerprint: filled(row.fingerprint), state: filled(row.state), rights: row.rights.map(filled),
    revision: maybe(row.revision, digits), expires_at: maybe(row.expires_at, date),
    until_revoked: flag(row.until_revoked), changed_at: maybe(row.changed_at, date),
    current: flag(row.current), can_revoke: flag(row.can_revoke),
  };
  check(!(found.until_revoked && found.expires_at !== null));
  check(!found.can_revoke || (found.revision !== null && !found.current));
  return found;
}

/** `undefined` means unreadable. This never throws. */
export function readDevices(data: unknown): Answer | undefined {
  try {
    const answer = fields(data);
    switch (answer.status) {
      case "conflict":
      case "protected":
      case "uncertain":
      case "unavailable":
        return { status: answer.status };
      case "revoked":
        return { status: "revoked", device: filled(answer.device), revision: digits(answer.revision) };
      case "devices": {
        const { valid_ms, rows } = answer;
        check(typeof valid_ms === "number" && Number.isSafeInteger(valid_ms) && valid_ms >= 0 && valid_ms <= 90_000);
        check(Array.isArray(rows) && rows.length <= 16);
        const list = rows.map(readRow);
        check(new Set(list.map(row => row.device)).size === list.length);
        check(list.filter(row => row.current).length <= 1);
        const manage = flag(answer.can_manage);
        check(manage || !list.some(row => row.can_revoke));
        return {
          status: "devices", can_manage: manage, valid_ms, rows: list, next: maybe(answer.next, filled),
        };
      }
      default: return undefined;
    }
  } catch {
    return undefined;
  }
}

function Time({ value }: { value: string }) {
  return <time dateTime={value}>{new Date(value).toLocaleString("de-DE", { dateStyle: "short", timeStyle: "short" })}</time>;
}

function Facts({ row }: { row: Row }) {
  return <>
    <h4><bdi>{row.label ?? row.device}</bdi>{row.current && " · Dieses Gerät"}</h4>
    <dl className="assistant-facts">
      <div><dt>Status</dt><dd>{word(states, row.state)}</dd></div>
      {row.label !== null && <div><dt>Gerät</dt><dd><bdi>{row.device}</bdi></dd></div>}
      <div><dt>Knoten</dt><dd><bdi>{row.node}</bdi></dd></div>
      <div><dt>Schlüssel</dt><dd><code>{row.fingerprint}</code></dd></div>
      {row.rights.length > 0 && <div><dt>Rechte</dt><dd>
        {row.rights.map(right => word(rightNames, right)).join(", ")}
      </dd></div>}
      {(row.until_revoked || row.expires_at !== null) && <div><dt>Gültig bis</dt><dd>
        {row.expires_at === null ? "bis zum Widerruf" : <Time value={row.expires_at} />}
      </dd></div>}
      <div><dt>Letzte Änderung</dt><dd>
        {row.changed_at === null ? "unbekannt" : <Time value={row.changed_at} />}
      </dd></div>
    </dl>
  </>;
}

function Devices({ session, state, busy, run }: SlotProps): JSX.Element {
  const data = state.domains?.devices;
  const answer = useMemo(() => readDevices(data), [data]);
  // Both belong to exactly one answer and end with it.
  const [expired, setExpired] = useState<unknown>();
  const [reviewed, setReviewed] = useState<{ data: unknown; device: string; revision: string }>();
  useEffect(() => {
    if (answer?.status !== "devices") return;
    const timer = window.setTimeout(() => setExpired(data), answer.valid_ms);
    return () => window.clearTimeout(timer);
  }, [answer, data]);
  const wait = busy || session.pending;
  const read = (after: string | null) => {
    setReviewed(undefined);
    void run({ action: "domain", domain: "devices", operation: { op: "page", after } });
  };
  const load = (label: string) => <div className="assistant-bar">
    <button disabled={wait} onClick={() => read(null)}>{label}</button>
  </div>;

  if (data === undefined) return load("Geräte anzeigen");
  if (!answer) return <><p role="status">Die Antwort konnte nicht gelesen werden.</p>{load("Neu laden")}</>;
  if (answer.status === "revoked") return <>
    <p role="status">Der Zugriff von <bdi>{answer.device}</bdi> wurde entzogen.</p>
    {load("Neu laden")}
  </>;
  if (answer.status !== "devices") return <>
    <p role="status">{outcomes[answer.status]}</p>
    {load("Neu laden")}
  </>;
  if (data === expired) return <><p role="status">Die Liste ist nicht mehr aktuell.</p>{load("Neu laden")}</>;
  return <>
    <p>Neuen Zugriff gibst du getrennt frei.
      {!answer.can_manage && " Dieses Gerät darf Zugriffe nur ansehen."}</p>
    {answer.rows.length === 0 && <p>Keine Geräte</p>}
    {answer.rows.map(row => {
      const { device, revision } = row;
      const review = reviewed?.data === data && reviewed.device === device && reviewed.revision === revision
        ? reviewed : undefined;
      return <article key={device}>
        <Facts row={row} />
        {row.can_revoke && revision !== null && (review ? <div role="group" aria-label="Zugriff entziehen">
          <p>Zugriff von <bdi>{row.label ?? device}</bdi> auf <bdi>{row.node}</bdi> mit
            dem Schlüssel <code>{row.fingerprint}</code> entziehen? Das Gerät kann die UIA danach nicht mehr nutzen.</p>
          <div className="assistant-bar">
            <button className="primary" disabled={wait} onClick={() => {
              setReviewed(undefined);
              void run({
                action: "domain", domain: "devices",
                operation: { op: "revoke", device: review.device, expected: review.revision },
              });
            }}>Jetzt entziehen</button>
            <button disabled={wait} onClick={() => setReviewed(undefined)}>Abbrechen</button>
          </div>
        </div> : <button disabled={wait} onClick={() => setReviewed({ data, device, revision })}>
          Zugriff entziehen
        </button>)}
      </article>;
    })}
    <div className="assistant-bar">
      {answer.next !== null && <button disabled={wait} onClick={() => read(answer.next)}>Weitere Geräte</button>}
      <button disabled={wait} onClick={() => read(null)}>Neu laden</button>
    </div>
  </>;
}

export const devices: Slot = { section: { label: "Geräte mit Zugriff", View: Devices } };
