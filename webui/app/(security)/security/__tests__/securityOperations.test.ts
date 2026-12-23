// Tests für die Operationsanbindung der Sicherheitszentrale (Knoten UI-05).
//
// Prüft zwei Auflagen: jeder Abruf geht an genau die in `WEB_ROUTES`
// deklarierte `GET`-Route, und nur eine vollständig gültige, lesbare Seite
// wird zu `ok`. Eine fehlende Route, eine Quelle ohne Daten, eine ungültige
// Antwort und ein Netzwerkfehler sind nie eine leere Liste.
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import * as webClient from "@/lib/webClient";

import {
  fetchFindings,
  fetchFreezeRecords,
  fetchHostSamples,
  fetchSecurityEvents,
  fetchSecurityVerdicts,
  SECURITY_OPERATIONS,
} from "../_lib/securityOperations";

const FINDING = {
  state: "rule-checked",
  findingId: "f-1",
  ruleId: "egress-flow",
  kind: null,
  severity: "high",
  hardness: null,
  summary: "Egress",
  observedAt: "2026-09-27T12:00:00Z",
};

const STATUS = {
  installed: true,
  warden: "unknown",
  health: {
    state: "readable",
    writtenAt: "2026-09-27T12:00:00Z",
    stale: false,
    reported: 2,
    degraded: 0,
    missing: null,
    truncated: false,
  },
  findings: { windowSecs: 86400, total: 1, lowerBound: false },
};

const PAGE = {
  observedAt: "2026-09-27T12:00:05Z",
  recordedAt: null,
  stale: null,
  verified: true,
  truncated: false,
  total: 1,
  status: STATUS,
};

function envelope(overrides: Readonly<Record<string, unknown>> = {}): Record<string, unknown> {
  return { state: "readable", items: [FINDING], ...PAGE, ...overrides };
}

const OPERATIONS = [
  {
    name: SECURITY_OPERATIONS.findingsList,
    path: "/api/security/findings",
    call: fetchFindings,
    item: FINDING,
  },
  {
    name: SECURITY_OPERATIONS.hostSamplesList,
    path: "/api/security/samples",
    call: fetchHostSamples,
    item: {
      sensor: "exec",
      observedAt: "2026-09-27T12:00:00Z",
      metric: "readings_total",
      value: 42,
    },
  },
  {
    name: SECURITY_OPERATIONS.eventsList,
    path: "/api/security/events",
    call: fetchSecurityEvents,
    item: {
      sensor: "exec",
      observedAt: "2026-09-27T12:00:00Z",
      actor: null,
      kind: { kind: "sensor-state", sensor: "exec", state: "bound" },
    },
  },
  {
    name: SECURITY_OPERATIONS.verdictsList,
    path: "/api/security/verdicts",
    call: fetchSecurityVerdicts,
    item: {
      findingId: "f-1",
      boundEvidenceDigest: "abc",
      classification: "benign",
      severity: "info",
      rationale: "bekannter Dienst",
      suggestedResponse: null,
      issuedBy: null,
      issuedAt: "2026-09-27T12:00:00Z",
    },
  },
  {
    name: SECURITY_OPERATIONS.freezeList,
    path: "/api/security/freeze",
    call: fetchFreezeRecords,
    item: {
      recordDigest: "abc",
      issuedAt: "2026-09-27T12:00:00Z",
      action: "freeze",
      outcome: "observed_frozen",
    },
  },
] as const;

