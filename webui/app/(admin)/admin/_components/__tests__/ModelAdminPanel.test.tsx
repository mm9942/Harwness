// Pflichttests der lesenden Modellübersicht: Anbieter bleiben getrennt,
// „unbekannt“ ist nicht „nein“, ein Ladefehler ist keine leere Liste,
// Schalter für ausgeblendete Modelle und Suche (Paket 13).
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it } from "vitest";

import type { OperationResult } from "@/lib/webClient";

import { ModelAdminPanel, type ModelData, type ProviderData } from "../ModelAdminPanel";

function model(provider: string, id: string, overrides: Partial<ModelData> = {}): ModelData {
  return {
    provider,
    id,
    name: null,
    aliases: [],
    context_window: null,
    image_input: null,
    reasoning: null,
    tool_calling: null,
    stored_uses: [],
    implied_uses: [],
    lifecycle: "unknown",
    favorite: false,
    new: false,
    hidden_by_rule: false,
    visible_because_used: false,
    ...overrides,
  };
}

function provider(name: string, models: readonly ModelData[], logged_in = true): ProviderData {
  const hidden = models.filter((m) => m.hidden_by_rule && !m.visible_because_used).length;
  return {
    name,
    enabled: true,
    logged_in,
    total: models.length,
    visible: models.length - hidden,
    hidden,
    new: models.filter((m) => m.new).length,
    models,
  };
}

function answer(providers: readonly ProviderData[], unreadable: readonly string[] = []): OperationResult {
  return { ok: true, text: JSON.stringify({ providers, unreadable }) };
}

let container: HTMLDivElement;
let root: Root;

beforeEach(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  document.documentElement.lang = "de";
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
});

async function show(result: OperationResult): Promise<void> {
  const load = () => Promise.resolve(result);
  await act(async () => root.render(<ModelAdminPanel load={load} />));
}

function rows(providerName: string): HTMLTableRowElement[] {
  return Array.from(container.querySelectorAll<HTMLTableRowElement>(`section[aria-label="${providerName}"] tbody tr`));
}

function cells(row: HTMLTableRowElement | undefined): (string | null)[] {
  return Array.from(row?.querySelectorAll("td") ?? []).map((cell) => cell.textContent);
}

async function search(text: string): Promise<void> {
  const input = container.querySelector<HTMLInputElement>('input[type="search"]');
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  await act(async () => {
    setter?.call(input, text);
    input?.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function toggleHidden(): Promise<void> {
  await act(async () => container.querySelector<HTMLInputElement>('input[role="switch"]')?.click());
}

describe("ModelAdminPanel", () => {
  it("hält dieselbe Modell-ID bei zwei Anbietern getrennt", async () => {
    await show(
      answer([
        provider("a", [model("a", "m", { context_window: 1000 })]),
        provider("b", [model("b", "m", { context_window: 2000 })], false),
      ]),
    );
    expect(rows("a")).toHaveLength(1);
    expect(rows("b")).toHaveLength(1);
    expect(cells(rows("a")[0])[1]).toBe("1.000");
    expect(cells(rows("b")[0])[1]).toBe("2.000");
    expect(container.querySelector('section[aria-label="b"] p')?.textContent).toContain("nicht angemeldet");
    expect(container.querySelectorAll('th[scope="col"]').length).toBe(16);
  });

  it("zeigt 'unbekannt' nie als 'nein' oder 0", async () => {
    await show(answer([provider("a", [model("a", "u"), model("a", "v", { image_input: false })])]));
    expect(cells(rows("a")[0]).slice(1, 6)).toEqual(["unbekannt", "unbekannt", "unbekannt", "unbekannt", "unbekannt"]);
    expect(cells(rows("a")[1])[2]).toBe("nein");
  });

  it("nennt ohne lesbare Quellen die Verwendung 'unbekannt'", async () => {
    await show(answer([provider("a", [model("a", "m")])], ["agents"]));
    expect(cells(rows("a")[0])[6]).toBe("unbekannt");
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("agents");
  });

  it.each<[string, OperationResult]>([
    ["Fehlerantwort", { ok: false, status: 500, error: "kaputt" }],
    ["unlesbare Antwort", { ok: true, text: "{}" }],
  ])("zeigt %s als Fehler, nicht als leere Liste", async (_label, result) => {
    await show(result);
    expect(container.querySelector('[role="alert"]')?.textContent).toContain("konnten nicht geladen werden");
    expect(container.textContent).not.toContain("kein Anbieter");
    expect(container.querySelector("table")).toBeNull();
  });

  it("zeigt ausgeblendete Modelle erst mit dem Schalter", async () => {
    await show(
      answer([
        provider("a", [
          model("a", "offen"),
          model("a", "weg", { hidden_by_rule: true }),
          model("a", "benutzt", { hidden_by_rule: true, visible_because_used: true }),
        ]),
      ]),
    );
    expect(rows("a")).toHaveLength(2);
    expect(container.textContent).toContain("2 von 3 sichtbar");
    expect(container.textContent).toContain("sichtbar, weil benutzt");
    await toggleHidden();
    expect(rows("a")).toHaveLength(3);
    expect(cells(rows("a")[1])[0]).toBe("ausgeblendet");
  });

  it("sucht in ID, Name und Alias und ändert nichts", async () => {
    await show(
      answer([
        provider("a", [model("a", "eins", { aliases: ["opus"] })]),
        provider("b", [model("b", "zwei", { name: "Schnell" })]),
      ]),
    );
    await search("OPUS");
    expect(rows("a")).toHaveLength(1);
    expect(rows("b")).toHaveLength(0);
    await search("schnell");
    expect(rows("a")).toHaveLength(0);
    expect(rows("b")).toHaveLength(1);
    expect(container.querySelectorAll("button")).toHaveLength(0);
  });
});
