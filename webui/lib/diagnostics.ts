// Opaque handles are valid only on the current SDK visit. Decimal strings
// preserve the full cursor and event counters without JS number rounding.
import { isToken } from "./assistant";

export type Operation =
  | { op: "select" | "poll" | "status" | "capture_status" | "stop_capture" | "unsubscribe" }
  | { op: "snapshot"; reset: boolean }
  | { op: "subscribe" | "preview_capture"; seconds: number }
  | { op: "start_capture"; review: string }
  | { op: "inspect"; session: string };

export const stages = {
  attached: "Angebunden", detached: "Getrennt", turn_started: "Runde begonnen",
  turn_completed: "Runde abgeschlossen", turn_aborted: "Runde abgebrochen", turn_failed: "Runde fehlgeschlagen",
  answer_progress: "Antwort läuft", reasoning_progress: "Verarbeitung läuft",
  reattach: "Erneute Anbindung", refresh: "Aktualisierung", end_of_stream: "Übertragung beendet",
  connection_error: "Verbindungsfehler", protocol_error: "Protokollfehler", revoked: "Zugriff entzogen",
  connecting: "Verbindung wird aufgebaut", connected: "Verbunden", cancelled: "Abgebrochen",
  disconnected: "Verbindung getrennt", waiting_for_approval: "Wartet auf Freigabe",
  waiting_for_child: "Wartet auf Teilaufgabe", queued: "In der Warteschlange", idle: "Bereit",
} as const;

export type Target = {
  key: string;
  node: string;
  kind: "android" | "server";
  domain: "stream" | "chat" | "onion";
  seconds: number;
  capture: boolean;
};

export type Inspection = {
  key: string;
  cursor: string;
  gap: boolean;
  dropped: string;
  events: { sequence: string; stage: keyof typeof stages; elapsed: string }[];
  subscribed: boolean;
  capturing: boolean;
  proposal: { review: string; seconds: number } | null;
  receipt: { seconds: number; state: "active" | "expired" | "stopped" | "exhausted" } | null;
  state: "busy" | "unavailable" | "conflict" | null;
  status: { age: string | null; subscriptions: number; captures: number } | null;
  session: { id: string; age: string | null; state: string } | null;
};

export type Diagnostics = {
  endpoints: Target[];
  invitation: { code: string; seconds: number } | null;
  inspection: Inspection | null;
};

function duration(value: number, min = 1, max = 600) {
  return Number.isInteger(value) && value >= min && value <= max;
}

function counter(value: unknown): value is string {
  return typeof value === "string" && /^(?:0|[1-9]\d{0,19})$/.test(value);
}

export function readDiagnostics(value: unknown): Diagnostics {
  const data = value as Diagnostics;
  const { endpoints, invitation, inspection } = data;
  if (!Array.isArray(endpoints) || endpoints.length > 12
    || new Set(endpoints.map(e => e.key)).size !== endpoints.length
    || endpoints.some(e => !isToken(e.key) || !duration(e.seconds) || typeof e.capture !== "boolean"
      || !["android", "server"].includes(e.kind) || !["stream", "chat", "onion"].includes(e.domain)
      || typeof e.node !== "string" || !e.node || e.node.length > 128)
    || (invitation !== null && (typeof invitation.code !== "string" || !/^[1-9]\d{15}$/.test(invitation.code)
      || !duration(invitation.seconds, 0, 120)))) throw Error();
  if (inspection === null) return data;
  const { events, receipt, proposal, cursor, dropped, state } = inspection;
  const row = endpoints.find(e => e.key === inspection.key);
  if (!row || !Array.isArray(events) || events.length > 96
    || !counter(cursor) || !counter(dropped) || typeof inspection.gap !== "boolean"
    || typeof inspection.subscribed !== "boolean" || typeof inspection.capturing !== "boolean"
    || events.some(e => !counter(e.sequence) || !counter(e.elapsed)
      || !Object.prototype.hasOwnProperty.call(stages, e.stage))
    || (state !== null && !["busy", "unavailable", "conflict"].includes(state))
    || (proposal !== null && (!row.capture || !duration(proposal.seconds) || !isToken(proposal.review)))
    || (receipt !== null && (!row.capture || !duration(receipt.seconds, 0)
      || !["active", "expired", "stopped", "exhausted"].includes(receipt.state)))
    || (inspection.session && row.kind !== "server")) throw Error();
  return data;
}
