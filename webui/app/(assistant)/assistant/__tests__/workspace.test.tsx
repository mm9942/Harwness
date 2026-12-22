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

const managed = {
  ...session, permissions_supported: true,
  view: { ...view, capabilities: ["discover", "read_conversation", "send_message"],
    grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 120_000 },
};
function manageResponses(...bodies: unknown[]) {
  const fetch = vi.fn();
  for (const data of [null, history, ...bodies]) fetch.mockResolvedValueOnce(response({ ...managed, data }));
  vi.stubGlobal("fetch", fetch);
  return fetch;
}

function choice(label: "Zweck" | "Einschränkung") {
  const field = Array.from(container.querySelectorAll("label")).find(row => row.textContent?.startsWith(label));
  const select = field?.querySelector("select");
  if (!select) throw Error("Auswahl fehlt: " + label);
  return select;
}

function choose(label: "Zweck" | "Einschränkung", value: string) {
  const select = choice(label);
  act(() => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function composer() {
  const input = container.querySelector("textarea");
  if (!input) throw Error("Texteingabe fehlt");
  return input;
}

function write(text: string) {
  const input = composer();
  act(() => {
    Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

describe("Gerätegebundene Webansicht", () => {
  it("übernimmt nur einen ausdrücklich bestätigten vollständigen Gesprächsbeitrag in das Notizbuch", async () => {
    const review = "b".repeat(64), id = "turn-" + "c".repeat(64);
    const fetch = manageResponses({
      status: "suggestion", id, text: history.messages[0]?.text, turn: "m", review, writable: true, valid_ms: 60_000,
    }, { status: "saved", id, revision: "1", current: "1", replay: false, deleted: false });
    render();
    await press("Sitzung fortsetzen");
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Als Notiz vormerken");
    expect(container.textContent).toContain("Gesprächsbeitrag als neue Notiz");
    expect(container.textContent).toContain("vertraulich");
    expect(fetch).toHaveBeenCalledTimes(3);
    expect(JSON.parse(String(fetch.mock.calls[2]?.[1]?.body))).toEqual({
      selection, command: { action: "notebook", operation: { op: "suggest", head, turn: "m" } },
    });
    await press("Als neue Notiz speichern");
    expect(JSON.parse(String(fetch.mock.calls[3]?.[1]?.body))).toEqual({
      selection, command: { action: "notebook", operation: { op: "confirm_suggestion", review } },
    });
    expect(container.textContent).toContain("gespeichert");
    expect(container.textContent).not.toContain("vertraulich");
  });

  it("bereitet lokale Dateiverweise ohne Upload vor und sendet nur nach Einfügung und Senden", async () => {
    const fetch = manageResponses({ delivery: "completed" }, history);
    vi.stubGlobal("isSecureContext", true);
    vi.stubGlobal("crypto", { subtle: { digest: async () => new Uint8Array(32).buffer } });
    render();
    await press("Sitzung fortsetzen");
    const picker = container.querySelector<HTMLInputElement>("input[type=file]");
    const panel = container.querySelector<HTMLDetailsElement>(".assistant-document");
    const composer = container.querySelector<HTMLTextAreaElement>("textarea");
    if (!picker || !panel || !composer) throw Error("Dokumentauswahl fehlt");
    expect(picker.closest("form")).toBeNull();
    expect(panel.querySelector("select")?.value).toBe("file");
    const bytes = new TextEncoder().encode("private text");
    const file = { name: "private-name.txt", size: bytes.length, arrayBuffer: async () => bytes.slice().buffer };
    Object.defineProperty(picker, "files", { configurable: true, value: { item: () => file } });
    await act(async () => {
      panel.open = true;
      picker.dispatchEvent(new Event("change", { bubbles: true }));
    });
    const literal = "[Local file · 12 bytes · SHA-256 " + "0".repeat(64)
      + "]\nReference only. File contents stay on this device.";
    expect(panel.textContent).toContain(literal);
    expect(panel.textContent).not.toContain("private");
    expect(composer.value).toBe("");
    await press("In Nachricht übernehmen");
    expect(composer.value).toBe(literal);
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Senden");
    expect(JSON.parse(String(fetch.mock.calls[2]?.[1]?.body))).toEqual({
      selection, command: { action: "send", text: literal, head },
    });
    expect(JSON.stringify(fetch.mock.calls)).not.toContain("private");
  });

  it("fordert vor Aktivierung der Hinweise die unabhängige Gerätebestätigung an", async () => {
    const review = "c".repeat(64), secret = "d".repeat(64);
    const fetch = manageResponses({
      status: "outreach", revision: "4", enabled: false, paused_until: null, contacts: [],
      watching: false, can_watch: true, checked_at: "2026-03-26T14:00:00Z", writable: true, valid_ms: 60_000,
    }, { status: "review", review, fingerprint: head, device: true, valid_ms: 50_000 },
    { status: "applied", revision: "5" });
    render();
    await press("Sitzung fortsetzen");
    await press("Verwaltung");
    await press("Kontakte und Hinweise");
    expect(container.textContent).not.toContain("Beenden prüfen");
    await press("Hinweise einschalten");
    expect(fetch).toHaveBeenCalledTimes(4);
    expect(container.textContent).toContain("--step-up " + review);
    const code = container.querySelector<HTMLInputElement>("input[type=password]");
    if (!code) throw Error("Gerätebestätigung fehlt");
    code.value = secret;
    await press("Änderung bestätigen");
    const request = fetch.mock.calls[4]?.[1] as RequestInit;
    expect(JSON.parse(String(request.body))).toEqual({
      selection, command: { action: "manage", operation: {
        op: "apply", review, change: { kind: "watch_inbox", enabled: true },
      } },
    });
    expect(new Headers(request.headers).get("x-harw-assistant-code")).toBe(secret);
    expect(String(request.body)).not.toContain(secret);
    expect(container.textContent).not.toContain(secret);
    expect(container.textContent).toContain("Änderung gespeichert");
  });

  it("erinnert im Vordergrund ohne Lesebestätigung und nur für den frischen Zeitrahmen", async () => {
    vi.useFakeTimers();
    const fetch = vi.fn().mockResolvedValueOnce(response({ ...managed, data: null }))
      .mockResolvedValueOnce(response({ ...managed, inbox_alert_ms: 3_000, data: history }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(container.textContent).toContain("Neue ungelesene Nachricht");
    act(() => { vi.advanceTimersByTime(3_100); });
    expect(container.textContent).not.toContain("Neue ungelesene Nachricht");
    expect(container.textContent).toContain("2 ungelesen");
    expect(fetch).toHaveBeenCalledTimes(2);
  });

  it("überträgt nur den geöffneten Notizverweis in die separat freigegebene Terminansicht", async () => {
    const note = {
      id: "ideas", title: "Testnotiz", revision: "12", author: "owner", protected: false, archived: false, pinned: false,
      excerpt: "Ein Satz.", handle: "b".repeat(64), updated_at: "2026-03-26T11:00:00Z",
    };
    const opened = "c".repeat(64);
    const access = { valid_ms: 60_000, writable: false };
    const fetch = manageResponses(
      { ...access, status: "notes", rows: [note], more: null },
      { ...access, status: "note", note: { ...note, handle: opened }, text: "Ein Satz." },
      { ...access, status: "scheduling", writable: true, checked_at: "2026-03-26T11:00:00Z",
        expires_at: "2026-04-04T11:00:00Z", note: { id: note.id, revision: note.revision }, more: null, rows: [{
          id: "reserved", revision: "12", handle: "d".repeat(64), busy: true, status: "scheduled", kind: "reminder",
          time_zone: "UTC", next_due: "2026-04-01T10:00:00Z", expires_at: "2026-04-02T10:00:00Z",
          runs: 0, last_run_at: null, last_change: null,
        }] },
    );
    render();
    await press("Sitzung fortsetzen");
    await press("Notizbuch");
    await press("Notizen abrufen");
    await press("Testnotiz");
    expect(container.textContent).not.toContain("Bearbeiten");
    await press("Als Erinnerung planen");
    expect(JSON.parse(String(fetch.mock.calls[4]?.[1]?.body))).toEqual({
      selection, command: { action: "manage", operation: { op: "scheduling", note: opened } },
    });
    expect(container.textContent).toContain("Einmalige Erinnerung");
    expect(container.textContent).toContain("Änderungen sind gesperrt");
    expect(container.textContent).not.toContain("Abbruch prüfen");
    expect(container.textContent).not.toContain("Ein Satz.");
  });

  it("sendet nur die zweimal bestätigte Lernentscheidung und nie einen Rohtext", async () => {
    const handle = "c".repeat(64), review = "d".repeat(64);
    const fetch = manageResponses({
      status: "learning", revision: "4", writable: true, valid_ms: 60_000,
      rows: [{ handle, field: "interests", scope: "instance", value: "art", prior: "music", correction: true }],
    }, { status: "review", review, fingerprint: head, device: false, valid_ms: 50_000 },
    { status: "applied", revision: "5" });
    render();
    await press("Sitzung fortsetzen");
    await press("Verwaltung");
    expect(fetch).toHaveBeenCalledTimes(2);
    await press("Lernvorschläge");
    expect(container.textContent).toContain("Kunst");
    expect(container.textContent).toContain("Musik");
    await press("Übernahme prüfen");
    const change = { kind: "learn", proposal: handle, accept: true };
    expect(JSON.parse(String(fetch.mock.calls[3]?.[1]?.body)).command).toEqual({
      action: "manage", operation: { op: "preview", change },
    });
    expect(container.textContent).not.toContain(review);
    expect(fetch).toHaveBeenCalledTimes(4);
    await press("Jetzt bestätigen");
    expect(JSON.parse(String(fetch.mock.calls[4]?.[1]?.body))).toEqual({
      selection, command: { action: "manage", operation: { op: "apply", review, change } },
    });
    expect(container.textContent).toContain("Änderung gespeichert");
    expect(container.textContent).not.toContain("Kunst");
  });

  it("zieht ein Recht ohne Textzugriff erst nach Gerätebestätigung zurück und verwirft abgelaufene Vorschauen", async () => {
    vi.useFakeTimers();
    const handle = "c".repeat(64), review = "d".repeat(64);
    const scope = {
      writable: true, valid_ms: 40_000,
      access: { view: false, save: false, forget: false, select: false, revoke: true },
    };
    const fetch = manageResponses({
      ...scope, status: "memory", partial: true, can_select: false, revision: "4",
      sources: [{ space: "ideas", project: false, handle: head, writable: false, online: true, read: true, write: false, shared: true }],
    }, {
      ...scope, status: "facts", partial: true, rows: [{
        handle, space: "ideas", project: false, fact: "painting", revision: "41", read_revision: "43", updated: "2026-03-26T14:00:00Z",
        inference: true, inference_revision: "9007199254740995", outreach: false, outreach_revision: null, can_save: false,
      }], more: null,
    }, { status: "review", review, fingerprint: head, device: true, valid_ms: 5_000 });
    render();
    await press("Sitzung fortsetzen");
    await press("Verwaltung");
    await press("Gedächtnis");
    expect(container.textContent).toContain("Nur Metadaten");
    expect(container.textContent).toContain("Ansicht ist unvollständig");
    await press("Suchen");
    expect(container.textContent).toContain("Ansicht ist unvollständig");
    expect(container.textContent).not.toContain("Eintrag öffnen");
    expect(container.textContent).not.toContain("Kontaktaufnahme entziehen");
    expect(container.textContent).not.toContain("Löschung prüfen");
    await press("Modellnutzung entziehen");
    expect(JSON.parse(String(fetch.mock.calls[4]?.[1]?.body)).command.operation).toEqual({
      op: "preview", change: { kind: "revoke", handle, right: "inference" },
    });
    expect(container.textContent).toContain("9007199254740995");
    expect(container.textContent).toContain("--step-up " + review);
    expect(container.querySelector("input[type=password]")).toBeTruthy();
    expect(container.textContent).not.toContain("Jetzt bestätigen");
    act(() => { vi.advanceTimersByTime(5_100); });
    expect(container.textContent).toContain("abgelaufen");
    expect(container.textContent).not.toContain("painting");
    expect(container.querySelector("input[type=password]")).toBeNull();
    expect(fetch).toHaveBeenCalledTimes(5);
  });

  it("zeigt einen freigegebenen Plan ohne Ausführung und entfernt ihn beim Ansichtswechsel", async () => {
    const fetch = manageResponses({
      status: "planning", valid_ms: 60_000, writable: false, goal: null, more: null, offset: 0,
      plan: { id: "c".repeat(16), revision: "3", statement: "Gemüsegarten", total: 1, completed: 0 },
      tasks: [{ id: "a".repeat(16), handle: head, status: "ready", objective: "Samen auswaehlen", can_edit: false, can_block: false }],
    });
    render();
    await press("Sitzung fortsetzen");
    await press("Verwaltung");
    await press("Ziele und Plan");
    expect(container.textContent).toContain("Gemüsegarten");
    expect(container.textContent).toContain("Samen auswaehlen");
    expect(container.textContent).not.toContain("Sperre prüfen");
    expect(container.textContent).not.toContain("Änderung prüfen");
    await press("Gespräch");
    await press("Verwaltung");
    expect(container.textContent).not.toContain("Gemüsegarten");
    expect(fetch).toHaveBeenCalledTimes(3);
  });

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

  it("liest ausschließlich freigegebene Kontextzähler auf Wunsch und löscht sie rechtzeitig", async () => {
    vi.useFakeTimers();
    const login = { ...session, expires_in: 100, selection: null, view: null, context_only: true };
    const data = {
      session: "creator-session", valid_ms: 1000, observation: {
        round: { used_tokens: "7", window_tokens: "100", history_items_dropped: "1", diagnostics: null },
        compaction: null, prompt: "private prompt",
      },
    };
    const fetch = vi.fn().mockResolvedValueOnce(response(login)).mockResolvedValueOnce(response({ ...login, data }));
    vi.stubGlobal("fetch", fetch);
    render();
    await press("Sitzung fortsetzen");
    expect(fetch).toHaveBeenCalledTimes(1);
    expect(container.textContent).not.toContain("Posteingang");
    expect(container.textContent).not.toContain("Gerätediagnose");
    await press("Messwerte abrufen");
    expect(container.textContent).toContain("creator-session");
    expect(container.textContent).toContain("Belegte Tokens");
    expect(container.textContent).not.toContain("private prompt");
    const params = fetch.mock.calls[1]?.[1] as RequestInit;
    expect(JSON.parse(String(params.body))).toEqual({ selection: null, command: { action: "session_context" } });
    act(() => { vi.advanceTimersByTime(31_000); });
    expect(container.textContent).not.toContain("creator-session");
    expect(fetch).toHaveBeenCalledTimes(2);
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

  it("sendet Zweck und Einschränkung mit und zeigt das Angewendete nur zur neuesten Antwort", async () => {
    const newer = { ...history, messages: [...history.messages, { ...history.messages[0], id: "n", text: "zweite Antwort", opening: false }] };
    const fetch = manageResponses(
      { delivery: "completed", turn: { purposes: ["converse", "research"], restriction: "discuss_only" } },
      history, history, newer,
    );
    render();
    await press("Sitzung fortsetzen");
    choose("Zweck", "research");
    choose("Einschränkung", "discuss_only");
    write("Welche Quellen gibt es?");
    await press("Senden");
    expect(JSON.parse(String(fetch.mock.calls[2]?.[1]?.body))).toEqual({
      selection, command: {
        action: "send", text: "Welche Quellen gibt es?", head, purpose: "research", restriction: "discuss_only",
      },
    });
    const applied = "Angewendet: Gespräch, Recherchieren · Nur besprechen";
    expect(container.textContent).toContain(applied);
    expect(choice("Zweck").value).toBe("research");
    expect(choice("Einschränkung").value).toBe("discuss_only");
    await press("Neueste laden");
    expect(container.textContent).toContain(applied);
    await press("Neueste laden");
    expect(container.textContent).toContain("zweite Antwort");
    expect(container.textContent).not.toContain("Angewendet");
  });

  it("lässt die Anfrage ohne Auswahl unverändert", async () => {
    const fetch = manageResponses({ delivery: "completed" }, history);
    render();
    await press("Sitzung fortsetzen");
    write("Guten Morgen");
    await press("Senden");
    expect(JSON.parse(String(fetch.mock.calls[2]?.[1]?.body))).toEqual({
      selection, command: { action: "send", text: "Guten Morgen", head },
    });
    expect(container.textContent).toContain("Nachricht und Antwort sind gespeichert.");
    expect(container.textContent).not.toContain("Angewendet");
  });

  it("gibt den Text zurück, wenn der Dienst die Auswahl nicht anwendet, und sendet nichts erneut", async () => {
    const fetch = manageResponses({ delivery: "choice_unsupported" }, history);
    render();
    await press("Sitzung fortsetzen");
    choose("Einschränkung", "no_tools");
    write("Nur eine Idee");
    await press("Senden");
    expect(container.textContent).toContain("Es wurde nichts gesendet");
    expect(composer().value).toBe("");
    expect(fetch).toHaveBeenCalledTimes(4);
    await press("Nicht gesendeten Text übernehmen");
    expect(composer().value).toBe("Nur eine Idee");
    expect(choice("Einschränkung").value).toBe("no_tools");
    expect(fetch.mock.calls.map(call => JSON.parse(String(call[1]?.body)).command.action))
      .toEqual(["resume", "history", "send", "history"]);
  });

  it("behält die bestätigte Zustellung bei einer unlesbaren Angabe zur Auswahl", async () => {
    manageResponses({ delivery: "completed", turn: { purposes: "x" } }, history);
    render();
    await press("Sitzung fortsetzen");
    choose("Zweck", "plan");
    write("Plane den Tag");
    await press("Senden");
    expect(container.textContent).toContain("Nachricht und Antwort sind gespeichert.");
    expect(container.textContent).not.toContain("Angewendet");
  });
});
