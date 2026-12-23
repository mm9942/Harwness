// Projekte mit eigenem Gedächtnis: Die Seite nennt nur IDs aus der letzten
// Liste, und ein leeres Gedächtnis beginnt erst nach einer Rückfrage.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { isProjectThread, readProjects, showThread, type Project, type Projects, type Session, type Threads } from "@/lib/assistant";
import { SlotHeaders, slotTabs } from "..";
import { AssistantWorkspace } from "../../AssistantWorkspace";
import type { State } from "../../useAssistant";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["projects"],
};
const threadOf = (n: number) => "project-" + String(n).repeat(64);
function project(n: number, change: Partial<Project> = {}): Project {
  const state = change.state ?? "isolated";
  return { project: String(n).repeat(32), thread: threadOf(n), label: "Projekt " + n, state,
    settings: state === "isolated" ? { read_general: false, read_projects: false } : null, pending: false, ...change };
}
function list(rows: Project[] | null, change: Partial<Projects> = {}): Projects {
  return { known: true, writable: true, rows, orphaned: false, ...change };
}
const inside = (n: number): Threads => ({ writable: false, current: threadOf(n), rows: [] });
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function show(state: State, current: Session = session) {
  await act(async () => root.render(<SlotHeaders session={current} state={state} busy={false} run={run} />));
}

function button(label: string) {
  return Array.from(container.querySelectorAll("button")).find(row => row.textContent === label);
}

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

const operations = () => run.mock.calls.map(([action]) => action);
const operation = (value: unknown) => ({ action: "domain", domain: "projects", operation: value });

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  run.mockClear();
  vi.unstubAllGlobals();
});

