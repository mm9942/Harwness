import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";

import { readSessionContext, type SessionContext } from "@/lib/sessionContext";
import { ContextPanel } from "../_components/ContextPanel";

const inspector = {
  round: "2", mode: "plan", role: "assistant", modelId: "0123456789abcdef", revision: null,
  skillIds: [], skillCount: "0", toolIds: ["a".repeat(16)], preflightCompaction: false,
  ceiling: { limit: "100", spent: "50", granted: "200" },
  estimated: { system: "50", instructions: "30", data: "2", history: "10", media: "0", toolSchemas: "8" },
  omissions: { overBudget: "0", belowCeiling: "0", excludedByProgram: "0", superseded: "0", other: "0" },
};
const diagnostics = {
  inspector, observedUsage: { outputTokens: "3" }, estimatedPromptTokens: "100",
  offeredTools: "1", includedFragments: "2", omittedFragments: "0", historyItemsDropped: "0",
  size: {
    systemBytes: "1", instructionBytes: "1", dataBytes: "2", historyBytes: "10", mediaBytes: "0",
    toolSchemaBytes: "8", legacyContextBytes: "0",
  },
};
const round = { diagnostics, used_tokens: "250", window_tokens: "1000", history_items_dropped: "0" };
const read = (changes: object) => readSessionContext({
  session: "creator", valid_ms: 20_000,
  observation: { round, compaction: null, measured: "250", residual: "150", ...changes },
});

let root: Root | undefined;
let container: HTMLDivElement;

function render(context: SessionContext) {
  container = document.createElement("div");
  document.body.appendChild(container);
  const component = createRoot(container);
  root = component;
  act(() => component.render(<ContextPanel context={context} busy={false} onRead={() => undefined} />));
}

function amount(label: string) {
  return Array.from(container.querySelectorAll("dt")).find(term => term.textContent === label)
    ?.nextElementSibling?.textContent;
}

afterEach(() => {
  act(() => root?.unmount());
  root = undefined;
  container?.remove();
});

describe("Kontextansicht", () => {
  it("zeigt die Auslastung von Fenster und Budget nur für die letzte Modellrunde", () => {
    render(read({}));
    expect(container.textContent).toContain("Das Kontextfenster ist zu 25 % belegt.");
    expect(container.textContent).toContain("Das entspricht 50 %. Gewährt wurden 200.");
    expect(container.textContent).toContain("Gesamtsummen der Sitzung");
  });

  it("zeigt fehlende Messwerte als nicht gemeldet statt als null", () => {
    const silent = { ...diagnostics, observedUsage: null, inspector: { ...inspector, ceiling: null } };
    render(read({
      round: { ...round, diagnostics: silent, used_tokens: "0", window_tokens: "0" },
      measured: null, residual: null,
    }));
    expect(amount("Belegte Tokens")).toBe("Nicht gemeldet");
    expect(amount("Fenster")).toBe("Nicht gemeldet");
    expect(container.textContent).toContain("Keine Budgetgrenze gemeldet.");
    expect(container.textContent).not.toContain("Das Kontextfenster ist zu");
  });
});
