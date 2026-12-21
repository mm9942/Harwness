import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";

import { AssistantWorkspace } from "../_components/AssistantWorkspace";

const token = "1".repeat(64);
const selection = "2".repeat(64);
const head = "3".repeat(64);
const view = {
  instance: "instance-a", name: "Team Nord", initials: "TN", description: null, revision: "4",
  availability: "available", capabilities: ["discover", "read_conversation", "configure", "manage_lifecycle"],
  unread: 2, inbox_supported: true,
};
const session = {
  state: "ok", view, selection, host: "trusted",
  csrf: token, expires_in: 899, pending: false, exportable: false, watching: false,
};
const history = {
  messages: [{ id: "m", role: "assistant", text: "vertraulich", opening: true, truncated: false, more: null }],
  head, older: null,
};
const response = (data: unknown) => new Response(JSON.stringify({ data }));
let root: Root | undefined;
let container: HTMLDivElement;

function render() {
  container = document.createElement("div");
  document.body.appendChild(container);
  const component = createRoot(container);
  root = component;
  act(() => component.render(<AssistantWorkspace />));
}

async function press(label: string) {
  const button = Array.from(container.querySelectorAll("button")).find(b => b.textContent?.includes(label));
  if (!button || button.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { button.click(); });
}

afterEach(() => {
  act(() => root?.unmount());
  root = undefined;
  container?.remove();
  vi.unstubAllGlobals();
  vi.useRealTimers();
});

