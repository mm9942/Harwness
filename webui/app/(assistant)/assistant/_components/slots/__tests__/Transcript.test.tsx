// Offline-Kopie: Sie wird nur nach einer Rückfrage eingeschaltet, bietet keinen
// Schritt an und verschwindet mit ihrer Frist, ihrem Entzug und ihrer UIA.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Session } from "@/lib/assistant";
import { slotTabs } from "..";
import { AssistantWorkspace } from "../../AssistantWorkspace";
import type { State } from "../../useAssistant";
import { OfflineCopyView, readOfflineCopy, type OfflineCopy } from "../Transcript";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["transcript"],
};
const confirmed_at = "2026-01-02T10:00:00Z";
const saved = "Aus der gespeicherten Kopie";
const copy: OfflineCopy = {
  confirmed_at, name: "Team Nord", thread_name: null, valid_ms: 60_000, messages: [
    { id: "m1", role: "user", text: "<b>Hallo</b>", opening: false, recorded_at: null, truncated: false },
    { id: "m2", role: "assistant", text: saved, opening: true, recorded_at: confirmed_at, truncated: true },
  ],
};
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function show(data: unknown, pending = false) {
  const tab = slotTabs(session, {}).find(({ domain }) => domain === "transcript");
  if (!tab) throw Error("Reiter fehlt");
  const state: State = data === undefined ? {} : { domains: { transcript: data } };
  await act(async () => root.render(<tab.View session={{ ...session, pending }} state={state} busy={false} run={run} />));
}

const buttons = () => Array.from(container.querySelectorAll("button"));

async function press(label: string) {
  const found = buttons().find(row => row.textContent === label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

const operations = () => run.mock.calls.map(([action]) => action);
const operation = (value: unknown) => ({ action: "domain", domain: "transcript", operation: value });

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.useRealTimers();
  run.mockClear();
  vi.unstubAllGlobals();
});

describe("Einstellung der Offline-Kopie", () => {
  const off = () => ({ on: false, confirmed_at: null });

  it("schaltet nur nach der Rückfrage zu genau diesem Stand ein", async () => {
    await show(undefined);
    expect(run).not.toHaveBeenCalled();
    await press("Status anzeigen");
    expect(operations()).toEqual([operation({ op: "open" })]);
    run.mockClear();
    await show(off());
    await press("Einschalten");
    expect(container.textContent).toContain("Offline-Kopie für diese UIA einschalten?");
    await press("Abbrechen");
    expect(container.textContent).not.toContain("Offline-Kopie für diese UIA einschalten?");
    await press("Einschalten");
    // Eine neue Antwort beendet die Rückfrage.
    await show(off());
    expect(container.textContent).not.toContain("Offline-Kopie für diese UIA einschalten?");
    expect(run).not.toHaveBeenCalled();
    await press("Einschalten");
    await press("Einschalten");
    expect(operations()).toEqual([operation({ op: "set", on: true })]);
  });

  it("löscht auf Wunsch sofort, liest streng und sperrt bei einer offenen Nachricht", async () => {
    await show({ on: true, confirmed_at: null });
    expect(container.textContent).toContain("Für dieses Gespräch ist noch nichts gespeichert.");
    await press("Ausschalten und löschen");
    expect(operations()).toEqual([operation({ op: "set", on: false })]);
    await show({ on: false, confirmed_at });
    expect(container.textContent).toContain("Die Antwort konnte nicht gelesen werden.");
    await show({ on: true, confirmed_at }, true);
    expect(buttons()).toHaveLength(2);
    expect(buttons().every(row => row.disabled)).toBe(true);
    expect(run).toHaveBeenCalledTimes(1);
  });
});

describe("Gespeicherte Kopie", () => {
  it("zeigt fremden Text nur als Text, ohne Bedienelement und nur für ihre Frist", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    await act(async () => root.render(<OfflineCopyView copy={copy} />));
    expect(container.textContent).toContain("Das ist eine gespeicherte Kopie und nicht der aktuelle Stand.");
    expect(container.textContent).toContain("<b>Hallo</b>");
    expect(container.querySelector("b")).toBeNull();
    expect(container.textContent).toContain(saved);
    expect(container.textContent).toContain("Gekürzt");
    expect(container.querySelector("button, input, textarea, select, a, form")).toBeNull();
    await act(async () => { vi.advanceTimersByTime(60_000); });
    expect(container.textContent).toBe("Die gespeicherte Kopie wird nicht mehr angezeigt.");
  });

  it("liest nur eine vollständige Kopie", () => {
    const [first] = copy.messages;
    expect(readOfflineCopy(copy)).toEqual(copy);
    expect(readOfflineCopy(null)).toBeUndefined();
    for (const wrong of [
      { valid_ms: 0 }, { valid_ms: 900_001 }, { confirmed_at: "gestern" }, { name: "" },
      { messages: [{ ...first, role: "system" }] }, { messages: [first, first] },
      { messages: Array.from({ length: 9 }, (_, index) => ({ ...first, id: "m" + index })) },
    ]) expect(readOfflineCopy({ ...copy, ...wrong })).toBeUndefined();
  });
});

describe("Offline-Kopie in der Webansicht", () => {
  const view = {
    instance: "instance-a", name: "Team Nord", description: null, revision: "4", availability: "available",
    capabilities: ["discover", "read_conversation", "send_message"], unread: null,
    grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 120_000,
  };
  const managed = { ...session, domains: [], state: "ok", view };
  const offline = { state: "offline", csrf: session.csrf, selection: session.selection, pending: false };
  const section = () => container.querySelector('[aria-label="Offline-Kopie"]');

  /** The login works, then the host does not answer. `later` follows after that. */
  async function lose(...later: unknown[]) {
    const bodies: unknown[] = [{ ...managed, data: null }, { ...offline, offline_copy: copy }, ...later];
    const sent: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (_: string, init: RequestInit) => {
      const { command } = JSON.parse(String(init.body)) as { command: { action: string } };
      sent.push(command.action);
      return new Response(JSON.stringify({ data: bodies.shift() }));
    }));
    await act(async () => root.render(<AssistantWorkspace />));
    await press("Sitzung fortsetzen");
    expect(section()?.textContent).toContain(saved);
    expect(section()?.querySelector("button")).toBeNull();
    expect(container.querySelector("textarea")).toBeNull();
    return sent;
  }

  it.each([
    { reason: "zurückgezogene Kopie", body: offline },
    { reason: "unlesbare Kopie", body: { ...offline, offline_copy: { ...copy, valid_ms: 0 } } },
    { reason: "entzogener Zugriff", body: { state: "withdrawn" } },
  ])("entfernt die Kopie: $reason", async ({ body }) => {
    const sent = await lose(body);
    await press("Zugriff erneut prüfen");
    expect(section()).toBeNull();
    expect(container.textContent).not.toContain(saved);
    expect(sent).toEqual(["resume", "history", "resume"]);
  });

  it("zeigt die Kopie nicht bei einer anderen UIA", async () => {
    const other = { ...managed, selection: "4".repeat(64), view: { ...view, instance: "instance-b", name: "Team Süd" } };
    const sent = await lose({ ...other, data: null }, { ...other, data: {
      head: "3".repeat(64), older: null, messages: [{
        id: "b", role: "assistant", text: "Aus Team Süd", opening: false, truncated: false, more: null,
      }],
    } });
    await press("Zugriff erneut prüfen");
    expect(section()).toBeNull();
    expect(container.textContent).not.toContain(saved);
    expect(container.textContent).toContain("Aus Team Süd");
    expect(sent).toEqual(["resume", "history", "resume", "history"]);
  });
});
