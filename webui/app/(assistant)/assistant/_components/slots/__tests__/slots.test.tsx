// Ohne angebotene Funktion bleibt jede Einhängestelle vollständig leer.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Message, Session } from "@/lib/assistant";
import { isDomain, SlotHeaders, SlotMessages, SlotSections, slotTabs } from "..";

const names = [
  "live",
  "notices",
  "approvals",
  "work_list",
  "work_control",
  "sessions",
  "policy",
  "chat_settings",
  "persona_editor",
  "learning_control",
  "proposals",
  "threads",
  "transcript",
  "attachments",
  "topics",
  "watches",
  "contact",
  "devices",
  "memory_profile",
  "remember",
  "result_decision",
  "provisioning",
  "teams",
  "defense", "projects", "capabilities",
];
const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
};
const message: Message = {
  id: "m", text: "Hallo", role: "assistant", opening: false, truncated: false, more: null,
};
const run = vi.fn(async () => undefined);
let container: HTMLDivElement;
let root: Root;

async function render(current: Session) {
  const props = { session: current, state: {}, busy: false, run };
  await act(async () => root.render(<>
    <SlotHeaders {...props} />
    <SlotMessages {...props} message={message} />
    <SlotSections {...props} />
  </>));
}

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  run.mockClear();
  vi.unstubAllGlobals();
});

describe("Einhängestellen", () => {
  it("kennt genau die Namen der Brücke", () => {
    expect(names.every(isDomain)).toBe(true);
    expect(["rpc", "chat", "toString", "__proto__"].some(isDomain)).toBe(false);
  });

  it.each([
    ["ohne Angabe", {}],
    ["mit unlesbarer Angabe", { domains: "notices" as unknown as string[] }],
    ["mit unbekanntem Namen", { domains: ["rpc"] }],
    ["ohne Rechteabfrage", { domains: names, permissions_supported: false }],
  ])("zeigt %s nichts an", async (_, change) => {
    const current: Session = { ...session, ...change };
    expect(slotTabs(current, {})).toEqual([]);
    await render(current);
    expect(container.childNodes).toHaveLength(0);
    expect(run).not.toHaveBeenCalled();
  });
});
