// Opaque handles are valid only on the current SDK visit. Decimal strings
// preserve the full cursor and event counters without JS number rounding.
import { isToken } from "./assistant";

export type Operation =
  | { op: "select" | "poll" | "status" | "capture_status" | "stop_capture" | "unsubscribe" }
  | { op: "snapshot"; reset: boolean }
  | { op: "subscribe" | "preview_capture"; seconds: number }
  | { op: "start_capture"; review: string }
  // A phone shares exactly one chat, so it takes no session.
  | { op: "inspect"; session?: string }
  // The target is the row of the phone.
  | { op: "preview_compare"; server: string; seconds: number }
  | { op: "start_compare"; review: string }
  | { op: "stop_compare" }
  | { op: "preview_bundle"; seconds: number }
  // Only the digest of the shown file is accepted.
  | { op: "export_bundle"; digest: string }
  | { op: "discard_bundle" };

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
  reducer_applied: "Daten übernommen", frame_rendered: "Bild angezeigt", ui_stalled: "Anzeige steht",
} as const;

const milestones = ["provider_request_started", "provider_first_byte", "provider_stream_finished"] as const;

const displays = ["reducer_applied", "frame_rendered", "ui_stalled"] as const;

export const findings = {
  phone: "Es hängt am Handy. Es hat Daten erhalten, zeigt sie aber nicht an.",
  connection: "Es hängt an der Verbindung. Die Übertragung zum Handy ist unterbrochen oder Schritte des Servers kommen nicht an.",
  server: "Der Server meldet seit mindestens 10 Sekunden keinen neuen Schritt.",
  waiting: "Der Server arbeitet gerade nicht an einer Antwort. Er wartet oder ist fertig.",
  moving: "Es hängt nicht. Neue Schritte kommen an und das Handy zeigt sie.",
  other_chat: "Das Handy zeigt ein anderes Gespräch als das vom Server freigegebene.",
  unknown: "Die Messwerte zeigen nicht, ob oder wo es hängt.",
} as const;

export const sourceStates = {
  waiting: "wurde nicht gestartet", reading: "", stopped: "wurde vorzeitig beendet", expired: "ist abgelaufen",
  exhausted: "hat das Limit der Freigabe erreicht", lost: "ist nicht mehr lesbar",
} as const;

export const sessionStates = {
  idle: "Bereit", running: "Läuft", waiting_for_approval: "Wartet auf Freigabe",
  waiting_for_child: "Wartet auf Teilaufgabe", queued: "In der Warteschlange", interrupted: "Unterbrochen",
  failed: "Fehlgeschlagen", closed: "Geschlossen",
} as const;

export const reasons = {
  approval: "Eine Freigabe ist offen", question: "Eine Frage ist offen", child: "Ein Hilfsagent arbeitet noch",
  queue: "Wartet in der Warteschlange", model_start: "Das Modell hat noch nicht geantwortet",
  model_output: "Das Modell sendet nichts mehr", no_progress: "Seit einiger Zeit kein neuer Schritt",
  connection: "Die Verbindung wurde unterbrochen", interrupted: "Der Lauf wurde unterbrochen",
  failed: "Der Lauf ist fehlgeschlagen", closed: "Der Chat ist geschlossen",
} as const;

export const owners = { server: "Läuft auf dem Server", device: "Läuft auf dem Gerät" } as const;

export const approvals = {
  command: "Befehl", patch: "Dateiänderung", tool: "Werkzeug", question: "Rückfrage",
} as const;

export const providers = { local: "Lokal", remote: "Entfernt" } as const;

// What the owner can do. No operation of this panel carries it out.
export const recoveries = {
  reconnect_viewer: "Öffne die Sitzung noch einmal. Es wird nichts beendet.",
  interrupt_turn: "Öffne die Sitzung am Handy oder im Terminal und stoppe die laufende Runde. Die Runde läuft danach nicht weiter.",
  cancel_job: "Öffne „Laufende und wartende Aufträge“ und beende dort den Auftrag. Du siehst zuerst eine Vorschau und bestätigst sie.",
} as const;

