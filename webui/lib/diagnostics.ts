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
  provider_request_started: "Modellanfrage gesendet", provider_first_byte: "Erste Ausgabe erhalten",
  provider_stream_finished: "Modellantwort beendet",
} as const;

const milestones = ["provider_request_started", "provider_first_byte", "provider_stream_finished"] as const;

export const sessionStates = {
  idle: "Bereit", running: "Läuft", waiting_for_approval: "Wartet auf Freigabe",
  waiting_for_child: "Wartet auf Teilaufgabe", queued: "In der Warteschlange", interrupted: "Unterbrochen",
  failed: "Fehlgeschlagen", closed: "Geschlossen",
} as const;

export const owners = { server: "Läuft auf dem Server", device: "Läuft auf dem Gerät" } as const;

export const approvals = {
  command: "Befehl", patch: "Dateiänderung", tool: "Werkzeug", question: "Rückfrage",
} as const;

export const providers = { local: "Lokal", remote: "Entfernt" } as const;

export const presences = {
  reachable: "Erreichbar", starting: "Wird gestartet", suspended: "Pausiert", offline: "Offline", unknown: "Unbekannt",
} as const;

export const features = {
  snapshot: "Ereignisse", subscribe: "Abo", capture: "Erfassung", inspect: "Sitzungszustand", presence: "Erreichbarkeit",
} as const;

export type Target = {
  key: string;
  node: string;
  kind: "android" | "server";
  domain: "stream" | "chat" | "onion";
  seconds: number;
  capture: boolean;
  // Verified by the host. Missing on an older host, which is not "offline".
  presence?: keyof typeof presences | null;
  observed?: string | null;
  identity?: {
    tenant: string; issuer: string; owner: string; device: string | null;
    protocol: number; features: (keyof typeof features)[];
  } | null;
  rights?: { read: boolean; subscribe: boolean; capture: boolean; export?: boolean; action?: boolean } | null;
};

// Unknown is a certainty of its own, never zero, false or "none".
export type Observed<T> = {
  certainty: "known" | "unknown" | "partial" | "stale";
  value: T | null;
  age: string | null;
};

export type Counts = { running: number; waiting: number; done: number; failed: number };

export type SessionDetail = {
  owner: keyof typeof owners;
  observed: string;
  attached: Observed<boolean>;
  state: Observed<{ state: keyof typeof sessionStates; depth?: number }>;
  stage: Observed<keyof typeof stages>;
  // Known without a value: nothing is pending.
  approval: Observed<{ id: string; kind: keyof typeof approvals }>;
  workers: Observed<Counts>;
  jobs: Observed<Counts>;
  provider: Observed<keyof typeof providers>;
  request: Observed<typeof milestones[number]>;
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
  // The detail is missing on an older host.
  session: { id: string; age: string | null; state: string; detail?: SessionDetail | null } | null;
};

export type Diagnostics = {
  endpoints: Target[];
  truncated?: boolean;
  invitation: { code: string; seconds: number } | null;
  inspection: Inspection | null;
};

function duration(value: number, min = 1, max = 600) {
  return Number.isInteger(value) && value >= min && value <= max;
}

function counter(value: unknown): value is string {
  return typeof value === "string" && /^(?:0|[1-9]\d{0,19})$/.test(value);
}

function known(names: object, value: unknown): boolean {
  return typeof value === "string" && Object.prototype.hasOwnProperty.call(names, value);
}

function label(value: unknown): boolean {
  return typeof value === "string" && !!value && value.length <= 128;
}

function instant(value: unknown): boolean {
  return counter(value) && value !== "0" && Number(value) <= 8_640_000_000_000_000;
}

function seen(value: unknown, valid: (value: unknown) => boolean): boolean {
  const { certainty, value: known, age } = (value ?? {}) as Observed<unknown>;
  if (certainty === "unknown") return known === null && age === null;
  return ["known", "partial", "stale"].includes(certainty) && counter(age) && valid(known);
}

function counts(value: unknown): boolean {
  const { running, waiting, done, failed } = (value ?? {}) as Counts;
  return [running, waiting, done, failed].every(count => duration(count, 0, 65_535));
}

