// Tests für die reinen Formatierungsfunktionen der Sicherheitszentrale
// (Knoten UI-05). Prüft insbesondere, dass angreiferkontrollierte Werte
// (Dateipfade, Freitext) unverändert und vollständig in den Anzeigezeilen
// landen — die eigentliche Text-vs-Markup-Sicherheit liegt bei `DataBlock`
// (siehe `SecurityListPanel.test.tsx`), diese Tests sichern nur, dass hier
// kein Feld verloren geht oder verändert wird.
import { describe, expect, it } from "vitest";

import {
  findingToLines,
  freezeToLines,
  hostSampleToLines,
  securityEventToLines,
  statusToLines,
  verdictToLines,
} from "../_lib/present";
import type {
  Finding,
  FreezeRecord,
  HostSample,
  SecurityEvent,
  SecurityPageInfo,
  SecurityVerdict,
} from "../_lib/types";

describe("findingToLines", () => {
  it("baut alle gemeinsamen Felder für einen Finding<Raw>", () => {
    const finding: Finding = {
      state: "raw",
      ruleId: "egress-flow",
      kind: "rule-triggered",
      severity: "high",
      hardness: "correlated",
      summary: "verdächtiger Egress zu 10.0.0.1:4444",
      observedAt: "1970-01-01T00:00:00Z",
    };
    const lines = findingToLines(finding);
    expect(lines).toContain("Regel: egress-flow");
    expect(lines).toContain("Zustand: raw");
    expect(lines.some((line) => line.includes("Befunds-ID"))).toBe(false);
  });

  it("ergänzt die Befunds-ID für Finding<RuleChecked>", () => {
    const finding: Finding = {
      state: "rule-checked",
      ruleId: "egress-flow",
      kind: "rule-triggered",
      severity: "high",
      hardness: "correlated",
      summary: "verdächtiger Egress",
      observedAt: "1970-01-01T00:00:00Z",
      findingId: "finding-001",
    };
    expect(findingToLines(finding)).toContain("Befunds-ID: finding-001");
  });

  it("ergänzt Befunds-ID und Triage-Ergebnis für Finding<Triaged>, auch mit HTML-artiger Zusammenfassung", () => {
    const finding: Finding = {
      state: "triaged",
      ruleId: "egress-flow",
      kind: "anomaly",
      severity: "critical",
      hardness: "inferred",
      summary: '<img src=x onerror=alert(1)>',
      observedAt: "1970-01-01T00:00:00Z",
      findingId: "finding-002",
      verdict: "confirmed",
    };
    const lines = findingToLines(finding);
    expect(lines).toContain("Befunds-ID: finding-002");
    expect(lines).toContain("Triage-Ergebnis: confirmed");
    expect(lines.some((line) => line === "Zusammenfassung: <img src=x onerror=alert(1)>")).toBe(true);
  });
});

describe("hostSampleToLines", () => {
  it("baut alle Felder eines Hostmesswerts", () => {
    const sample: HostSample = {
      sensor: "thermal-0",
      observedAt: "1970-01-01T00:00:00Z",
      metric: "temperature_celsius",
      value: 42.5,
    };
    expect(hostSampleToLines(sample)).toEqual([
      "Sensor: thermal-0",
      "Beobachtet: 1970-01-01T00:00:00Z",
      "Messgröße: temperature_celsius",
      "Wert: 42.5",
    ]);
  });
});

