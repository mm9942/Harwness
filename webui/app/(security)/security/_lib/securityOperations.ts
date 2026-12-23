// Operationsanbindung der Sicherheitszentrale (Knoten UI-05).
//
// # Auflage
// Jeder Aufruf geht ausschließlich über `findRoute`/`callOperation` aus
// `webClient.ts` — es gibt in dieser Datei keine Funktion, die einen rohen
// Pfad-String entgegennimmt (siehe `_lib/types.ts`-Kopf und
// `webClient.ts`-Kopf für dieselbe Auflage). Die Operationen
// (`SECURITY_OPERATIONS.*`) deklariert `harw-ops/src/security.rs`; sie lesen
// nur. Kennt `WEB_ROUTES` eine davon nicht, gibt die Abruffunktion
// `{ status: "route-missing", operation }` zurück statt eine Route zu
// erfinden — das wäre der zweite Autoritätspfad, den UI-00 ausdrücklich
// verhindert (siehe Auftrag, Abschnitt „Was zu bauen ist").
//
// # Strenge Prüfung der Antwort
// Alle fünf Operationen liefern dieselbe Seitenform. [`parsePage`] und die
// Element-Parser prüfen jedes Feld, das diese Ansicht liest. Ein fehlendes
// Feld, ein falscher Typ oder ein unbekannter Wert ist ein `error` und nie
// eine leere Liste.
//
// Für das Warden-Audit gibt es überhaupt keinen erwarteten Operationsnamen:
// das Protokoll lebt ausschließlich im Prozessspeicher des Warden (siehe
// `_lib/types.ts`, `WardenAuditEvent`-Kopf) — es existiert (Stand des
// gelesenen Quelltexts) keine plausible künftige HTTP-Operation, die
// geraten werden könnte, ohne sich eine auszudenken.
import { callOperation, findRoute, type WebRouteDescriptor } from "@/lib/webClient";

import type {
  ActorInfo,
  EventKind,
  Finding,
  FreezeRecord,
  HostSample,
  SecurityEvent,
  SecurityFetchResult,
  SecurityPageInfo,
  SecurityStatus,
  SecurityVerdict,
} from "./types";

/** Operationsnamen aus `harw-ops/src/security.rs`. */
export const SECURITY_OPERATIONS = {
  findingsList: "security.findings.list",
  hostSamplesList: "security.samples.list",
  eventsList: "security.events.list",
  verdictsList: "security.verdicts.list",
  freezeList: "security.freeze.list",
} as const;

/** Mehr Einträge liefert keine der Operationen (`SAMPLE_PAGE_LIMIT`). */
const MAX_ITEMS = 200;

const PAGE_STATES = ["readable", "missing", "unreadable", "unavailable"] as const;
const SEVERITIES = ["info", "low", "medium", "high", "critical"] as const;

type JsonObject = Readonly<Record<string, unknown>>;

/** Nennt nur das Feld, nie dessen Wert. */
function invalid(field: string): Error {
  return new Error(`Ungültige Antwort: Feld "${field}"`);
}

function asObject(value: unknown, field: string): JsonObject {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw invalid(field);
  }
  return value as JsonObject;
}

function readText(source: JsonObject, field: string): string {
  const value = source[field];
  if (typeof value !== "string") {
    throw invalid(field);
  }
  return value;
}

function readFlag(source: JsonObject, field: string): boolean {
  const value = source[field];
  if (typeof value !== "boolean") {
    throw invalid(field);
  }
  return value;
}

function readNumber(source: JsonObject, field: string): number {
  const value = source[field];
  if (typeof value !== "number" || !Number.isFinite(value)) {
    throw invalid(field);
  }
  return value;
}

function readCount(source: JsonObject, field: string): number {
  const value = readNumber(source, field);
  if (!Number.isInteger(value) || value < 0) {
    throw invalid(field);
  }
  return value;
}

function readChoice<T extends string>(
  source: JsonObject,
  field: string,
  choices: readonly T[],
): T {
  const value = source[field];
  const choice = choices.find((candidate) => candidate === value);
  if (choice === undefined) {
    throw invalid(field);
  }
  return choice;
}

/** `null` ist „unbekannt“; ein fehlendes Feld dagegen ist ungültig. */
function nullable<T>(
  source: JsonObject,
  field: string,
  read: (source: JsonObject, field: string) => T,
): T | null {
  return source[field] === null ? null : read(source, field);
}

function parseStatus(value: unknown): SecurityStatus {
  const source = asObject(value, "status");
  const health = asObject(source.health, "health");
  const findings = asObject(source.findings, "findings");
  return {
    installed: readFlag(source, "installed"),
    warden: readChoice(source, "warden", ["enabled", "disabled", "unknown"]),
    health: {
      state: readChoice(health, "state", ["readable", "missing", "unreadable"]),
      writtenAt: nullable(health, "writtenAt", readText),
      stale: nullable(health, "stale", readFlag),
      reported: nullable(health, "reported", readCount),
      degraded: nullable(health, "degraded", readCount),
      missing: nullable(health, "missing", readCount),
      truncated: readFlag(health, "truncated"),
    },
    findings: {
      windowSecs: readCount(findings, "windowSecs"),
      total: nullable(findings, "total", readCount),
      lowerBound: readFlag(findings, "lowerBound"),
    },
  };
}