describe("Projekte mit eigenem Gedächtnis", () => {
  it("zeigt ohne die Funktion und vor der ersten Antwort nichts an", async () => {
    await show({ projects: list([project(1)]) }, { ...session, domains: [] });
    expect(container.childNodes).toHaveLength(0);
    await show({});
    expect(container.childNodes).toHaveLength(0);
    await show({ projects: { known: false, writable: false, rows: null, orphaned: false, outcome: "unavailable" } });
    expect(container.childNodes).toHaveLength(0);
    expect(run).not.toHaveBeenCalled();
  });

  it("nennt jeden Zustand und öffnet nur ein nutzbares Projekt", async () => {
    await show({ projects: list([project(1), project(2, { state: "locked" }), project(3, { state: "deleting" }),
      project(4, { state: "deleted" }), project(5, { state: "unavailable" }), project(6, { state: "unknown" })]) });
    await press("Projekte");
    expect(operations()).toEqual([operation({ op: "list" })]);
    const rows = Array.from(container.querySelectorAll("li")).map(row => row.textContent);
    ["Eigenes Gedächtnis", "Gesperrt", "Wird gelöscht", "Gedächtnis gelöscht", "Gerade nicht prüfbar", "Zustand unbekannt"]
      .forEach((label, index) => expect(rows[index]).toContain("Projekt " + (index + 1) + " · " + label));
    expect(rows.filter(row => row?.includes("Öffnen"))).toHaveLength(1);
    expect(rows.filter(row => row?.includes("Mit leerem Gedächtnis beginnen"))).toHaveLength(1);
    expect(rows.map(row => !!row?.includes("Lesen"))).toEqual([false, false, false, true, false, false]);
    expect(container.textContent).toContain("Neue Projekte legst du im Terminal oder auf dem Telefon an.");
    run.mockClear();
    await press("Öffnen");
    expect(operations()).toEqual([operation({ op: "open", project: project(1).project })]);
    expect(button("Projekte")?.getAttribute("aria-expanded")).toBe("false");
  });

  it("unterscheidet eine leere von einer unbekannten Liste", async () => {
    await show({ projects: list([]) });
    await press("Projekte");
    expect(container.textContent).toContain("Hier gibt es noch kein isoliertes Projekt");
    await show({ projects: list(null) });
    expect(container.textContent).toContain("Die Projekte sind gerade nicht lesbar.");
    expect(container.textContent).not.toContain("noch kein isoliertes Projekt");
  });

  it("beginnt ein leeres Gedächtnis nur nach der Rückfrage und nur einmal", async () => {
    await show({ projects: list([project(4, { state: "deleted" })]) });
    await press("Projekte");
    run.mockClear();
    await press("Mit leerem Gedächtnis beginnen");
    expect(container.textContent).toContain("„Projekt 4“ mit leerem Gedächtnis beginnen?");
    await press("Abbrechen");
    expect(run).not.toHaveBeenCalled();
    await press("Mit leerem Gedächtnis beginnen");
    await press("Beginnen");
    expect(operations()).toEqual([operation({ op: "start_empty", project: project(4).project })]);
    expect(button("Beginnen")).toBeUndefined();
  });

  it("öffnet den Verlauf eines gelöschten Gedächtnisses auch auf einem lesenden Gerät", async () => {
    const projects = list([project(4, { state: "deleted" })], { writable: false });
    await show({ projects });
    await press("Projekte");
    run.mockClear();
    await press("Lesen");
    expect(operations()).toEqual([operation({ op: "open", project: project(4).project })]);
    expect(button("Projekte")?.getAttribute("aria-expanded")).toBe("false");
    // Das gezeigte Gespräch wird nicht noch einmal angeboten.
    await show({ threads: inside(4), projects });
    await press("Projekte");
    expect(container.textContent).toContain("Gedächtnis gelöscht · Geöffnet");
    expect(button("Lesen")).toBeUndefined();
  });

  it("bietet einem lesenden Gerät keine Änderung an", async () => {
    await show({ projects: list([project(1), project(4, { state: "deleted" })], { writable: false }) });
    await press("Projekte");
    expect(button("Öffnen")).toBeUndefined();
    expect(button("Mit leerem Gedächtnis beginnen")).toBeUndefined();
    expect(button("Lesen")).toBeDefined();
    expect(container.textContent).toContain("Dieses Gerät darf Projekte nur ansehen.");
  });

  it("nennt im geöffneten Projekt den Zugriff und führt zurück", async () => {
    const settings = { read_general: true, read_projects: true };
    await show({ threads: inside(1), projects: list([project(1, { settings })]) });
    expect(container.querySelector("strong")?.textContent).toBe("Projekt 1");
    expect(container.textContent).toContain("Eigenes Gedächtnis · Liest: Allgemeines Wissen · Liest: Andere Projekte");
    expect(container.textContent).toContain("Nutze die allgemeine Unterhaltung.");
    await press("Projekt verlassen");
    expect(operations()).toEqual([operation({ op: "leave" })]);
    await show({ threads: inside(1), projects: list([project(1)]) });
    expect(container.textContent).not.toContain("Liest:");
    // Auch ohne Liste bleibt der Rückweg.
    await show({ threads: inside(1) });
    expect(container.querySelector("strong")?.textContent).toBe("Unbekanntes Projekt");
    expect(button("Projekt verlassen")).toBeDefined();
  });

  it("entfernt einen offenen Beleg auch bei einem gesperrten oder fehlenden Projekt", async () => {
    await show({ threads: inside(1), projects: list([project(1)]) }, { ...session, pending: true });
    await press("Beleg entfernen");
    await show({ projects: list([project(2, { state: "locked", pending: true })]) });
    await press("Projekte");
    expect(container.textContent).toContain("Gesperrt · Empfang offen");
    await press("Beleg entfernen");
    await show({ projects: list([], { orphaned: true }) });
    await press("Beleg entfernen");
    expect(operations().filter(action => JSON.stringify(action).includes("acknowledge"))).toEqual([
      operation({ op: "acknowledge", project: project(1).project }),
      operation({ op: "acknowledge", project: project(2).project }),
      operation({ op: "acknowledge", project: null }),
    ]);
  });

  it("nennt den Ausgang und erfindet für ein unbekanntes Wort keinen", async () => {
    await show({ projects: list([], { outcome: "closed" }) });
    expect(container.querySelector("[role=status]")?.textContent)
      .toBe("Das Projekt ist gerade nicht verfügbar. Du bist wieder im vorherigen Gespräch.");
    await show({ projects: list([], { outcome: "toString" }) });
    expect(container.querySelector("[role=status]")?.textContent).toContain("unbekannte Antwort");
  });

  it("blendet im Projekt die Gespräche und die Offline-Kopie aus", async () => {
    const current: Session = { ...session, domains: ["threads", "transcript", "projects"] };
    const rows = [{ thread: null, name: null, created_at: null, archived: false, pending: false }];
    const main: State = { threads: { writable: true, current: null, rows }, projects: list([project(1)]) };
    const opened: State = { ...main, threads: { writable: true, current: threadOf(1), rows } };
    await show(main, current);
    expect(button("Gespräche")).toBeDefined();
    await show(opened, current);
    expect(button("Gespräche")).toBeUndefined();
    expect(button("Projekt verlassen")).toBeDefined();
    expect(slotTabs(current, main).map(({ domain }) => domain)).toContain("transcript");
    expect(slotTabs(current, opened).map(({ domain }) => domain)).not.toContain("transcript");
  });
});

