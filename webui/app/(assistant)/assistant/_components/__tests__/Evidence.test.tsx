// Geprüfter Einrichtungsvorschlag: reine Vergleichswerte für den lokalen
// Operator, ohne Aktion und mit eigener Anzeigedauer.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { readSetup } from "@/lib/assistantEvidence";
import { SetupEvidence } from "../Evidence";

const handed_off_at = "2026-03-01T12:00:00Z";
const expires_at = "2026-03-01T12:10:00Z";
const digest = "a".repeat(64);
const review_key = `${Date.parse(expires_at) / 1000}.${digest}`;
const run = vi.fn(async () => undefined);
let container: HTMLDivElement;
let root: Root;

function reply(change: Record<string, unknown> = {}) {
  return {
    status: "ready",
    handoff: {
      handed_off_at, health: null,
      proposal: {
        definition: "uia-ada", review_key, expires_at, valid_ms: 20_000,
        replaces_selection: true, personal_context_on_next_start: false, ...change,
      },
    },
  };
}

async function render(data: unknown) {
  await act(async () => root.render(<SetupEvidence setup={readSetup(data)} busy={false} run={run} />));
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  run.mockClear();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("SetupEvidence", () => {
  it("zeigt den geprüften Vorschlag nur zum Vergleich und ohne Aktion", async () => {
    await render(reply());
    const text = container.textContent;
    expect(text).toContain("als Profilstandard verwenden?");
    expect(text).toContain("Bisherige Auswahl ersetzenJa");
    expect(text).toContain("Persönlichen Kontext beim nächsten Start ladenNein");
    expect(text).toContain("--definitionuia-ada");
    expect(text).toContain(`--expect-proposal${review_key}`);
    expect(text).toContain("gesondert freigeben");
    expect([...container.querySelectorAll("time")].map(time => time.dateTime)).toContain("2026-03-01T12:10:00.000Z");
    expect([...container.querySelectorAll("code")].map(code => code.textContent))
      .toContain("harw setup plan --step select-uia");
    expect([...container.querySelectorAll("button")].map(button => button.textContent)).toEqual(["Übergabe prüfen"]);
    expect(container.querySelector("form, input, a")).toBeNull();
    expect(run).not.toHaveBeenCalled();
  });

  it("behält ohne Vorschlag die bisherige Ansicht", async () => {
    for (const handoff of [{ handed_off_at, health: null }, { handed_off_at, health: null, proposal: null }]) {
      await render({ status: "ready", handoff });
      expect(container.textContent).toContain("Übergeben am");
      expect(container.textContent).toContain("Keine lokalen Prüfergebnisse geteilt.");
      expect(container.textContent).not.toContain("Profilstandard");
    }
  });

  it("entfernt den Vorschlag nach seiner Anzeigedauer und zeigt einen neu gelesenen wieder", async () => {
    vi.useFakeTimers();
    await render(reply({ valid_ms: 5_000 }));
    await act(async () => { vi.advanceTimersByTime(4_999); });
    expect(container.textContent).toContain(review_key);
    await act(async () => { vi.advanceTimersByTime(1); });
    expect(container.textContent).not.toContain(review_key);
    expect(container.textContent).not.toContain("uia-ada");
    expect(container.textContent).toContain("Der Vorschlag wird nicht mehr angezeigt.");
    expect(container.textContent).toContain("Übergeben am");
    await render(reply({ valid_ms: 5_000 }));
    expect(container.textContent).toContain(review_key);
    expect(container.textContent).toContain("uia-ada");
  });
});

describe("readSetup", () => {
  it("verwirft einen unvollständigen oder widersprüchlichen Vorschlag", () => {
    expect(() => readSetup(reply())).not.toThrow();
    for (const change of [
      { review_key: `${Date.parse(expires_at) / 1000 + 1}.${digest}` },
      { review_key: `${Date.parse(expires_at) / 1000}.${"g".repeat(64)}` },
      { replaces_selection: "true" },
      { personal_context_on_next_start: undefined },
      { definition: "" },
      { valid_ms: 30_001 },
      { expires_at: handed_off_at, review_key: `${Date.parse(handed_off_at) / 1000}.${digest}` },
    ]) {
      expect(() => readSetup(reply(change)), JSON.stringify(change)).toThrow();
    }
  });
});