/** Liest die gemeinsame Seitenform; wirft bei jeder Abweichung. */
function parsePage<T>(
  text: string,
  parseItem: (item: JsonObject) => T,
): {
  readonly state: (typeof PAGE_STATES)[number];
  readonly items: readonly T[];
  readonly page: SecurityPageInfo;
} {
  const source = asObject(JSON.parse(text) as unknown, "Seite");
  const state = readChoice(source, "state", PAGE_STATES);
  const items = source.items;
  // Eine Seite ohne lesbare Quelle, die trotzdem Einträge trägt, widerspricht
  // sich selbst.
  if (
    !Array.isArray(items) ||
    items.length > MAX_ITEMS ||
    (state !== "readable" && items.length > 0)
  ) {
    throw invalid("items");
  }
  return {
    state,
    items: items.map((item: unknown) => parseItem(asObject(item, "items"))),
    page: {
      observedAt: readText(source, "observedAt"),
      recordedAt: nullable(source, "recordedAt", readText),
      stale: nullable(source, "stale", readFlag),
      verified: readFlag(source, "verified"),
      truncated: readFlag(source, "truncated"),
      total: nullable(source, "total", readCount),
      status: parseStatus(source.status),
    },
  };
}

function parseFinding(item: JsonObject): Finding {
  const common = {
    ruleId: readText(item, "ruleId"),
    kind: nullable(item, "kind", (source, field) =>
      readChoice(source, field, ["rule-triggered", "anomaly"] as const),
    ),
    severity: readChoice(item, "severity", SEVERITIES),
    hardness: nullable(item, "hardness", (source, field) =>
      readChoice(source, field, ["observed", "correlated", "inferred"] as const),
    ),
    summary: readText(item, "summary"),
    observedAt: readText(item, "observedAt"),
  };
  const state = readChoice(item, "state", ["raw", "rule-checked", "triaged"]);
  switch (state) {
    case "raw":
      return { ...common, state };
    case "rule-checked":
      return { ...common, state, findingId: readText(item, "findingId") };
    case "triaged":
      return {
        ...common,
        state,
        findingId: readText(item, "findingId"),
        verdict: readChoice(item, "verdict", ["confirmed", "false-positive", "needs-review"]),
      };
  }
}

function parseHostSample(item: JsonObject): HostSample {
  return {
    sensor: readText(item, "sensor"),
    observedAt: readText(item, "observedAt"),
    metric: readText(item, "metric"),
    value: readNumber(item, "value"),
  };
}

function parseActor(source: JsonObject, field: string): ActorInfo {
  const actor = asObject(source[field], field);
  return {
    uid: readCount(actor, "uid"),
    auid: nullable(actor, "auid", readCount),
    cgroup: nullable(actor, "cgroup", readText),
  };
}

/**
 * Anzeigetext eines Sensorzustands. Fehlende Hardware ist kein Fehler und
 * bekommt einen eigenen Satz; jeder andere Zustand bleibt, wie er ankam. Der
 * Grund ist optional: ältere Server senden ihn nicht, und ein unbekannter
 * Wert darf das Ereignis nicht verwerfen.
 */
function sensorStateText(state: string, reason: unknown): string {
  if (state !== "not_present") {
    return state;
  }
  const absent = "auf diesem Gerät nicht vorhanden";
  return reason === "virtual_machine" ? `${absent} (virtuelle Maschine)` : absent;
}

function parseEventKind(value: unknown): EventKind {
  const source = asObject(value, "kind");
  const kind = readChoice(source, "kind", [
    "process-exec",
    "file-write",
    "egress-flow",
    "listener-opened",
    "auth-event",
    "structure-drift",
    "sensor-degraded",
    "sensor-state",
  ]);
  switch (kind) {
    case "process-exec":
      return { kind, path: readText(source, "path"), argvDigest: readText(source, "argvDigest") };
    case "file-write":
      return { kind, path: readText(source, "path") };
    case "egress-flow":
      return {
        kind,
        destination: readText(source, "destination"),
        port: readCount(source, "port"),
      };
    case "listener-opened":
      return { kind, port: readCount(source, "port") };
    case "auth-event":
      return { kind, outcome: readChoice(source, "outcome", ["success", "failure"]) };
    case "structure-drift":
      return {
        kind,
        severity: readChoice(source, "severity", ["unknown", "low", "medium", "high"]),
        detail: readText(source, "detail"),
      };
    case "sensor-degraded":
      return { kind, sensor: readText(source, "sensor") };
    case "sensor-state":
      return {
        kind,
        sensor: readText(source, "sensor"),
        state: sensorStateText(readText(source, "state"), source.reason),
      };
  }
}