describe("Antworten der Brücke", () => {
  const view = (change: object = {}) => ({ status: "view", writable: true, current: null, rows: [project(1)],
    orphaned: false, outcome: null, ...change });

  it("erkennt nur die genaue Form eines Projektgesprächs", () => {
    expect(isProjectThread(threadOf(1))).toBe(true);
    for (const other of [null, undefined, "", "house", threadOf(1) + "1", threadOf(1).slice(0, -1), "project-" + "A".repeat(64)]) {
      expect(isProjectThread(other)).toBe(false);
    }
  });

  it("liest Listen streng und hält Unbekanntes von Leerem getrennt", () => {
    expect(readProjects(view())).toEqual({ projects: list([project(1)]), current: null });
    expect(readProjects(view({ rows: null, outcome: "too_many" })).projects).toEqual(list(null, { outcome: "too_many" }));
    expect(readProjects(view({ rows: [] })).projects?.rows).toEqual([]);
    expect(readProjects(view({ rows: [{ ...project(1), state: "newer", settings: null }] })).projects?.rows?.[0]?.state).toBe("unknown");
    expect(readProjects({ status: "unsupported", current: "house" })).toEqual({ current: "house" });
    expect(readProjects({ status: "unavailable", current: threadOf(1) })).toEqual({ current: threadOf(1),
      projects: { known: false, writable: false, rows: null, orphaned: false, outcome: "unavailable" } });
    expect(readProjects({ status: "unavailable", current: null }, list([project(1)])).projects?.rows).toHaveLength(1);
    for (const wrong of [
      { status: "newer" }, { current: "" }, { current: undefined }, { writable: null }, { orphaned: undefined }, { rows: undefined },
      { rows: [project(1), project(1)] }, { rows: [{ ...project(1), thread: "house" }] },
      { rows: [{ ...project(1), settings: null }] }, { rows: [{ ...project(1), label: "" }] },
      { rows: [{ ...project(1), state: "locked" }] }, { rows: [{ ...project(1), pending: undefined }] },
      { rows: Array.from({ length: 65 }, () => project(1)) },
    ]) expect(() => readProjects(view(wrong))).toThrow();
  });

  it("führt das gezeigte Gespräch mit, auch ohne Liste der Gespräche", () => {
    const rows = [{ thread: null, name: null, created_at: null, archived: false, pending: false }];
    const threads: Threads = { writable: true, current: null, rows, outcome: "renamed" };
    expect(showThread(threads, null)).toBe(threads);
    expect(showThread(threads, threadOf(1))).toEqual({ writable: true, current: threadOf(1), rows });
    expect(showThread(undefined, null)).toBeUndefined();
    expect(showThread(undefined, threadOf(1))).toEqual(inside(1));
    expect(showThread(inside(1), threadOf(2))).toEqual(inside(2));
    expect(showThread(inside(1), null)).toBeUndefined();
  });
});

