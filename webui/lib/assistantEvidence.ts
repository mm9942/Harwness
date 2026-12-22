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

type Occurrence = {
  finding: string; digest: string; rule: string; sentinel: string;
  sequence: string; revision: string; expires: number;
};
type Assignment = Occurrence & { advice: keyof typeof advice; review: string | null };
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
        || (row.review !== null && (!isToken(row.review) || row.advice !== "awaiting_owner")))) throw Error();
  } else throw Error();
  return view;
}
