// Ohne angebotene Funktion bleibt jede Einhängestelle vollständig leer.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Message, Session } from "@/lib/assistant";
import { isDomain, SlotHeaders, SlotMessages, SlotSections, slotTabs } from "..";
import type { SlotProps } from "../slot";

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

describe("Funktionen an einer Nachricht", () => {
  const current: Session & { domains: string[] } = {
    ...session, domains: ["work_control", "contact", "remember", "proposals"],
  };
  const own: Message = { ...message, role: "user" };
  const opened: Message = { ...message, opening: true };
  const rights = { admit: true, cancel: false, steer: false };
  const granted = { status: "rights", rights, unsettled: false };
  const project = "project-" + "a".repeat(64);

  function at(conversation: string | null, work: unknown = granted, archived = false) {
    return {
      threads: { current: conversation, rows: archived ? [{ thread: conversation, archived }] : [] },
      history: { thread: conversation, head: "h", messages: [] },
      domains: { work_control: work },
    };
  }

  // Known rights are kept per selection, so each case has its own.
  let cases = 0;
  let selection = "";
  beforeEach(() => { selection = `selection-${++cases}`; });

  async function show(state: unknown, shown: Message) {
    const props = { session: { ...current, selection }, state: state as unknown as SlotProps["state"], busy: false, run };
    await act(async () => root.render(<SlotMessages {...props} message={shown} />));
  }

  // Component state of the former case must not survive.
  async function fresh(state: unknown, shown: Message) {
    await act(async () => root.unmount());
    root = createRoot(container);
    await show(state, shown);
  }

  const labels = () => [...container.querySelectorAll("button")].map(button => button.textContent);

  it("zeigt im Hauptgespräch alles wie bisher", async () => {
    await show(at(null), own);
    expect(labels()).toContain("Auftrag starten");
    await fresh(at(null), opened);
    expect(labels()).toContain("Warum das?");
  });

  it("bietet in einem benannten Gespräch nur den Auftrag an", async () => {
    await show(at("thread-1"), own);
    expect(labels()).toEqual(["Auftrag starten"]);
    await act(async () => container.querySelector("button")!.click());
    expect(run).toHaveBeenCalledWith({
      action: "domain", domain: "work_control", operation: { op: "start", head: "h", message: "m" },
    });
    await fresh(at("thread-1"), opened);
    expect(container.childNodes).toHaveLength(0);
  });

  it.each([
    ["mit Gesprächsleiste", at(project)],
    ["ohne Gesprächsleiste", { ...at(project), threads: undefined }],
  ])("bietet in einem Projekt %s nichts an", async (_, state) => {
    await show(state, own);
    expect(container.childNodes).toHaveLength(0);
    await fresh(state, opened);
    expect(container.childNodes).toHaveLength(0);
  });

  it("bietet in einem archivierten Gespräch keinen Auftrag an", async () => {
    await show(at("thread-1", granted, true), own);
    expect(container.childNodes).toHaveLength(0);
  });

  it("behält das Recht, wenn die letzte Antwort verworfen ist", async () => {
    await show(at("thread-1"), own);
    await fresh({ ...at("thread-1"), domains: undefined }, own);
    expect(labels()).toEqual(["Auftrag starten"]);
  });

  it("vergisst das Recht, sobald der Host es nicht mehr nennt", async () => {
    await show(at("thread-1"), own);
    await fresh(at("thread-1", { ...granted, rights: { ...rights, admit: false } }), own);
    expect(container.childNodes).toHaveLength(0);
    await fresh({ ...at("thread-1"), domains: undefined }, own);
    expect(container.childNodes).toHaveLength(0);
  });

  it("verwirft eine Antwort des Hauptgesprächs", async () => {
    const stale = {
      status: "start", thread: null, valid_ms: 60000, rights, message: "m", task: "Hallo", workspaces: ["w"],
    };
    await show(at("thread-1", stale), own);
    expect(container.childNodes).toHaveLength(0);
    // Also with the rights already known no preview of it appears.
    await fresh(at("thread-1"), own);
    await show(at("thread-1", stale), own);
    expect(labels()).toEqual(["Auftrag starten"]);
    expect(container.textContent).toBe("Auftrag starten");
    expect(run).not.toHaveBeenCalled();
  });
});
