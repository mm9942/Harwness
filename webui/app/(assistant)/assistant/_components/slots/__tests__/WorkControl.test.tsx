// Aufträge steuern: Nichts startet oder ändert sich ohne Vorschau und
// Bestätigung. Danach wird nur noch der Beleg gelesen, und das begrenzt oft.
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { History, Session } from "@/lib/assistant";
import { SlotHeaders, slotTabs } from "..";
import type { State } from "../../useAssistant";
import { readWorkControl } from "../WorkControl";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["work_control"],
};
const operation = (value: unknown) => ({ action: "domain", domain: "work_control", operation: value });
const rights = { admit: true, cancel: true, steer: true };
const job = (change: object = {}) => ({
  kind: "job", title: "Bericht", state: "running", revision: "7",
  can_cancel: false, can_steer: false, can_pause: false, can_resume: false, ...change,
});
const opened = (change: object = {}) => ({ status: "job", valid_ms: 60_000, rights, job: job(change) });
const start = (change: object = {}) => ({
  status: "start", thread: null, valid_ms: 60_000, rights, message: "m1", task: "Bericht schreiben",
  workspaces: ["haus", "labor"], ...change,
});
const review = (change: object = {}) => ({
  status: "review", thread: null, valid_ms: 60_000, rights, review: "r1", operation: "admit", text: "Bericht kürzen",
  workspace: "labor", job: null, ...change,
});
const receipt = (change: object = {}) => ({
  status: "receipt", thread: null, rights, item: "i1", operation: "admit", outcome: "unconfirmed", revision: null,
  recorded_at: "2026-01-02T10:00:00Z", ...change,
});
const jobs = (change: object = {}) => ({
  status: "jobs", valid_ms: 60_000, rights, unsettled: false, listed: true, partial: false, rows: [], ...change,
});
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

/** Ohne Gespräch fehlt der Verlauf. Das ist das Hauptgespräch. */
function stateOf(data: unknown, thread: string | null): State {
  const history: History = {
    older: null, head: "h", thread,
    messages: [{ id: "m1", role: "user", text: "Meine Bitte", opening: false, truncated: false, more: null }],
  };
  return { ...(thread === null ? {} : { history }), domains: { work_control: data } };
}

async function render(node: ReactNode) {
  await act(async () => root.render(node));
}

function tabOf(state: State) {
  const tab = slotTabs(session, state).find(({ domain }) => domain === "work_control");
  if (!tab) throw Error("Reiter fehlt");
  return <tab.View session={session} state={state} busy={false} run={run} />;
}

const show = (data: unknown, thread: string | null = null) => render(tabOf(stateOf(data, thread)));
const headerOf = (state: State) => <SlotHeaders session={session} state={state} busy={false} run={run} />;
const follow = (data: unknown) => render(headerOf(stateOf(data, null)));

function button(label: string) {
  return Array.from(container.querySelectorAll("button")).find(row => row.textContent === label);
}

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

function field(label: string) {
  const found = Array.from(container.querySelectorAll("label")).find(row => row.textContent?.startsWith(label))
    ?.querySelector<HTMLTextAreaElement | HTMLSelectElement>("textarea, select");
  if (!found) throw Error("Feld fehlt: " + label);
  return found;
}

async function write(label: string, text: string) {
  const input = field(label);
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), "value")?.set?.call(input, text);
    input.dispatchEvent(new Event(input instanceof HTMLSelectElement ? "change" : "input", { bubbles: true }));
  });
}

const operations = () => run.mock.calls.map(([action]) => action);
const wait = (ms: number) => act(async () => { vi.advanceTimersByTime(ms); });

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  // React braucht das echte setImmediate.
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "Date"] });
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  run.mockClear();
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

