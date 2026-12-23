// Reine Formatierungsfunktionen für die Sicherheitszentrale (Knoten UI-05).
//
// Jede Funktion baut aus einem Fachobjekt eine Liste von Textzeilen
// (`"Feldname: Wert"`), die ausschließlich über `DataBlockList` angezeigt
// werden (siehe `_components/SecurityListPanel.tsx`). Es entsteht an keiner
// Stelle Markup — jede Zeile bleibt eine einzelne Zeichenkette, auch wenn
// `Wert` selbst wie ein Pfad oder ein HTML-Fragment aussieht (siehe
// `DataBlock.tsx`-Kopf: `value` ist ausnahmslos `string`, nie `ReactNode`).
// Diese Trennung von Formatierung (hier, reine Funktionen) und Rendering
// (dort, React) macht die Formatierung ohne DOM testbar.
import type {
  Finding,
  FreezeAction,
  FreezeOutcome,
  FreezeRecord,
  HostSample,
  SecurityEvent,
  SecurityPageInfo,
  SecurityVerdict,
} from "./types";

/** Anzeige für jedes `null`-Feld: nicht bekannt, nie `0` oder „keine“. */
const UNKNOWN = "unbekannt";

/** Baut die Anzeigezeilen für einen einzelnen Befund (`Finding<S>`). */
export function findingToLines(finding: Finding): readonly string[] {
  const lines = [
    `Regel: ${finding.ruleId}`,
    `Art: ${finding.kind ?? UNKNOWN}`,
    `Schwere: ${finding.severity}`,
    `Nachweishärte: ${finding.hardness ?? UNKNOWN}`,
    `Zustand: ${finding.state}`,
    `Beobachtet: ${finding.observedAt}`,
    `Zusammenfassung: ${finding.summary}`,
  ];
  if (finding.state === "rule-checked" || finding.state === "triaged") {
    lines.push(`Befunds-ID: ${finding.findingId}`);
  }
  if (finding.state === "triaged") {
    lines.push(`Triage-Ergebnis: ${finding.verdict}`);
  }
  return lines;
}

/** Baut die Anzeigezeilen für einen einzelnen Hostmesswert. */
export function hostSampleToLines(sample: HostSample): readonly string[] {
  return [
    `Sensor: ${sample.sensor}`,
    `Beobachtet: ${sample.observedAt}`,
    `Messgröße: ${sample.metric}`,
    `Wert: ${sample.value}`,
  ];
}

/** Baut die Anzeigezeilen für ein einzelnes Sicherheitsereignis. */
export function securityEventToLines(event: SecurityEvent): readonly string[] {
  const actor = event.actor;
  const auidText = actor !== null && actor.auid !== null ? String(actor.auid) : "unbekannt";
  const lines = [
    `Sensor: ${event.sensor}`,
    `Beobachtet: ${event.observedAt}`,
    `Akteur (uid): ${actor !== null ? String(actor.uid) : "unbekannt"}`,
    `Akteur (auid): ${auidText}`,
    `Art: ${event.kind.kind}`,
  ];
  switch (event.kind.kind) {
    case "process-exec":
      lines.push(`Pfad: ${event.kind.path}`, `Argv-Digest: ${event.kind.argvDigest}`);
      break;
    case "file-write":
      lines.push(`Pfad: ${event.kind.path}`);
      break;
    case "egress-flow":
      lines.push(`Ziel: ${event.kind.destination}`, `Port: ${event.kind.port}`);
      break;
    case "listener-opened":
      lines.push(`Port: ${event.kind.port}`);
      break;
    case "auth-event":
      lines.push(`Ausgang: ${event.kind.outcome}`);
      break;
    case "structure-drift":
      lines.push(`Schwere: ${event.kind.severity}`, `Detail: ${event.kind.detail}`);
      break;
    case "sensor-degraded":
      lines.push(`Betroffener Sensor: ${event.kind.sensor}`);
      break;
    case "sensor-state":
      lines.push(`Betroffener Sensor: ${event.kind.sensor}`, `Zustand: ${event.kind.state}`);
      break;
  }
  return lines;
}

/** Baut die Anzeigezeilen für ein einzelnes Agenten-Urteil (`SecurityVerdict`). */
export function verdictToLines(verdict: SecurityVerdict): readonly string[] {
  return [
    `Befunds-ID: ${verdict.findingId}`,
    `Gebundener Beleg (Digest): ${verdict.boundEvidenceDigest}`,
    `Einstufung: ${verdict.classification}`,
    `Schwere: ${verdict.severity}`,
    `Begründung: ${verdict.rationale}`,
    `Vorschlag: ${verdict.suggestedResponse ?? "keiner"}`,
    `Ausgestellt von: ${verdict.issuedBy ?? UNKNOWN}`,
    `Ausgestellt am: ${verdict.issuedAt}`,
  ];
}