export const verifications = {
  recovered: "Seit dem Vorschlag geht es wieder weiter.",
  not_recovered: "Seit dem Vorschlag hat sich nichts bewegt.",
  unverified: "Ob es wieder läuft, ist nicht belegt.",
} as const;

export type Recovery = {
  action: keyof typeof recoveries;
  target: "viewer" | "turn" | "job";
  impact: "nothing_stops" | "turn_ends" | "job_ends";
  reversible: boolean;
  approval: "owner_opens_session" | "owner_stops_turn" | "work_control_review";
};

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
  // Only a phone which can be compared with a server offers "ui".
  domain: "stream" | "chat" | "onion" | "ui";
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
  // Missing on an older server, null without a known reason.
  reason?: keyof typeof reasons | null;
};

export type Bundle = {
  digest: string;
  // The exact text of the file. It is shown and saved unchanged.
  document: string;
  size: number;
  // The source keeps the reviewed content for this long.
  seconds: number;
  dropped: string;
  omitted: string;
  gap: boolean;
  exported: boolean;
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
  session: {
    id: string; age: string | null; state: string;
    // Missing on an older host.
    detail?: SessionDetail | null;
    // Missing on an older server.
    recovery?: Recovery | null;
    verification?: keyof typeof verifications | null;
  } | null;
  // Missing on an older server.
  bundle?: Bundle | null;
};

export type Comparison = {
  phone: string;
  server: string;
  running: boolean;
  seconds: number;
  proposal: string | null;
  // Missing until both sources were asked.
  finding: keyof typeof findings | null;
  same: boolean | null;
  ui: Observed<typeof displays[number]>;
  stream: Observed<keyof typeof stages>;
  work: Observed<keyof typeof stages>;
  sources: { kind: Target["kind"]; state: keyof typeof sourceStates; gap: boolean }[];
  // Signed milliseconds since the start. Without "from" the begin is unknown.
  events: {
    source: Target["kind"]; stage: keyof typeof stages;
    from: string | null; to: string; certain: boolean; round: number | null;
  }[];
};

export type Diagnostics = {
  endpoints: Target[];
  truncated?: boolean;
  invitation: { code: string; seconds: number } | null;
  inspection: Inspection | null;
  // Missing on an older server.
  compare?: Comparison | null;
};

function duration(value: number, min = 1, max = 600) {
  return Number.isInteger(value) && value >= min && value <= max;
}

function counter(value: unknown): value is string {
  return typeof value === "string" && /^(?:0|[1-9]\d{0,19})$/.test(value);
}

function signed(value: unknown): value is string {
  return typeof value === "string" && /^(?:0|-?[1-9]\d{0,18})$/.test(value);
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
  const display = (value: unknown) => (displays as readonly unknown[]).includes(value);
  return known(owners, detail.owner) && instant(detail.observed)
    && seen(detail.attached, value => typeof value === "boolean")
    && seen(detail.state, value => {
      const { state, depth } = (value ?? {}) as { state?: unknown; depth?: unknown };
      return known(sessionStates, state)
        && (state === "queued" ? duration(depth as number, 0, 4_294_967_295) : depth === undefined);
    })
    && seen(detail.stage, value => known(stages, value) && !milestone(value) && !display(value))
    && seen(detail.approval, value => {
      if (value === null) return true;
      const { id, kind } = (value ?? {}) as { id?: unknown; kind?: unknown };
      return label(id) && known(approvals, kind);
    })
    && seen(detail.workers, counts)
    && seen(detail.jobs, counts)
    && seen(detail.provider, value => known(providers, value))
    && seen(detail.request, milestone)
    && (detail.reason == null || known(reasons, detail.reason));
}

const effects = {
  reconnect_viewer: ["viewer", "nothing_stops", "owner_opens_session"],
  interrupt_turn: ["turn", "turn_ends", "owner_stops_turn"],
  cancel_job: ["job", "job_ends", "work_control_review"],
} as const;