describe("securityEventToLines", () => {
  it("übernimmt einen angreiferkontrollierten Dateipfad unverändert bei file-write", () => {
    const event: SecurityEvent = {
      sensor: "fs-watch-0",
      observedAt: "1970-01-01T00:00:00Z",
      actor: { uid: 0, auid: 1000, cgroup: null },
      kind: { kind: "file-write", path: "../../etc/passwd" },
    };
    const lines = securityEventToLines(event);
    expect(lines).toContain("Pfad: ../../etc/passwd");
    expect(lines).toContain("Akteur (uid): 0");
    expect(lines).toContain("Akteur (auid): 1000");
  });

  it("zeigt 'unbekannt' für einen fehlenden Akteur, statt ihn zu erfinden", () => {
    const event: SecurityEvent = {
      sensor: "audit-0",
      observedAt: "1970-01-01T00:00:00Z",
      actor: null,
      kind: { kind: "sensor-degraded", sensor: "thermal-0" },
    };
    const lines = securityEventToLines(event);
    expect(lines).toContain("Akteur (uid): unbekannt");
    expect(lines).toContain("Akteur (auid): unbekannt");
    expect(lines).toContain("Betroffener Sensor: thermal-0");
  });

  it("baut Ziel und Port für egress-flow", () => {
    const event: SecurityEvent = {
      sensor: "netmon-0",
      observedAt: "1970-01-01T00:00:00Z",
      actor: null,
      kind: { kind: "egress-flow", destination: "10.0.0.1", port: 4444 },
    };
    const lines = securityEventToLines(event);
    expect(lines).toContain("Ziel: 10.0.0.1");
    expect(lines).toContain("Port: 4444");
  });
});

describe("verdictToLines", () => {
  it("baut alle Felder eines Agenten-Urteils, inklusive Freitext-Begründung", () => {
    const verdict: SecurityVerdict = {
      findingId: "finding-002",
      boundEvidenceDigest: "sha256:abc",
      classification: "confirmed",
      severity: "critical",
      rationale: "Kommandozeile deckt sich mit bekanntem Exfiltrationsmuster.",
      suggestedResponse: "contain",
      issuedBy: "family/security#0",
      issuedAt: "1970-01-01T00:00:00Z",
    };
    const lines = verdictToLines(verdict);
    expect(lines).toContain("Einstufung: confirmed");
    expect(lines).toContain("Vorschlag: contain");
    expect(lines).toContain(
      "Begründung: Kommandozeile deckt sich mit bekanntem Exfiltrationsmuster.",
    );
  });

  it("zeigt 'keiner' wenn kein Vorschlag vorliegt", () => {
    const verdict: SecurityVerdict = {
      findingId: "finding-003",
      boundEvidenceDigest: "sha256:def",
      classification: "benign",
      severity: "info",
      rationale: "Kein Handlungsbedarf.",
      suggestedResponse: null,
      issuedBy: "family/security#0",
      issuedAt: "1970-01-01T00:00:00Z",
    };
    expect(verdictToLines(verdict)).toContain("Vorschlag: keiner");
  });
});

describe("Zeilen für unbekannte Angaben", () => {
  it("zeigt 'unbekannt' für fehlende Art, Nachweishärte und Aussteller", () => {
    const lines = findingToLines({
      state: "rule-checked",
      ruleId: "egress-flow",
      kind: null,
      severity: "high",
      hardness: null,
      summary: "Egress",
      observedAt: "1970-01-01T00:00:00Z",
      findingId: "finding-001",
    });
    expect(lines).toContain("Art: unbekannt");
    expect(lines).toContain("Nachweishärte: unbekannt");
    expect(
      verdictToLines({
        findingId: "finding-001",
        boundEvidenceDigest: "abc",
        classification: "benign",
        severity: "info",
        rationale: "Kein Handlungsbedarf.",
        suggestedResponse: null,
        issuedBy: null,
        issuedAt: "1970-01-01T00:00:00Z",
      }),
    ).toContain("Ausgestellt von: unbekannt");
  });

  it("nennt Sensor und Zustand für sensor-state", () => {
    const lines = securityEventToLines({
      sensor: "exec",
      observedAt: "1970-01-01T00:00:00Z",
      actor: null,
      kind: { kind: "sensor-state", sensor: "exec", state: "bound" },
    });
    expect(lines).toContain("Betroffener Sensor: exec");
    expect(lines).toContain("Zustand: bound");
  });
});

