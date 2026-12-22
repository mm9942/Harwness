// Read-only views. The browser never receives an answer scope or raw ticket.
import { isToken } from "./assistant";

export const checks = {
  local_configuration_valid: "Lokale Konfiguration gültig",
  auth_file_private: "Anmeldedatei privat",
  local_storage_ready: "Lokaler Speicher bereit",
  configured_model_available: "Modell lokal konfiguriert und verfügbar",
  configured_uia_installed: "UIA installiert",
};

export const effects = {
  replaces_selection: "Bisherige Auswahl ersetzen",
  personal_context_on_next_start: "Persönlichen Kontext beim nächsten Start laden",
};

type Health = Record<keyof typeof checks, boolean> & { observed_at: string };
// A comparison for the local operator. The browser can neither approve nor apply it.
export type Proposal = Record<keyof typeof effects, boolean> & {
  definition: string; review_key: string; expires_at: string; valid_ms: number;
};
export type Setup = { status: "unavailable" } | {
  status: "ready";
  handoff: { handed_off_at: string; health: Health | null; proposal?: Proposal | null } | null;
};

export const advice = {
  monitor_only: "Weiter beobachten",
  review_coverage: "Überwachungsabdeckung prüfen",
  inspect_controls: "Schutzmaßnahmen prüfen",
  awaiting_owner: "Entscheidung des Eigentümers ausstehend",
};

export const actions = {
  freeze: "Prozesse anhalten",
  thaw: "Prozesse fortsetzen",
  isolate_network: "Netzwerk sperren",
  lift_isolation: "Netzwerk freigeben",
  kill_process_tree: "Prozesse beenden",
};

// The two operations without an own text name their action.
export const operations = {
  verify_evidence: "Belege prüfen",
  reconcile_receipt: "Originalbeleg klären",
  classification: "Mit freigegebener normaler Aktivität vergleichen",
  human_question: "Offene Frage prüfen",
  enforcement_proposal: "Schutzmaßnahme erwägen",
};

export const consequences = {
  no_target_change: "keine Änderung am Ziel",
  triage_routing_only: "nur der Weg der Prüfung ändert sich",
  pauses_processes: actions.freeze,
  resumes_processes: actions.thaw,
  blocks_network: actions.isolate_network,
  restores_network: actions.lift_isolation,
  ends_processes: actions.kill_process_tree,
};

export const reversibilities = {
  not_applicable: "nichts rückgängig zu machen",
  reversible: "umkehrbar",
  irreversible: "nicht umkehrbar",
};

export const approvals = {
  owner_review: "deine Prüfung",
  operator_answer: "eine Antwort auf die Originalfrage",
  preserved_snapshot: "Gesicherter Beleg",
  isolated_analysis: "Isolierte Auswertung",
  signed_operator_action: "eine unterschriebene Operatoraktion",
};

export const progress = {
  open: "offen",
  underway: "läuft",
  completed: "abgeschlossen, nicht bestätigt",
  verified: "bestätigt",
  failed: "fehlgeschlagen",
  uncertain: "Ausgang unklar",
};

export const uncertainties = {
  source_gap: "Lücke in der Quelle",
  sensor_unbound: "Sensor nicht bestätigt",
  coverage_incomplete: "Abdeckung unvollständig",
  indirect_basis: "nicht direkt beobachtet",
  target_unknown: "Ziel unbekannt",
  receipt_unresolved: "Beleg ungeklärt",
};

export const sources = {
  finding_record: "Befund",
  sensor_coverage: "Sensorabdeckung",
  live_containment: "Aktueller Zustand des Ziels",
  defense_receipt: "Schutzbeleg",
  triage_verdict: "Prüfergebnis",
  operator_answer: "Operatorantwort",
};

export const answers = {
  allow_current: "Erlaubt, Prüfung übersprungen",
  treat_as_low: "Als niedrig behandelt",
  treat_normally: "Normal geprüft",
};