function helped({ detail, recovery, verification }: NonNullable<Inspection["session"]>): boolean {
  if (recovery == null && verification == null) return true;
  if (!detail || (verification != null && !known(verifications, verification))) return false;
  if (recovery == null) return true;
  if (!known(recoveries, recovery.action) || typeof recovery.reversible !== "boolean") return false;
  const [target, impact, approval] = effects[recovery.action];
  return recovery.target === target && recovery.impact === impact && recovery.approval === approval;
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

/** Whether the state of a session can be read. A phone must offer it. */
export function inspectable(target: Target): boolean {
  return target.kind === "server" || !!target.identity?.features.includes("inspect");
}

/** Whether a phone or a server can take part in a comparison. */
export function comparable(target: Target, kind: Target["kind"]): boolean {
  return target.kind === kind && target.capture && target.presence === "reachable"
    && (kind === "server" || target.domain === "ui");
}

function compared(value: Comparison, endpoints: Target[]): boolean {
  const display = (stage: unknown) => (displays as readonly unknown[]).includes(stage);
  const step = (stage: unknown) => known(stages, stage) && !display(stage);
  const source = (kind: unknown) => kind === "android" || kind === "server";
  const { sources, events, proposal, finding, running } = value;
  return isToken(value.phone) && isToken(value.server) && value.phone !== value.server
    && typeof running === "boolean" && duration(value.seconds)
    // A row may vanish later. An open review needs both.
    && (proposal === null || (isToken(proposal) && !running && finding === null
      && [value.phone, value.server].every(key => endpoints.some(e => e.key === key && reachable(e)))))
    && (finding === null ? !running : known(findings, finding))
    && (value.same === null || typeof value.same === "boolean")
    && seen(value.ui, display) && seen(value.stream, step) && seen(value.work, step)
    && Array.isArray(sources) && sources.length <= 2
    && sources.every(e => source(e.kind) && known(sourceStates, e.state) && typeof e.gap === "boolean")
    && Array.isArray(events) && events.length <= 512
    && events.every(e => source(e.source) && known(stages, e.stage)
      && (e.from === null || signed(e.from)) && signed(e.to) && typeof e.certain === "boolean"
      && (e.round === null || duration(e.round, 1, 65_535)));
}

function reviewed(bundle: Bundle, row: Target): boolean {
  const { digest, document, size, seconds, dropped, omitted, gap, exported } = bundle;
  return row.rights?.export === true
    && typeof digest === "string" && /^[a-f0-9]{64}$/.test(digest)
    && typeof document === "string" && !!document && document.length <= 32 * 1024
    && duration(size, 1, 32 * 1024) && new TextEncoder().encode(document).length === size
    && duration(seconds) && counter(dropped) && counter(omitted)
    && typeof gap === "boolean" && typeof exported === "boolean";
}

export function readDiagnostics(value: unknown): Diagnostics {
  const data = value as Diagnostics;
  const { endpoints, invitation, inspection } = data;
  if (!Array.isArray(endpoints) || endpoints.length > 12
    || new Set(endpoints.map(e => e.key)).size !== endpoints.length
    || endpoints.some(e => !isToken(e.key) || !duration(e.seconds) || typeof e.capture !== "boolean"
      || !["android", "server"].includes(e.kind) || !["stream", "chat", "onion", "ui"].includes(e.domain)
      || typeof e.node !== "string" || !e.node || e.node.length > 128 || !verified(e))
    || (data.truncated !== undefined && typeof data.truncated !== "boolean")
    || (invitation !== null && (typeof invitation.code !== "string" || !/^[1-9]\d{15}$/.test(invitation.code)
      || !duration(invitation.seconds, 0, 120)))
    || (data.compare != null && !compared(data.compare, endpoints))) throw Error();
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
    || (inspection.bundle != null && !reviewed(inspection.bundle, row))
    || (inspection.session && !inspectable(row))
    || (inspection.session?.detail && !detailed(inspection.session.detail))
    || (inspection.session && !helped(inspection.session))) throw Error();
  return data;
}