describe("Sicherheits-Operationen", () => {
  const fetchSpy = vi.fn();

  function respond(page: unknown): void {
    fetchSpy.mockResolvedValue(Response.json({ text: JSON.stringify(page) }));
  }

  beforeEach(() => {
    fetchSpy.mockReset();
    vi.stubGlobal("fetch", fetchSpy);
  });

  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it.each(OPERATIONS)("$name liest die deklarierte GET-Route", async ({ path, call, item }) => {
    respond(envelope({ items: [item] }));
    expect(await call()).toEqual({ status: "ok", items: [item], page: PAGE });
    expect(fetchSpy).toHaveBeenCalledExactlyOnceWith(path, { method: "GET" });
  });

  it.each(OPERATIONS)("$name weist einen unvollständigen Eintrag ab", async ({ name, call }) => {
    respond(envelope({ items: [{}] }));
    expect(await call()).toMatchObject({ status: "error", operation: name });
  });

  it.each(["missing", "unreadable", "unavailable"])(
    "meldet den Zustand %s als unavailable, nie als leere Liste",
    async (state) => {
      respond(envelope({ state, items: [], total: null }));
      expect(await fetchFindings()).toEqual({
        status: "unavailable",
        operation: SECURITY_OPERATIONS.findingsList,
        state,
        page: { ...PAGE, total: null },
      });
    },
  );

  it.each<readonly [string, unknown]>([
    ["bare Liste", [FINDING]],
    ["null", null],
    ["unbekannter Zustand", envelope({ state: "empty" })],
    ["fehlende Einträge", envelope({ items: undefined })],
    ["zu viele Einträge", envelope({ items: Array.from({ length: 201 }, () => FINDING) })],
    ["Einträge ohne lesbare Quelle", envelope({ state: "missing" })],
    ["fehlendes total", envelope({ total: undefined })],
    ["total als Text", envelope({ total: "1" })],
    ["negatives total", envelope({ total: -1 })],
    ["fehlendes verified", envelope({ verified: undefined })],
    ["fehlender Status", envelope({ status: undefined })],
    ["unbekannter Warden", envelope({ status: { ...STATUS, warden: "on" } })],
    [
      "fehlender Sensorzähler",
      envelope({ status: { ...STATUS, health: { ...STATUS.health, degraded: undefined } } }),
    ],
    ["unbekannte Schwere", envelope({ items: [{ ...FINDING, severity: "extreme" }] })],
    ["fehlende Art", envelope({ items: [{ ...FINDING, kind: undefined }] })],
  ])("weist eine ungültige Seite ab: %s", async (_name, page) => {
    respond(page);
    expect(await fetchFindings()).toMatchObject({
      status: "error",
      operation: SECURITY_OPERATIONS.findingsList,
    });
  });

  it.each<readonly [string, Readonly<Record<string, unknown>>, string]>([
    [
      "mit Beleg",
      { state: "not_present", reason: "virtual_machine" },
      "auf diesem Gerät nicht vorhanden (virtuelle Maschine)",
    ],
    ["ohne Grund", { state: "not_present" }, "auf diesem Gerät nicht vorhanden"],
    ["Grund null", { state: "not_present", reason: null }, "auf diesem Gerät nicht vorhanden"],
    [
      "Grund mit falschem Typ",
      { state: "not_present", reason: 5 },
      "auf diesem Gerät nicht vorhanden",
    ],
    ["anderer Zustand", { state: "bound" }, "bound"],
  ])("liest den Sensorzustand: %s", async (_name, fields, state) => {
    respond(
      envelope({
        items: [
          {
            sensor: "thermal-0",
            observedAt: "2026-09-27T12:00:00Z",
            actor: null,
            kind: { kind: "sensor-state", sensor: "thermal-0", ...fields },
          },
        ],
      }),
    );
    expect(await fetchSecurityEvents()).toMatchObject({
      status: "ok",
      items: [{ kind: { kind: "sensor-state", sensor: "thermal-0", state } }],
    });
  });

  it("weist Text ab, der kein JSON ist", async () => {
    fetchSpy.mockResolvedValue(Response.json({ text: "keine Befunde" }));
    expect((await fetchFindings()).status).toBe("error");
  });

  it("meldet eine HTTP-Fehlerantwort als error", async () => {
    fetchSpy.mockResolvedValue(Response.json({ error: "verboten" }, { status: 403 }));
    expect(await fetchFindings()).toEqual({
      status: "error",
      operation: SECURITY_OPERATIONS.findingsList,
      message: "verboten",
    });
  });

  it("fängt einen Netzwerkfehler, statt ihn zu werfen", async () => {
    fetchSpy.mockRejectedValue(new Error("offline"));
    expect(await fetchFindings()).toEqual({
      status: "error",
      operation: SECURITY_OPERATIONS.findingsList,
      message: "offline",
    });
  });

  it("meldet route-missing ohne Aufruf, wenn die Route fehlt", async () => {
    vi.spyOn(webClient, "findRoute").mockReturnValue(undefined);
    expect(await fetchFindings()).toEqual({
      status: "route-missing",
      operation: SECURITY_OPERATIONS.findingsList,
    });
    expect(fetchSpy).not.toHaveBeenCalled();
  });
});