export const preferences = {
  evidence_first: "Belege zuerst",
  summary_first: "Zusammenfassung zuerst",
  explain_impact: "Auswirkungen erklären",
  explain_uncertainty: "Unsicherheit erklären",
};

type Uncertainty = keyof typeof uncertainties;
export type Operation =
  | { kind: Exclude<keyof typeof operations, "reconcile_receipt" | "enforcement_proposal"> }
  | { kind: "reconcile_receipt" | "enforcement_proposal"; action: keyof typeof actions };
export type Candidate =
  | { state: "not_granted" | "unreadable" | "none_stored" }
  | {
      state: "stored"; operation: Operation; consequence: keyof typeof consequences;
      reversibility: keyof typeof reversibilities; approval: keyof typeof approvals;
      uncertainty?: Uncertainty[]; created_unix: number; deadline_unix: number;
      progress: keyof typeof progress; stale: boolean;
    };
export type Reference = {
  reference: { source: keyof typeof sources; digest: string; observed_unix?: number | null; incomplete: boolean };
  // Only the stored recommendation relied on it.
  stale: boolean;
};
export type Prior =
  | { state: "not_granted" | "not_comparable" }
  | {
      state: "compared"; omitted?: number; preferences?: (keyof typeof preferences)[];
      decisions?: { answer: keyof typeof answers; decided_unix: number; pinned: boolean }[];
    };
// Context for reading only. The gateway omits an empty list.
export type Detail = {
  observed_unix: number; candidate: Candidate; coverage?: Uncertainty[]; prior: Prior;
  evidence: { supporting?: Reference[]; contradicting?: Reference[]; answers_withheld: boolean };
};

type Occurrence = {
  finding: string; digest: string; rule: string; sentinel: string;
  sequence: string; revision: string; expires: number;
};
// Without `detail` the host is older, null means that it confirmed none.
type Assignment = Occurrence & { advice: keyof typeof advice; review: string | null; detail?: Detail | null };
export type Incidents =
  | { status: "unavailable" | "changed" }
  | { status: "ready"; valid_ms: number; rows: Assignment[] }
  | (Occurrence & {
      status: "original"; valid_ms: number; sensor: string; severity: string;
      asked: number; assignment_expires: number;
    });

function timestamp(value: unknown): number {
  if (typeof value !== "string" || value.length > 64 || !Number.isFinite(Date.parse(value))) throw Error();
  return Date.parse(value);
}

function validProposal(value: Proposal, start: number) {
  const until = timestamp(value.expires_at);
  // The key carries the same expiry as the proposal.
  return label(value.definition)
    && Number.isInteger(value.valid_ms) && value.valid_ms >= 0 && value.valid_ms <= 30_000
    && typeof value.review_key === "string" && /^[1-9]\d{0,11}\.[a-f0-9]{64}$/.test(value.review_key)
    && until > start && Number.parseInt(value.review_key, 10) * 1_000 === until
    && (Object.keys(effects) as (keyof typeof effects)[]).every(key => typeof value[key] === "boolean");
}

export function readSetup(data: unknown): Setup {
  const view = data as Setup;
  if (view.status === "unavailable") return { status: "unavailable" };
  if (view.status !== "ready") throw Error();
  if (view.handoff !== null) {
    const start = timestamp(view.handoff.handed_off_at);
    const health = view.handoff.health;
    if (health !== null && (timestamp(health.observed_at) < start
      || (Object.keys(checks) as (keyof typeof checks)[]).some(key => typeof health[key] !== "boolean"))) throw Error();
    // An older gateway omits the field.
    const proposal = view.handoff.proposal;
    if (proposal != null && !validProposal(proposal, start)) throw Error();
  }
  return view;
}

function id(value: unknown) {
  return typeof value === "string" && /^[a-f0-9]{8}-[a-f0-9]{4}-4[a-f0-9]{3}-[89ab][a-f0-9]{3}-[a-f0-9]{12}$/i.test(value);
}