describe("Projekt in der Webansicht", () => {
  const head = "3".repeat(64);
  const managed = { ...session, state: "ok", view: {
    instance: "instance-a", name: "Team Nord", description: null, revision: "4", availability: "available",
    capabilities: ["discover", "read_conversation", "send_message"], unread: null,
    grant_expires_at: "2030-01-01T10:00:00Z", grant_ms: 120_000,
  } };

  /** A bridge with one project. `closed` answers the history without it. */
  function bridge(change: Partial<Project> = {}) {
    const host = { current: null as string | null, closed: false, waiting: false };
    const sent: string[] = [];
    vi.stubGlobal("fetch", vi.fn(async (_: string, init: RequestInit) => {
      const { command } = JSON.parse(String(init.body)) as { command: { action: string; operation?: { op: string } } };
      const op = command.operation?.op;
      sent.push(op ?? command.action);
      let data: unknown = null;
      if (command.action === "domain") {
        if (op === "open") host.current = threadOf(1);
        if (op === "leave") host.current = null;
        data = { status: "view", writable: true, current: host.current, rows: [project(1, change)], orphaned: false,
          outcome: op === "open" ? "opened" : null };
      } else if (command.action === "history") {
        if (host.closed) host.current = null;
        data = { head, older: null, thread: host.current, messages: [{ id: host.current ?? "main", role: "assistant",
          text: host.current ? "Aus dem Projekt" : "Aus dem Hauptgespräch", opening: false, truncated: false, more: null }] };
      }
      return new Response(JSON.stringify({ data: { ...managed, waiting: host.waiting, data } }));
    }));
    return { host, sent };
  }

  function write(text: string) {
    const input = container.querySelector("textarea")!;
    act(() => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(input, text);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  }
  const draft = () => container.querySelector("textarea")?.value;

  it("hält Verlauf und Entwurf beim Öffnen und Verlassen auseinander", async () => {
    const { sent } = bridge();
    await act(async () => root.render(<AssistantWorkspace />));
    await press("Sitzung fortsetzen");
    // Die Projekte werden nach der Anmeldung genau einmal erfragt.
    expect(sent).toEqual(["resume", "history", "list"]);
    write("Entwurf im Hauptgespräch");
    await press("Projekte");
    await press("Öffnen");
    expect(sent.slice(3)).toEqual(["list", "open", "history"]);
    expect(container.textContent).toContain("Aus dem Projekt");
    expect(container.textContent).not.toContain("Aus dem Hauptgespräch");
    expect(container.querySelector("strong")?.textContent).toBe("Projekt 1");
    expect(draft()).toBe("");
    await press("Projekt verlassen");
    expect(sent.slice(6)).toEqual(["leave", "history"]);
    expect(container.textContent).toContain("Aus dem Hauptgespräch");
    expect(draft()).toBe("Entwurf im Hauptgespräch");
  });

  it("zeigt ein gelöschtes Projekt nur zum Lesen", async () => {
    const { sent } = bridge({ state: "deleted" });
    await act(async () => root.render(<AssistantWorkspace />));
    await press("Sitzung fortsetzen");
    expect(button("Als Notiz vormerken")).toBeDefined();
    await press("Projekte");
    await press("Lesen");
    expect(sent.slice(3)).toEqual(["list", "open", "history"]);
    expect(container.textContent).toContain("Aus dem Projekt");
    expect(container.querySelector("textarea")?.disabled).toBe(true);
    expect(button("Als Notiz vormerken")).toBeUndefined();
    await press("Projekt verlassen");
    expect(container.textContent).toContain("Aus dem Hauptgespräch");
    expect(container.querySelector("textarea")?.disabled).toBe(false);
  });

  it("behält die Ansicht, solange irgendwo ein Empfang offen ist", async () => {
    const { host, sent } = bridge();
    await act(async () => root.render(<AssistantWorkspace />));
    await press("Sitzung fortsetzen");
    // Der offene Empfang gehört zu einem Gespräch, das gerade nicht zu sehen ist.
    host.waiting = true;
    await press("Neueste laden");
    const before = sent.length;
    const change = button("UIA wechseln");
    await act(async () => { change?.click(); });
    expect(change).toBeDefined();
    expect(sent).toHaveLength(before);
    expect(container.textContent).toContain("Aus dem Hauptgespräch");
  });

  it("sagt, wenn ein Projekt sich geschlossen hat", async () => {
    const { host } = bridge();
    await act(async () => root.render(<AssistantWorkspace />));
    await press("Sitzung fortsetzen");
    await press("Projekte");
    await press("Öffnen");
    host.closed = true;
    await press("Neueste laden");
    expect(container.textContent).toContain("Du bist wieder im vorherigen Gespräch.");
    expect(container.textContent).toContain("Aus dem Hauptgespräch");
    expect(button("Projekt verlassen")).toBeUndefined();
  });
});
