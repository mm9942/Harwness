// Sicherheitstests für die generische Listenfläche (Knoten UI-05).
//
// Deckt die harten Auflagen des Auftrags ab:
// - ein Dateipfad mit `<img src=x onerror=...>` erscheint als Text, nie als
//   Markup (auch wenn er wie ein Beweis-/Sensorfeld aussieht);
// - ein Dateipfad wird nicht zum Link — auch nicht durch Auto-Verlinkung;
// - „keine Daten verfügbar" ist von „keine Befunde" unterscheidbar
//   (verschiedene `data-testid`, verschiedener Text);
// - eine leere Liste ohne belegte Abdeckung heißt nie „keine Befunde";
// - es gibt keinen Knopf, der eine Durchsetzungsaktion auslöst (kein
//   `<button>` in dieser rein lesenden Fläche überhaupt).
import { renderToStaticMarkup } from "react-dom/server";
import { describe, expect, it } from "vitest";

import { SecurityListPanel } from "../_components/SecurityListPanel";
import { SecurityStatusPanel } from "../_components/SecurityStatusPanel";
import type { SecurityFetchResult, SecurityHealthStatus, SecurityPageInfo } from "../_lib/types";

interface FakeFinding {
  readonly path: string;
}

const HEALTHY: SecurityHealthStatus = {
  state: "readable",
  writtenAt: "2026-09-27T12:00:00Z",
  stale: false,
  reported: 2,
  degraded: 0,
  missing: 0,
  truncated: false,
};

function pageInfo(
  overrides: Partial<SecurityPageInfo> = {},
  health: Partial<SecurityHealthStatus> = {},
): SecurityPageInfo {
  return {
    observedAt: "2026-09-27T12:00:05Z",
    recordedAt: null,
    stale: null,
    verified: true,
    truncated: false,
    total: 0,
    status: {
      installed: true,
      warden: "disabled",
      health: { ...HEALTHY, ...health },
      findings: { windowSecs: 86400, total: 0, lowerBound: false },
    },
    ...overrides,
  };
}

function okResult(
  items: readonly FakeFinding[],
  page: SecurityPageInfo = pageInfo({ total: items.length }),
): SecurityFetchResult<FakeFinding> {
  return { status: "ok", items, page };
}

function has(html: string, testId: string): boolean {
  const dom = new DOMParser().parseFromString(html, "text/html");
  return dom.querySelector(`[data-testid="${testId}"]`) !== null;
}

/** Nur die Zeilen der Einträge, ohne die Angaben zur Quelle darüber. */
function itemLines(html: string): readonly (string | null)[] {
  const dom = new DOMParser().parseFromString(html, "text/html");
  return Array.from(
    dom.querySelectorAll('[data-testid="security-findings-list"] pre'),
  ).map((element) => element.textContent);
}

function renderPanel(result: SecurityFetchResult<FakeFinding>): string {
  return renderToStaticMarkup(
    <SecurityListPanel
      title="Befunde"
      result={result}
      itemLabel="Befund"
      toLines={(item) => [`Pfad: ${item.path}`]}
    />,
  );
}