function counter(value: unknown) {
  return typeof value === "string" && /^[1-9]\d{0,19}$/.test(value) && BigInt(value) <= 18446744073709551615n;
}

function second(value: unknown) {
  return typeof value === "number" && Number.isSafeInteger(value) && value > 0 && value <= 253402300799;
}

function label(value: unknown) {
  return typeof value === "string" && value.trim().length > 0 && value.length <= 512;
}

function valid(row: Occurrence) {
  return id(row.finding) && id(row.sentinel) && isToken(row.digest)
    && counter(row.revision) && counter(row.sequence) && label(row.rule) && second(row.expires);
}

function known(map: object, value: unknown) {
  return typeof value === "string" && Object.hasOwn(map, value);
}

function list(value: unknown, limit: number, check: (item: never) => boolean) {
  return value === undefined || (Array.isArray(value) && value.length <= limit
    && (value as never[]).every(check));
}

function reasons(value: unknown) {
  return list(value, Object.keys(uncertainties).length, item => known(uncertainties, item))
    && (value === undefined || new Set(value as unknown[]).size === (value as unknown[]).length);
}

function validReference({ reference, stale }: Reference) {
  return known(sources, reference.source) && isToken(reference.digest)
    && typeof reference.incomplete === "boolean" && typeof stale === "boolean"
    && (reference.observed_unix == null || second(reference.observed_unix));
}

function validCandidate(value: Candidate) {
  if (value.state === "not_granted" || value.state === "unreadable" || value.state === "none_stored") return true;
  if (value.state !== "stored") return false;
  const { operation } = value;
  return known(operations, operation.kind)
    && ((operation.kind !== "reconcile_receipt" && operation.kind !== "enforcement_proposal")
      || known(actions, operation.action))
    && known(consequences, value.consequence) && known(reversibilities, value.reversibility)
    && known(approvals, value.approval) && known(progress, value.progress)
    && reasons(value.uncertainty) && typeof value.stale === "boolean"
    && second(value.created_unix) && second(value.deadline_unix) && value.deadline_unix > value.created_unix;
}

function validPrior(value: Prior) {
  if (value.state === "not_granted" || value.state === "not_comparable") return true;
  return value.state === "compared"
    && (value.omitted === undefined || (Number.isSafeInteger(value.omitted) && value.omitted >= 0))
    && list(value.preferences, 4, item => known(preferences, item))
    && list(value.decisions, 8, (item: { answer: unknown; decided_unix: unknown; pinned: unknown }) =>
      known(answers, item.answer) && second(item.decided_unix) && typeof item.pinned === "boolean");
}

function validDetail(value: Detail) {
  return second(value.observed_unix) && validCandidate(value.candidate) && validPrior(value.prior)
    && reasons(value.coverage) && typeof value.evidence.answers_withheld === "boolean"
    && list(value.evidence.supporting, 16, validReference)
    && list(value.evidence.contradicting, 16, validReference);
}

export function readIncidents(data: unknown, original: boolean): Incidents {
  const view = data as Incidents;
  if (view.status === "unavailable" || view.status === "changed") return { status: view.status };
  if (!("valid_ms" in view) || !Number.isInteger(view.valid_ms) || view.valid_ms < 0 || view.valid_ms > 30_000) throw Error();
  if (view.status === "original") {
    if (!original || !valid(view) || !second(view.asked) || view.asked >= view.expires
      || !second(view.assignment_expires) || view.assignment_expires > view.expires
      || !label(view.severity) || !label(view.sensor)) throw Error();
  } else if (view.status === "ready") {
    if (original || !Array.isArray(view.rows) || view.rows.length > 16
      || new Set(view.rows.map(r => r.sentinel + "/" + r.sequence)).size !== view.rows.length
      || view.rows.some(row => !valid(row) || !Object.hasOwn(advice, row.advice)
        || (row.review !== null && (!isToken(row.review) || row.advice !== "awaiting_owner"))
        || (row.detail != null && !validDetail(row.detail)))) throw Error();
  } else throw Error();
  return view;
}