function detailed(detail: SessionDetail): boolean {
  const milestone = (value: unknown) => (milestones as readonly unknown[]).includes(value);
  return known(owners, detail.owner) && instant(detail.observed)
    && seen(detail.attached, value => typeof value === "boolean")
    && seen(detail.state, value => {
      const { state, depth } = (value ?? {}) as { state?: unknown; depth?: unknown };
      return known(sessionStates, state)
        && (state === "queued" ? duration(depth as number, 0, 4_294_967_295) : depth === undefined);
    })
    && seen(detail.stage, value => known(stages, value) && !milestone(value))
    && seen(detail.approval, value => {
      if (value === null) return true;
      const { id, kind } = (value ?? {}) as { id?: unknown; kind?: unknown };
      return label(id) && known(approvals, kind);
    })
    && seen(detail.workers, counts)
    && seen(detail.jobs, counts)
    && seen(detail.provider, value => known(providers, value))
    && seen(detail.request, milestone);
}

/** Only a reachable row accepts an operation. Any other one is a status. */
export function reachable(target: Target): boolean {
  return target.presence == null || target.presence === "reachable";
}

function verified(target: Target): boolean {
  const { presence, observed, identity, rights } = target;
  if (presence == null) return observed == null && identity == null && rights == null;
  if (!known(presences, presence) || identity == null || rights == null
    || !instant(observed)
    || ![identity.tenant, identity.issuer, identity.owner].every(label)
    || (target.kind === "android" ? !label(identity.device) : identity.device !== null)
    || !duration(identity.protocol, 1, 2)
    || !Array.isArray(identity.features) || identity.features.length > 8
    || new Set(identity.features).size !== identity.features.length
    || identity.features.some(name => !known(features, name))) return false;
  const granted = [rights.read, rights.subscribe, rights.capture, rights.export ?? false, rights.action ?? false];
  return granted.every(right => typeof right === "boolean")
    && target.capture === rights.capture
    && (presence === "reachable" ? rights.read : !granted.includes(true));
}

export function readDiagnostics(value: unknown): Diagnostics {
  const data = value as Diagnostics;
  const { endpoints, invitation, inspection } = data;
  if (!Array.isArray(endpoints) || endpoints.length > 12
    || new Set(endpoints.map(e => e.key)).size !== endpoints.length
    || endpoints.some(e => !isToken(e.key) || !duration(e.seconds) || typeof e.capture !== "boolean"
      || !["android", "server"].includes(e.kind) || !["stream", "chat", "onion"].includes(e.domain)
      || typeof e.node !== "string" || !e.node || e.node.length > 128 || !verified(e))
    || (data.truncated !== undefined && typeof data.truncated !== "boolean")
    || (invitation !== null && (typeof invitation.code !== "string" || !/^[1-9]\d{15}$/.test(invitation.code)
      || !duration(invitation.seconds, 0, 120)))) throw Error();
  if (inspection === null) return data;
  const { events, receipt, proposal, cursor, dropped, state } = inspection;
  const row = endpoints.find(e => e.key === inspection.key);
  if (!row || !reachable(row) || !Array.isArray(events) || events.length > 96
    || !counter(cursor) || !counter(dropped) || typeof inspection.gap !== "boolean"
    || typeof inspection.subscribed !== "boolean" || typeof inspection.capturing !== "boolean"
    || events.some(e => !counter(e.sequence) || !counter(e.elapsed)
      || !Object.prototype.hasOwnProperty.call(stages, e.stage))
    || (state !== null && !["busy", "unavailable", "conflict"].includes(state))
    || (proposal !== null && (!row.capture || !duration(proposal.seconds) || !isToken(proposal.review)))
    || (receipt !== null && (!row.capture || !duration(receipt.seconds, 0)
      || !["active", "expired", "stopped", "exhausted"].includes(receipt.state)))
    || (inspection.session && row.kind !== "server")
    || (inspection.session?.detail && !detailed(inspection.session.detail))) throw Error();
  return data;
}
