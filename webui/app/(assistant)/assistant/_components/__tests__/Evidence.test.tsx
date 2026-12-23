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

function offer(proposal: Record<string, unknown>) {
  return { status: "ready", handoff: { handed_off_at, health: null, proposal } };
}

const comparison = { review_key, expires_at, valid_ms: 20_000 };
const model = {
  ...comparison, kind: "select_model", command: "harw setup plan --step select-model",
  provider: "fixture-provider", model: "fixture/model", replaces_selection: true, remote_processor: false,
};
const provider = {
  ...comparison, kind: "check_provider", command: "harw setup plan --step check-provider",
  provider: "fixture-provider", model: "fixture/model", remote_processor: true, sends_credential: false,
};
const gateway = { ...comparison, kind: "check_gateway", command: "harw setup plan --step check-gateway" };
const repair = {
  ...comparison, kind: "repair_step", command: "harw setup plan --step protect-home", repair: "protect_home",
};

describe("weitere Vorschläge", () => {
  it.each([
    [model, ["Dieses Modell ab dem nächsten Start", "Bisherige Auswahl ersetzenJa", "Externer AnbieterNein", "Startet nichts neu."]],
    [provider, ["nach seiner Modellliste fragen?", "Externer AnbieterJa", "Hinterlegte Zugangsdaten sendenNein", "Nur eine Prüfung."]],
    [gateway, ["Das Gateway auf dem Rechner prüfen?", "Nur eine Prüfung."]],
    [repair, ["Vorgeschlagene Reparatur: Datenordner schützen"]],
  ])("zeigt Wirkung, Frist, Befehl und Schlüssel getrennt und führt nichts aus", async (proposal, shown) => {
    await render(offer(proposal));
    for (const part of shown) expect(container.textContent).toContain(part);
    expect([...container.querySelectorAll("time")].map(time => time.dateTime)).toContain("2026-03-01T12:10:00.000Z");
    const codes = [...container.querySelectorAll("code")].map(code => code.textContent);
    expect(codes).toContain(proposal.command);
    expect(codes).toContain(review_key);
    if ("provider" in proposal) expect(codes).toEqual(expect.arrayContaining(["fixture-provider", "fixture/model"]));
    expect([...container.querySelectorAll("button")].map(button => button.textContent).sort())
      .toEqual(["Befehl kopieren", "Vergleichswert kopieren", "Übergabe prüfen"].sort());
    expect(container.querySelector("form, input, a")).toBeNull();
    expect(run).not.toHaveBeenCalled();
  });

  it("nennt eine unbekannte Art nicht unterstützt und behält die übrige Ansicht", async () => {
    for (const proposal of [
      { kind: "unsupported" },
      { ...comparison, kind: "future_kind", command: "harw setup plan --step future" },
      { ...repair, repair: "enroll_device", command: "harw setup plan --step enroll-device" },
    ]) {
      await render(offer(proposal));
      expect(container.textContent).toContain("Diese Version unterstützt diesen Vorschlag nicht.");
      expect(container.textContent).toContain("Übergeben am");
      expect(container.textContent).toContain("Keine lokalen Prüfergebnisse geteilt.");
      expect(container.textContent).not.toContain("harw setup plan");
      expect(container.textContent).not.toContain(review_key);
    }
  });

  it("verwirft eine bekannte Art mit ungültigen Werten", () => {
    for (const proposal of [
      { ...model, provider: "/etc/passwd" },
      { ...model, model: "a b" },
      { ...model, replaces_selection: "true" },
      { ...provider, sends_credential: undefined },
      { ...gateway, command: undefined },
      { ...gateway, valid_ms: 30_001 },
    ]) {
      expect(() => readSetup(offer(proposal)), JSON.stringify(proposal)).toThrow();
    }
  });
});

describe("Frage zur Einrichtung", () => {
  const question_approval = "harw uia memory --device DEVICE setup-disclosure --allow-canonical-readership";
  const steps = {
    observed_at: handed_off_at, state: "unknown", topology: null, done: null, total: null, steps: [], command: null,
  };
  const take = vi.fn();
  async function ask(draft: string | undefined, extra: Record<string, unknown> = { question_approval }) {
    const setup = readSetup({
      status: "ready", handoff: { handed_off_at, health: null, steps: { ...steps, ...extra } },
    });
    await act(async () => root.render(<SetupEvidence setup={setup} busy={false} run={run}
      ask={draft === undefined ? undefined : { draft, take }} />));
    return [...container.querySelectorAll("button")].find(button => button.textContent === "Frage zur Einrichtung");
  }
  beforeEach(() => { take.mockClear(); });

  it("bietet sie nur mit gemeldeter Erweiterung und offenem Entwurf an", async () => {
    expect(await ask("Warum?", {})).toBeUndefined();
    expect(container.textContent).not.toContain(question_approval);
    expect(await ask(undefined)).toBeUndefined();
    expect(container.textContent).toContain(question_approval);
  });

  it("stellt /setup vor den Entwurf und sendet nichts", async () => {
    const button = await ask("Warum?");
    await act(async () => button!.click());
    expect(take).toHaveBeenCalledExactlyOnceWith("/setup Warum?");
    expect(run).not.toHaveBeenCalled();
  });

  it("lässt einen anderen Befehl oder einen zu langen Entwurf unverändert", async () => {
    for (const draft of ["/persona x", "x".repeat(4090)]) {
      const button = await ask(draft);
      expect(button!.disabled).toBe(true);
      expect(container.textContent).toContain("Er bleibt unverändert.");
    }
    expect(take).not.toHaveBeenCalled();
  });

  it("verwirft eine ungültige Freigabe", async () => {
    await expect(ask("", { question_approval: 1 })).rejects.toThrow();
    await expect(ask("", { question_approval: null })).rejects.toThrow();
  });
});