describe("Aufträge steuern", () => {
  it("startet erst nach der Vorschau und genau das Geprüfte", async () => {
    await show(start());
    await write("Arbeitsbereich", "labor");
    await write("Aufgabe", "Bericht kürzen");
    expect(run).not.toHaveBeenCalled();
    await press("Prüfen");
    expect(operations()).toEqual([
      operation({ op: "preview", operation: "admit", text: "Bericht kürzen", workspace: "labor" }),
    ]);
    run.mockClear();
    await show(review());
    expect(container.textContent).toContain("Arbeitsbereich: labor");
    expect(container.textContent).toContain("Bericht kürzen");
    expect(run).not.toHaveBeenCalled();
    await press("Jetzt starten");
    expect(operations()).toEqual([operation({ op: "apply", review: "r1" })]);
  });

  it("startet aus einer abgelaufenen Vorschau nichts", async () => {
    await show(review({ valid_ms: 5_000 }));
    expect(button("Jetzt starten")).toBeDefined();
    await wait(5_000);
    expect(container.textContent).toContain("Die Vorschau ist abgelaufen. Es wurde nichts gesendet.");
    expect(button("Jetzt starten")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("liest nach einer fehlenden Antwort nur den Beleg und das begrenzt oft", async () => {
    const lost = () => ({ status: "uncertain", thread: null });
    await follow(lost());
    for (const delay of [2_000, 4_000, 8_000, 15_000, 30_000]) {
      await wait(delay);
      await follow(lost());
    }
    await wait(120_000);
    expect(operations()).toEqual(Array.from({ length: 5 }, () => operation({ op: "receipt" })));
  });

  it("fragt nach einem endgültigen Beleg nicht weiter", async () => {
    await follow({ status: "uncertain", thread: null });
    await wait(2_000);
    expect(operations()).toEqual([operation({ op: "receipt" })]);
    run.mockClear();
    await follow(receipt());
    await wait(120_000);
    expect(run).not.toHaveBeenCalled();
  });

  // Die letzte Zahl: So oft wird von selbst der Beleg gelesen.
  it.each<[string, object, string, number]>([
    ["einen Konflikt", { status: "conflict", thread: null },
      "Es wurde nichts geändert. Der Auftrag ist nicht mehr wie angezeigt.", 0],
    ["eine Ablehnung", { status: "protected", thread: null },
      "Es wurde nichts geändert. Der Host hat das nicht zugelassen.", 0],
    ["ein abgelehntes Gespräch", { status: "thread_refused", thread: null },
      "Es wurde nichts gestartet, auch nicht im Hauptgespräch.", 0],
    ["eine fehlende Antwort", { status: "uncertain", thread: null },
      "Die Antwort fehlt. Die Änderung wird nicht erneut gesendet.", 1],
    ["einen unbekannten Ausgang", receipt(), "Der Ausgang ist unbekannt. Die Änderung wird nicht wiederholt.", 0],
    ["eine unlesbare Vorschau", review({ text: null }), "Die Antwort konnte nicht gelesen werden.", 0],
  ])("nennt %s und wiederholt nichts", async (_, data, text, reads) => {
    const state = stateOf(data, null);
    await render(<>{headerOf(state)}{tabOf(state)}</>);
    expect(container.textContent).toContain(text);
    expect(Array.from(container.querySelectorAll("button")).filter(row => row.textContent?.startsWith("Jetzt ")))
      .toHaveLength(0);
    await wait(120_000);
    expect(operations()).toEqual(Array.from({ length: reads }, () => operation({ op: "receipt" })));
  });

  it("bietet an einem Auftrag nur an, was erlaubt ist", async () => {
    await show(opened());
    expect(container.textContent).toContain("Dieses Gerät kann an diesem Auftrag gerade nichts ändern.");
    expect(button("Beenden")).toBeUndefined();
    await show(opened({ can_cancel: true }));
    expect(button("Pausieren")).toBeUndefined();
    expect(container.querySelector("textarea")).toBeNull();
    await press("Beenden");
    expect(operations()).toEqual([operation({ op: "preview", operation: "cancel", text: null, workspace: null })]);
  });

  it("bietet einen Start nur mit dem Recht dazu an", async () => {
    await show(jobs({ rights: { ...rights, admit: false } }), "thread-1");
    expect(button("Auftrag starten")).toBeUndefined();
    await show(jobs(), "thread-1");
    await press("Auftrag starten");
    expect(operations()).toEqual([operation({ op: "start", head: "h", message: "m1" })]);
  });

  it("verwirft Vorschau und Entwurf eines anderen Gesprächs", async () => {
    const data = review({ thread: "thread-1" });
    await show(data, "thread-1");
    expect(container.textContent).toContain("Bericht kürzen");
    expect(button("Jetzt starten")).toBeDefined();
    await show(data, "thread-2");
    expect(container.textContent).not.toContain("Bericht kürzen");
    expect(button("Jetzt starten")).toBeUndefined();
    const draft = start({ thread: "thread-1" });
    await show(draft, "thread-1");
    await write("Aufgabe", "Geheim");
    expect(field("Aufgabe").value).toBe("Geheim");
    await show(draft, "thread-2");
    expect(container.querySelector("textarea")).toBeNull();
    await show(start({ thread: "thread-2", task: "Neu" }), "thread-2");
    expect(field("Aufgabe").value).toBe("Neu");
    expect(run).not.toHaveBeenCalled();
  });

  it("liest Antworten streng", () => {
    const listed = {
      item: "i1", kind: "job", title: null, state: "running", waiting: null, updated_at: "2026-01-02T10:00:00Z",
    };
    const cancel = { operation: "cancel", text: null, workspace: null, job: job() };
    for (const valid of [jobs({ rows: [listed] }), opened(), review(), review(cancel), receipt()]) {
      expect(readWorkControl(valid)).toBeDefined();
    }
    for (const wrong of [
      review({ ...cancel, text: "Bericht kürzen" }), review({ job: job() }), jobs({ rows: [listed, listed] }),
      jobs({ valid_ms: 90_001 }), opened({ revision: 7 }), receipt({ outcome: "done" }),
    ]) expect(readWorkControl(wrong)).toBeUndefined();
  });
});