describe("SecurityListPanel", () => {
  it("zeigt einen bösartigen Dateipfad als reinen Text, nie als <img>-Markup", () => {
    const payload = "<img src=x onerror=alert(1)>";
    const html = renderPanel(okResult([{ path: payload }]));
    const dom = new DOMParser().parseFromString(html, "text/html");

    expect(dom.querySelectorAll("img").length).toBe(0);
    expect(html).toContain("&lt;img");
    expect(itemLines(html)).toEqual([`Pfad: ${payload}`]);
  });

  it("verwandelt einen Dateipfad nie in einen Link, auch nicht automatisch", () => {
    const payload = "/var/log/auth.log; rm -rf / #";
    const html = renderPanel(okResult([{ path: payload }]));
    const dom = new DOMParser().parseFromString(html, "text/html");

    expect(dom.querySelectorAll("a").length).toBe(0);
    expect(html).not.toContain("href=");
  });

  it("unterscheidet 'keine Daten verfügbar' (Route fehlt) von 'keine Befunde' (leere Antwort)", () => {
    const missingHtml = renderPanel({ status: "route-missing", operation: "security.findings.list" });
    const emptyHtml = renderPanel(okResult([]));

    const missingDom = new DOMParser().parseFromString(missingHtml, "text/html");
    const emptyDom = new DOMParser().parseFromString(emptyHtml, "text/html");

    expect(missingDom.querySelector('[data-testid="security-no-data"]')).not.toBeNull();
    expect(missingDom.querySelector('[data-testid="security-no-findings"]')).toBeNull();

    expect(emptyDom.querySelector('[data-testid="security-no-findings"]')).not.toBeNull();
    expect(emptyDom.querySelector('[data-testid="security-no-data"]')).toBeNull();

    // Der sichtbare Text darf sich nicht überschneiden — sonst könnte ein
    // Bediener beide Fälle verwechseln.
    expect(missingHtml).not.toContain("Keine Befunde");
    expect(emptyHtml).not.toContain("Keine Daten verfügbar");
  });

  it("meldet einen Fehler ebenfalls als 'keine Daten verfügbar', nie als 'keine Befunde'", () => {
    const errorHtml = renderPanel({
      status: "error",
      operation: "security.findings.list",
      message: "Zeitüberschreitung",
    });
    const dom = new DOMParser().parseFromString(errorHtml, "text/html");
    expect(dom.querySelector('[data-testid="security-no-data"]')).not.toBeNull();
    expect(dom.querySelector('[data-testid="security-no-findings"]')).toBeNull();
  });

  it("rendert keinen einzigen <button> — diese Fläche löst keine Durchsetzungsaktion aus", () => {
    const results: readonly SecurityFetchResult<FakeFinding>[] = [
      { status: "loading", operation: "security.findings.list" },
      { status: "route-missing", operation: "security.findings.list" },
      {
        status: "unavailable",
        operation: "security.findings.list",
        state: "missing",
        page: pageInfo(),
      },
      okResult([]),
      okResult([], pageInfo({ truncated: true })),
      okResult([{ path: "/etc/passwd" }]),
      { status: "error", operation: "security.findings.list", message: "boom" },
    ];
    for (const result of results) {
      const html = renderPanel(result);
      const dom = new DOMParser().parseFromString(html, "text/html");
      expect(dom.querySelectorAll("button").length).toBe(0);
    }
  });

  it("rendert mehrere Befunde einzeln, ohne sie zusammenzuführen", () => {
    const html = renderPanel(okResult([{ path: "/a" }, { path: "/b" }]));
    expect(itemLines(html)).toEqual(["Pfad: /a", "Pfad: /b"]);
  });

  it("zeigt beim Laden weder Daten noch 'keine Befunde'", () => {
    const html = renderPanel({ status: "loading", operation: "security.findings.list" });
    expect(has(html, "security-loading")).toBe(true);
    expect(html).toContain("Wird geladen");
    expect(has(html, "security-no-data")).toBe(false);
    expect(has(html, "security-no-findings")).toBe(false);
  });

  it.each([
    ["missing", "Es liegt keine Aufzeichnung vor."],
    ["unreadable", "nicht lesbar oder ungültig"],
    ["unavailable", "steht hier nicht bereit"],
  ] as const)("meldet eine Quelle im Zustand %s als 'keine Daten verfügbar'", (state, text) => {
    const html = renderPanel({
      status: "unavailable",
      operation: "security.findings.list",
      state,
      page: pageInfo({ total: null }),
    });
    expect(has(html, "security-no-data")).toBe(true);
    expect(has(html, "security-no-findings")).toBe(false);
    expect(html).toContain("Keine Daten verfügbar");
    expect(html).toContain(text);
    expect(html).not.toContain("Keine Befunde");
  });

  it.each<readonly [string, SecurityPageInfo]>([
    ["ungeprüfte Quelle", pageInfo({ verified: false })],
    ["gekürzte Seite", pageInfo({ truncated: true, total: null })],
    ["veraltete Seite", pageInfo({ stale: true })],
    ["veralteter Sensorbericht", pageInfo({}, { stale: true })],
    ["gestörter Sensor", pageInfo({}, { degraded: 1 })],
    ["fehlender Sensor", pageInfo({}, { missing: 1 })],
    ["unbekanntes Sensorinventar", pageInfo({}, { missing: null })],
    ["gekürzte Sensorliste", pageInfo({}, { truncated: true })],
    [
      "fehlender Sensorbericht",
      pageInfo(
        {},
        {
          state: "missing",
          writtenAt: null,
          stale: null,
          reported: null,
          degraded: null,
          missing: null,
        },
      ),
    ],
  ])("behauptet bei leerer Liste nicht 'keine Befunde': %s", (_name, page) => {
    const html = renderPanel(okResult([], page));
    expect(has(html, "security-coverage-unknown")).toBe(true);
    expect(has(html, "security-no-findings")).toBe(false);
    expect(html).not.toContain("Keine Befunde");
  });

  it("macht eine sensorunabhängige Liste nicht von Sensoren abhängig, wohl aber von Kürzung", () => {
    const render = (page: SecurityPageInfo): string =>
      renderToStaticMarkup(
        <SecurityListPanel
          title="Agenten-Urteile"
          result={okResult([], page)}
          itemLabel="Urteil"
          toLines={(item) => [item.path]}
          dependsOnSensors={false}
          emptyLabel="Keine Urteile"
        />,
      );
    const empty = render(pageInfo({}, { degraded: 1 }));
    expect(has(empty, "security-no-findings")).toBe(true);
    expect(empty).toContain("Keine Urteile");
    expect(empty).not.toContain("Keine Befunde");

    const truncated = render(pageInfo({ truncated: true, total: null }));
    expect(has(truncated, "security-coverage-unknown")).toBe(true);
    expect(truncated).not.toContain("Keine Urteile");
  });

  it("nennt über jeder Liste Stand, Alter, Herkunft und Vollständigkeit", () => {
    const html = renderPanel(
      okResult(
        [{ path: "/a" }],
        pageInfo({
          recordedAt: "2026-09-27T11:00:00Z",
          stale: true,
          verified: false,
          truncated: true,
          total: null,
        }),
      ),
    );
    for (const line of [
      "Stand: 2026-09-27T12:00:05Z",
      "Aufgezeichnet: 2026-09-27T11:00:00Z",
      "Veraltet",
      "Ungeprüfte Quelle",
      "Gekürzt: ältere Einträge fehlen",
      "Gesamt: unbekannt",
    ]) {
      expect(html).toContain(line);
    }
    const complete = renderPanel(okResult([{ path: "/a" }]));
    expect(complete).toContain("Gesamt: 1");
    expect(complete).not.toContain("Veraltet");
    expect(complete).not.toContain("Gekürzt");
  });
});