describe("freezeToLines", () => {
  const freeze: FreezeRecord = {
    recordDigest: "abc",
    issuedAt: "1970-01-01T00:00:00Z",
    action: "freeze",
    outcome: "observed_frozen",
  };

  it("baut alle Felder eines Eintrags des Schutzverlaufs", () => {
    expect(freezeToLines(freeze)).toEqual([
      "Beleg (Digest): abc",
      "Aktion: Einfrieren",
      "Ergebnis: Einfrieren beobachtet",
      "Ausgestellt am: 1970-01-01T00:00:00Z",
    ]);
  });

  it.each([
    ["denied", "Abgelehnt"],
    ["observed_thawed", "Freigabe beobachtet"],
    ["recorded_execution", "Ausführung protokolliert"],
    ["recorded_failure", "Fehlschlag protokolliert"],
    ["no_effect", "Keine Wirkung"],
    ["unresolved", "Ungeklärt"],
    ["retired_unresolved", "Ungeklärt archiviert"],
  ] as const)("übersetzt das Ergebnis %s", (outcome, label) => {
    const lines = freezeToLines({ ...freeze, action: "thaw", outcome });
    expect(lines).toContain("Aktion: Freigabe");
    expect(lines).toContain(`Ergebnis: ${label}`);
  });

  it.each([
    ["isolate_network", "observed_isolated", "Netz trennen", "Netztrennung beobachtet"],
    ["lift_isolation", "observed_isolation_lifted", "Netztrennung aufheben", "Keine Trennregeln mehr beobachtet"],
    ["kill_process_tree", "observed_processes_gone", "Prozesse beenden", "Keine Prozesse im Ziel beobachtet"],
  ] as const)("übersetzt die Aktion %s", (action, outcome, actionLabel, outcomeLabel) => {
    const lines = freezeToLines({ ...freeze, action, outcome });
    expect(lines).toContain(`Aktion: ${actionLabel}`);
    expect(lines).toContain(`Ergebnis: ${outcomeLabel}`);
  });
});

describe("statusToLines", () => {
  const page: SecurityPageInfo = {
    observedAt: "1970-01-01T00:00:00Z",
    recordedAt: null,
    stale: null,
    verified: true,
    truncated: false,
    total: 3,
    status: {
      installed: true,
      warden: "enabled",
      health: {
        state: "readable",
        writtenAt: "1970-01-01T00:00:00Z",
        stale: false,
        reported: 4,
        degraded: 1,
        missing: 0,
        truncated: false,
      },
      findings: { windowSecs: 86400, total: 3, lowerBound: true },
    },
  };

  it("zeigt Zähler, Untergrenze und Zeitfenster", () => {
    const lines = statusToLines(page, true);
    expect(lines).toContain("Installiert: ja");
    expect(lines).toContain("Warden: aktiviert");
    expect(lines).toContain("Quelle: geprüft");
    expect(lines).toContain("Sensorbericht: lesbar");
    expect(lines).toContain("Sensoren gemeldet: 4");
    expect(lines).toContain("Sensoren gestört: 1");
    expect(lines).toContain("Sensoren fehlend: 0");
    expect(lines).toContain("Befunde im Zeitfenster (24 h): mindestens 3");
  });

  it("zeigt 'unbekannt' statt 0 für jeden fehlenden Wert", () => {
    const lines = statusToLines(
      {
        ...page,
        status: {
          installed: false,
          warden: "unknown",
          health: {
            state: "unreadable",
            writtenAt: null,
            stale: null,
            reported: null,
            degraded: null,
            missing: null,
            truncated: false,
          },
          findings: { windowSecs: 90, total: null, lowerBound: true },
        },
      },
      null,
    );
    expect(lines).toContain("Installiert: nein");
    expect(lines).toContain("Warden: unbekannt");
    expect(lines).toContain("Quelle: unbekannt");
    expect(lines).toContain("Sensorbericht: nicht lesbar");
    expect(lines).toContain("Sensorbericht veraltet: unbekannt");
    expect(lines).toContain("Sensoren gemeldet: unbekannt");
    expect(lines).toContain("Sensoren gestört: unbekannt");
    expect(lines).toContain("Sensoren fehlend: unbekannt");
    expect(lines).toContain("Befunde im Zeitfenster (90 s): unbekannt");
  });
});