const FREEZE_ACTIONS: Readonly<Record<FreezeAction, string>> = {
  freeze: "Einfrieren",
  thaw: "Freigabe",
  isolate_network: "Netz trennen",
  lift_isolation: "Netztrennung aufheben",
  kill_process_tree: "Prozesse beenden",
};

const FREEZE_OUTCOMES: Readonly<Record<FreezeOutcome, string>> = {
  denied: "Abgelehnt",
  observed_frozen: "Einfrieren beobachtet",
  observed_thawed: "Freigabe beobachtet",
  observed_isolated: "Netztrennung beobachtet",
  observed_isolation_lifted: "Keine Trennregeln mehr beobachtet",
  observed_processes_gone: "Keine Prozesse im Ziel beobachtet",
  recorded_execution: "Ausführung protokolliert",
  recorded_failure: "Fehlschlag protokolliert",
  no_effect: "Keine Wirkung",
  unresolved: "Ungeklärt",
  retired_unresolved: "Ungeklärt archiviert",
};

/** Baut die Anzeigezeilen für einen Eintrag des Schutzverlaufs. Rein anzeigend. */
export function freezeToLines(freeze: FreezeRecord): readonly string[] {
  return [
    `Beleg (Digest): ${freeze.recordDigest}`,
    `Aktion: ${FREEZE_ACTIONS[freeze.action]}`,
    `Ergebnis: ${FREEZE_OUTCOMES[freeze.outcome]}`,
    `Ausgestellt am: ${freeze.issuedAt}`,
  ];
}

/** Baut die Zeilen zu Quelle, Alter und Vollständigkeit einer gelesenen Seite. */
export function pageToLines(page: SecurityPageInfo): readonly string[] {
  const lines = [`Stand: ${page.observedAt}`];
  if (page.recordedAt !== null) {
    lines.push(`Aufgezeichnet: ${page.recordedAt}`);
  }
  if (page.stale === true) {
    lines.push("Veraltet");
  }
  if (!page.verified) {
    lines.push("Ungeprüfte Quelle");
  }
  if (page.truncated) {
    lines.push("Gekürzt: ältere Einträge fehlen");
  }
  lines.push(`Gesamt: ${page.total ?? UNKNOWN}`);
  return lines;
}

const WARDEN_STATES = {
  enabled: "aktiviert",
  disabled: "deaktiviert",
  unknown: UNKNOWN,
} as const;

const HEALTH_STATES = {
  readable: "lesbar",
  missing: "nicht vorhanden",
  unreadable: "nicht lesbar",
} as const;

function yesNo(value: boolean | null): string {
  return value === null ? UNKNOWN : value ? "ja" : "nein";
}

function countText(value: number | null, lowerBound: boolean): string {
  if (value === null) {
    return UNKNOWN;
  }
  return lowerBound ? `mindestens ${value}` : String(value);
}

/**
 * Baut die Zeilen des DoD-Status.
 *
 * # Arguments
 * - `page` (`SecurityPageInfo`): eine beliebige Seite; alle tragen denselben
 *   Status.
 * - `exportVerified` (`boolean | null`): ob Befunde und Sensorbericht aus dem
 *   geprüften Systemexport stammen; `null`, wenn keine Seite es belegt.
 */
export function statusToLines(
  page: SecurityPageInfo,
  exportVerified: boolean | null,
): readonly string[] {
  const { installed, warden, health, findings } = page.status;
  const windowText =
    findings.windowSecs % 3600 === 0
      ? `${findings.windowSecs / 3600} h`
      : `${findings.windowSecs} s`;
  const source = exportVerified === null ? UNKNOWN : exportVerified ? "geprüft" : "ungeprüft";
  const lines = [
    `Stand: ${page.observedAt}`,
    `Installiert: ${yesNo(installed)}`,
    `Warden: ${WARDEN_STATES[warden]}`,
    `Quelle: ${source}`,
    `Sensorbericht: ${HEALTH_STATES[health.state]}`,
    `Sensorbericht vom: ${health.writtenAt ?? UNKNOWN}`,
    `Sensorbericht veraltet: ${yesNo(health.stale)}`,
    `Sensoren gemeldet: ${countText(health.reported, health.truncated)}`,
    `Sensoren gestört: ${countText(health.degraded, health.truncated)}`,
    `Sensoren fehlend: ${countText(health.missing, health.truncated)}`,
    `Befunde im Zeitfenster (${windowText}): ${countText(findings.total, findings.lowerBound)}`,
  ];
  if (health.truncated) {
    lines.push("Sensorliste gekürzt: weitere Sensoren wurden nicht gelesen");
  }
  return lines;
}