describe("Gerätegebundene Webansicht", () => {
  it("bestätigt erst auf Wunsch den angezeigten Stand und leert die Ansicht bei Widerruf", async () => {
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...session, data: null }))
      .mockResolvedValueOnce(response({ ...session, data: history }))
      .mockResolvedValueOnce(response({ ...session, view: { ...view, unread: 0 }, data: { read: true } }))
      .mockResolvedValueOnce(response({ state: "withdrawn" }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(container.textContent).toContain("Team Nord");
    expect(container.textContent).toContain("2 ungelesen");
    expect(container.textContent).toContain("vertraulich");
    expect(container.querySelector("textarea")).toBeNull();
    await press("als gelesen markieren");
    const params = fetch.mock.calls[2]?.[1] as RequestInit;
    expect(JSON.parse(String(params.body))).toEqual({
      selection, command: { action: "mark_read", head },
    });
    expect(container.textContent).not.toContain("ungelesen");
    await press("Einstellungen");
    expect(container.textContent).toContain("Betrieb");
    expect(container.textContent).toContain("Freigegebene Modelle abrufen");
    await press("Freigegebene Modelle abrufen");
    expect(container.textContent).not.toContain("Team Nord");
    expect(container.textContent).not.toContain("vertraulich");
    expect(container.textContent).toContain("entzogen");
  });

  it("zeigt die ursprüngliche UTC-Zeit im Gespräch und entfernt sie beim Wechsel", async () => {
    const recorded_at = "2026-09-10T12:23:34.987654321Z";
    const data = { ...history, messages: [{ ...history.messages[0], recorded_at }] };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...session, data: null }))
      .mockResolvedValueOnce(response({ ...session, data }))
      .mockResolvedValueOnce(response({ ...session, view: null, selection: null, data: { items: [] } }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    const time = container.querySelector("time");
    expect(time?.dateTime).toBe(recorded_at);
    expect(time?.title).toBe(recorded_at);
    expect(time?.textContent).toBeTruthy();
    await press("UIA wechseln");
    expect(container.querySelector("time")).toBeNull();
    expect(container.textContent).not.toContain("vertraulich");
  });

  it("öffnet die letzte von 64 gleichnamigen UIAs nur über die gewählte Kennung", async () => {
    const items = Array.from({ length: 64 }, (_, index) => ({
      choice: index.toString(16).padStart(64, "0"),
      view: { ...view, instance: "uia-" + index, unread: null, inbox_supported: false, capabilities: ["discover"] },
    }));
    const directory = { ...session, selection: null, view: null };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...directory, data: null }))
      .mockResolvedValueOnce(response({ ...directory, data: { items } }))
      .mockResolvedValueOnce(response({ ...session, view: items.at(-1)?.view }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(container.querySelectorAll(".assistant-list li")).toHaveLength(64);
    expect(container.querySelector("input[type=search]")).toBeTruthy();
    await press("uia-63");
    const params = fetch.mock.calls[2]?.[1] as RequestInit;
    expect(JSON.parse(String(params.body))).toEqual({
      selection: null, command: { action: "select", choice: items[63]?.choice },
    });
    expect(container.querySelector(".assistant-list")).toBeNull();
    expect(container.textContent).toContain("uia-63");
  });

  it("entfernt die Ansicht bei Ablauf ohne einen weiteren Netzaufruf", async () => {
    vi.useFakeTimers();
    const granted = {
      ...session, permissions_supported: true, data: history,
      view: { ...view, grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 2_500 },
    };
    const fetch = vi.fn().mockImplementation(async () => response(granted));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(container.textContent).toContain("vertraulich");
    await press("Einstellungen");
    expect(container.textContent).toContain("Freigabe gültig bis");
    expect(container.textContent).toContain("Pausieren und fortsetzen");
    act(() => { vi.advanceTimersByTime(2_501); });
    expect(container.textContent).not.toContain("Team Nord");
    expect(container.textContent).toContain("abgelaufen");
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("stellt einen geschützten Beleg nur zur ausdrücklichen Abfrage wieder her und sendet nichts erneut", async () => {
    const current = {
      ...session, permissions_supported: true,
      view: { ...view, capabilities: [...view.capabilities, "send_message"],
        grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 60_000 },
    };
    const restored = { ...current, pending: true, restored: true };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...restored, data: null }))
      .mockResolvedValueOnce(response({ ...restored, data: history }))
      .mockResolvedValueOnce(response({ ...current, data: { delivery: "completed" } }))
      .mockResolvedValueOnce(response({ ...current, data: history }))
      .mockResolvedValueOnce(response({ state: "cleanup_failed" }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(fetch).toHaveBeenCalledTimes(2);
    expect(container.textContent).toContain("verschlüsselter Prüfbeleg");
    expect(container.querySelector("textarea")?.disabled).toBe(true);
    await press("Empfang prüfen");
    expect(JSON.parse(String(fetch.mock.calls[2]?.[1]?.body))).toEqual({
      selection, command: { action: "receipt", restart: false },
    });
    expect(container.textContent).not.toContain("verschlüsselter Prüfbeleg");
    expect(container.querySelector("textarea")?.disabled).toBe(false);
    expect(container.querySelector<HTMLInputElement>("input[type=checkbox]")?.checked).toBe(false);
    await press("Abmelden");
    expect(container.textContent).not.toContain("vertraulich");
    expect(container.textContent).toContain("Löschung der Prüfbelege nicht bestätigen");
    expect(fetch.mock.calls.map(call => JSON.parse(String(call[1]?.body)).command.action))
      .toEqual(["resume", "history", "receipt", "history", "logout"]);
  });

  it("bindet eine menschliche Speichervorschau und wiederholt keinen unklaren Schreibvorgang", async () => {
    const current = {
      ...session, permissions_supported: true,
      view: { ...view, capabilities: [...view.capabilities, "send_message"],
        grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 600_000 },
    };
    const listed = "7".repeat(64);
    const opened = "8".repeat(64);
    const review = "9".repeat(64);
    const access = { writable: true, valid_ms: 89_000 };
    const entry = {
      id: "gedanke", handle: listed, revision: "9007199254740993", title: "Testnotiz", excerpt: "Ein Satz",
      author: "owner", archived: false, pinned: true, protected: false, updated_at: "2026-03-01T12:05:00Z",
    };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...current, data: null }))
      .mockResolvedValueOnce(response({ ...current, data: history }))
      .mockResolvedValueOnce(response({ ...current, data: { ...access, status: "notes", rows: [entry], more: null } }))
      .mockResolvedValueOnce(response({ ...current, data: {
        ...access, status: "note", note: { ...entry, handle: opened }, text: "Ein Satz."
      } }))
      .mockResolvedValueOnce(response({ ...current, data: {
        ...access, status: "review", review, expected: entry.revision, id: entry.id, delete: false,
      } }))
      .mockResolvedValueOnce(response({ ...current, data: { status: "uncertain" } }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    await press("Notizbuch");
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Notizen abrufen");
    await press("Testnotiz");
    expect(container.textContent).toContain(entry.revision);
    await press("Bearbeiten");
    const text = "Ein geänderter Satz.";
    const input = container.querySelector("textarea");
    if (!input) throw Error("Texteingabe fehlt");
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(input, text);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await press("Speichern prüfen");
    expect(fetch).toHaveBeenCalledTimes(5);
    expect(JSON.parse(String(fetch.mock.calls[4]?.[1]?.body)).command.operation).toEqual({
      op: "preview_save", note: opened, text,
    });
    expect(container.querySelector("textarea")).toBeNull();
    expect(container.textContent).toContain(text);
    await press("Speichern bestätigen");
    expect(fetch).toHaveBeenCalledTimes(6);
    expect(JSON.parse(String(fetch.mock.calls[5]?.[1]?.body)).command.operation).toEqual({
      op: "save", review, text,
    });
    expect(container.textContent).not.toContain(text);
    expect(container.textContent).toContain("Bestätigung ausstehend");
  });

  it("holt die private Einrichtung nur auf Wunsch und zeigt die Grenzen der lokalen Prüfung", async () => {
    const current = {
      ...session, permissions_supported: true,
      view: { ...view, capabilities: [...view.capabilities, "send_message"],
        grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 60_000 },
    };
    const health = {
      observed_at: "2026-03-01T12:05:00Z", local_configuration_valid: true, auth_file_private: false,
      local_storage_ready: true, configured_model_available: true, configured_uia_installed: true,
    };
    const handoff = { handed_off_at: "2026-03-01T12:00:00Z", health };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...current, data: null }))
      .mockResolvedValueOnce(response({ ...current, data: history }))
      .mockResolvedValueOnce(response({ ...current, data: { status: "ready", handoff } }))
      .mockResolvedValueOnce(response({ ...current, data: { status: "ready", handoff: null } }))
      .mockResolvedValueOnce(response({ ...current, data: { status: "unavailable" } }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    await press("Einstellungen");
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Übergabe prüfen");
    expect(container.textContent).toContain("Lokale Momentaufnahme");
    expect(container.textContent).toContain("Anmeldedatei privatNein");
    expect(container.textContent).toContain("keine Auskunft");
    await press("Gespräch");
    await press("Einstellungen");
    expect(container.textContent).not.toContain("Lokale Momentaufnahme");
    await press("Übergabe prüfen");
    expect(container.textContent).toContain("Keine Einrichtung geteilt");
    await press("Übergabe prüfen");
    expect(container.textContent).not.toContain("Keine Einrichtung geteilt");
    expect(container.textContent).toContain("nicht verfügbar");
  });

  it("öffnet nur die frisch gebundene Originalfrage ohne Antwortaktion und entfernt sie bei Ablauf", async () => {
    vi.useFakeTimers();
    const current = {
      ...session, permissions_supported: true,
      view: { ...view, grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 60_000 },
    };
    const review = "b".repeat(64);
    const occurrence = {
      finding: "11111111-2222-4333-8444-555555555555", digest: "a".repeat(64), rule: "sensor-check",
      sentinel: "66666666-7777-4888-8999-aaaaaaaaaaaa", sequence: "9007199254740993",
    };
    const listing = {
      status: "ready", valid_ms: 20_000,
      rows: [{ ...occurrence, revision: "5", advice: "awaiting_owner", expires: 1900000000, review }],
    };
    const question = {
      ...occurrence, status: "original", revision: "19", sensor: "worker-pid", severity: "high",
      asked: 1800000000, expires: 1900000100, assignment_expires: 1900000000, valid_ms: 2_500,
    };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...current, data: null }))
      .mockResolvedValueOnce(response({ ...current, data: history }))
      .mockResolvedValueOnce(response({ ...current, data: listing }))
      .mockResolvedValueOnce(response({ ...current, data: { status: "changed" } }))
      .mockResolvedValueOnce(response({ ...current, data: listing }))
      .mockResolvedValueOnce(response({ ...current, data: question }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    await press("Sicherheit");
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Zuweisungen abrufen");
    expect(container.textContent).toContain("9007199254740993");
    expect(container.textContent).not.toContain("worker-pid");
    await press("Originalfrage öffnen");
    expect(JSON.parse(String(fetch.mock.calls[3]?.[1]?.body))).toEqual({
      selection, command: { action: "original_question", review },
    });
    expect(container.textContent).not.toContain(occurrence.finding);
    expect(container.textContent).toContain("nicht mehr aktuell");
    await press("Zuweisungen abrufen");
    await press("Originalfrage öffnen");
    expect(container.textContent).toContain("worker-pid");
    expect(container.textContent).toContain("Frage 19");
    expect(container.textContent).toContain("schreibgeschützt");
    expect(container.querySelector("form,textarea,select")).toBeNull();
    act(() => { vi.advanceTimersByTime(2_501); });
    expect(container.textContent).not.toContain("worker-pid");
    expect(container.textContent).not.toContain(occurrence.finding);
    expect(fetch).toHaveBeenCalledTimes(6);
  });

  it("öffnet Diagnose ohne UIA-Entdeckung und trennt Abo und Erfassung", async () => {
    const base = { ...session, selection: null, view: null };
    const key = "a".repeat(64);
    const endpoints = [{ key, node: "phone", kind: "android", domain: "stream", seconds: 90, capture: true }];
    const inspection = {
      key, cursor: "9007199254740993", gap: true, dropped: "7", events: [], subscribed: true, capturing: true,
      proposal: null, receipt: { seconds: 20, state: "active" }, state: null, status: null, session: null,
    };
    const panel = { endpoints, invitation: null, inspection };
    const fetch = vi.fn()
      .mockResolvedValueOnce(response({ ...base, data: null }))
      .mockResolvedValueOnce(response({ ...base, data: { ...panel, inspection: null } }))
      .mockResolvedValueOnce(response({ ...base, data: panel }))
      .mockResolvedValueOnce(response({ ...base, data: { ...panel, inspection: { ...inspection, subscribed: false } } }))
      .mockResolvedValueOnce(response({ state: "withdrawn" }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Gerätediagnose");
    await press("Sitzung fortsetzen");
    expect(JSON.parse(String(fetch.mock.calls[1]?.[1]?.body)).command.action).toBe("endpoints");
    await press("phone");
    expect(container.textContent).toContain("9007199254740993");
    expect(container.textContent).toContain("Lücke");
    await press("Abo beenden");
    expect(JSON.parse(String(fetch.mock.calls[3]?.[1]?.body)).command).toEqual({
      action: "endpoint", target: key, operation: { op: "unsubscribe" },
    });
    expect(container.textContent).toContain("Erfassung stoppen");
    await press("Erfassung stoppen");
    expect(container.textContent).not.toContain("phone");
  });
});