function parseSecurityEvent(item: JsonObject): SecurityEvent {
  return {
    sensor: readText(item, "sensor"),
    observedAt: readText(item, "observedAt"),
    actor: nullable(item, "actor", parseActor),
    kind: parseEventKind(item.kind),
  };
}

function parseVerdict(item: JsonObject): SecurityVerdict {
  return {
    findingId: readText(item, "findingId"),
    boundEvidenceDigest: readText(item, "boundEvidenceDigest"),
    classification: readChoice(item, "classification", ["benign", "suspicious", "confirmed"]),
    severity: readChoice(item, "severity", SEVERITIES),
    rationale: readText(item, "rationale"),
    suggestedResponse: nullable(item, "suggestedResponse", (source, field) =>
      readChoice(source, field, ["monitor", "escalate", "contain"]),
    ),
    issuedBy: nullable(item, "issuedBy", readText),
    issuedAt: readText(item, "issuedAt"),
  };
}

function parseFreezeRecord(item: JsonObject): FreezeRecord {
  return {
    recordDigest: readText(item, "recordDigest"),
    issuedAt: readText(item, "issuedAt"),
    action: readChoice(item, "action", [
      "freeze",
      "thaw",
      "isolate_network",
      "lift_isolation",
      "kill_process_tree",
    ]),
    outcome: readChoice(item, "outcome", [
      "denied",
      "observed_frozen",
      "observed_thawed",
      "observed_isolated",
      "observed_isolation_lifted",
      "observed_processes_gone",
      "recorded_execution",
      "recorded_failure",
      "no_effect",
      "unresolved",
      "retired_unresolved",
    ]),
  };
}

/** Sucht eine Sicherheits-Route in `WEB_ROUTES` über ihren Operationsnamen. */
function resolveRoute(operation: string): WebRouteDescriptor | undefined {
  return findRoute(operation);
}

/**
 * Ruft eine deklarierte Sicherheits-Operation auf und bildet das Ergebnis
 * auf [`SecurityFetchResult`] ab.
 *
 * # Description
 * Reine Verzweigung ohne eigene Deutung: eine fehlende Route, eine fehlende
 * oder unlesbare Quelle und eine ungültige Antwort werden nie stillschweigend
 * als „keine Befunde" behandelt (siehe `_lib/types.ts`,
 * `SecurityFetchResult`-Kopf). `callOperation` wirft bei Netzwerk- und
 * JSON-Fehlern; auch das wird hier zu `error` — kein Absturz der Ansicht.
 *
 * # Arguments
 * - `operation` (`string`): der Operationsname aus [`SECURITY_OPERATIONS`].
 * - `parseItem` (`(item: JsonObject) => T`): prüft und liest einen Eintrag;
 *   wirft bei jeder Abweichung.
 *
 * # Returns
 * Ein [`SecurityFetchResult<T>`], nie `loading` — und niemals eine erfundene
 * leere Liste.
 */
async function fetchSecurityList<T>(
  operation: string,
  parseItem: (item: JsonObject) => T,
): Promise<SecurityFetchResult<T>> {
  const route = resolveRoute(operation);
  if (route === undefined) {
    return { status: "route-missing", operation };
  }
  try {
    const result = await callOperation(route);
    if (!result.ok) {
      return { status: "error", operation, message: result.error };
    }
    const { state, items, page } = parsePage(result.text, parseItem);
    return state === "readable"
      ? { status: "ok", items, page }
      : { status: "unavailable", operation, state, page };
  } catch (error) {
    return {
      status: "error",
      operation,
      message: error instanceof Error ? error.message : "Antwort ließ sich nicht lesen",
    };
  }
}

/** Ruft die neuesten Befunde ab. */
export function fetchFindings(): Promise<SecurityFetchResult<Finding>> {
  return fetchSecurityList(SECURITY_OPERATIONS.findingsList, parseFinding);
}

/** Ruft die Zählerstände der Sensoren ab. */
export function fetchHostSamples(): Promise<SecurityFetchResult<HostSample>> {
  return fetchSecurityList(SECURITY_OPERATIONS.hostSamplesList, parseHostSample);
}

/** Ruft die Zustandswechsel der Sensoren ab. */
export function fetchSecurityEvents(): Promise<SecurityFetchResult<SecurityEvent>> {
  return fetchSecurityList(SECURITY_OPERATIONS.eventsList, parseSecurityEvent);
}

/** Ruft die neuesten Agenten-Urteile ab. */
export function fetchSecurityVerdicts(): Promise<SecurityFetchResult<SecurityVerdict>> {
  return fetchSecurityList(SECURITY_OPERATIONS.verdictsList, parseVerdict);
}

/** Ruft den aufgezeichneten Schutzverlauf ab. */
export function fetchFreezeRecords(): Promise<SecurityFetchResult<FreezeRecord>> {
  return fetchSecurityList(SECURITY_OPERATIONS.freezeList, parseFreezeRecord);
}