describe("SecurityStatusPanel", () => {
  const operation = "security.findings.list";

  it("zeigt vor der ersten Antwort keinen Status und keine Nullen", () => {
    const loading = renderToStaticMarkup(
      <SecurityStatusPanel
        exportResults={[{ status: "loading", operation }]}
        historyResults={[{ status: "error", operation, message: "boom" }]}
      />,
    );
    expect(has(loading, "security-loading")).toBe(true);
    expect(has(loading, "security-status")).toBe(false);

    const failed = renderToStaticMarkup(
      <SecurityStatusPanel
        exportResults={[{ status: "error", operation, message: "boom" }]}
        historyResults={[{ status: "route-missing", operation }]}
      />,
    );
    expect(has(failed, "security-no-data")).toBe(true);
    expect(has(failed, "security-status")).toBe(false);
  });

  it("nimmt den Status auch aus einer Seite ohne Daten, ohne deren Herkunft zu übertragen", () => {
    const unavailable: SecurityFetchResult<unknown> = {
      status: "unavailable",
      operation,
      state: "unavailable",
      page: pageInfo({ verified: false, total: null }),
    };
    const history = renderToStaticMarkup(
      <SecurityStatusPanel
        exportResults={[{ status: "error", operation, message: "boom" }]}
        historyResults={[unavailable]}
      />,
    );
    expect(has(history, "security-status")).toBe(true);
    expect(history).toContain("Quelle: unbekannt");

    const exported = renderToStaticMarkup(
      <SecurityStatusPanel exportResults={[unavailable]} historyResults={[]} />,
    );
    expect(exported).toContain("Quelle: ungeprüft");
  });
});
