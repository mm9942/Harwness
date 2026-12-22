// Tests der Projektansicht: was wann hinausgeht und was ein Zustand zeigt.
//
// Ein ersetztes `callOperation` nimmt jede Anfrage auf. Die Tests klicken in
// einem echten React-Baum (`createRoot` + `act`).
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { callProjects, type ProjectRequest } from "@/lib/projects";
import { callOperation, findRoute, type OperationResult } from "@/lib/webClient";

import { ProjectsLink } from "../../_components/ProjectsLink";
import { ProjectsWorkspace } from "../_components/ProjectsWorkspace";

vi.mock("@/lib/webClient", () => ({ callOperation: vi.fn(), findRoute: vi.fn() }));

const ROUTE = {
  operation: "project.client",
  path: "/api/projects",
  method: "POST",
  permission: "Owner",
  approval: "None",
} as const;

const PIN = { id: "d4", epoch: "2" };
const SOURCE = { ...PIN, label: "Garden" };
const OFF = {
  read_general: false,
  include_unknown_origin: false,
  read_projects: false,
  released: false,
};

const ordinary = {
  key: "notes",
  label: "Notes",
  state: "ordinary",
  revision: "0",
  registered: false,
  has_part: false,
  settings: null as object | null,
  selected: [] as object[],
  unknown_origin_entries: null as number | null,
};
const isolated = {
  ...ordinary,
  state: "isolated",
  revision: "3",
  registered: true,
  has_part: true,
  settings: { ...OFF, read_general: true } as object | null,
};

function row(label: string) {
  return {
    key: "notes",
    label,
    path_hint: null,
    chats: 2,
    last_activity: "2026-12-22T00:00:00Z",
    memory: null,
  };
}

function ok(data: object): OperationResult {
  return { ok: true, text: JSON.stringify(data) };
}

const REVIEW = {
  state: "review",
  step: "preview",
  review: "r-1",
  expires_in: 300,
  effect: { kind: "create", name: "Neu", isolated: null },
};

let container: HTMLDivElement;
let root: Root;
/** Gesendete Anfragen, in Reihenfolge. */
let sent: ProjectRequest[];
/** Antworten je Aktion; die letzte bleibt stehen. */
let answers: Record<string, (() => OperationResult | Promise<OperationResult>)[]>;

beforeEach(() => {
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  container = document.createElement("div");
  document.body.append(container);
  root = createRoot(container);
  sent = [];
  answers = {
    support: [() => ok({ state: "ok" })],
    list: [() => ok({ state: "ok", projects: [row("Notes")], truncated: false })],
    open: [() => ok({ state: "ok", project: ordinary, sources: [SOURCE] })],
    discard: [() => ok({ state: "ok" })],
  };
  vi.mocked(findRoute).mockReturnValue(ROUTE);
  vi.mocked(callOperation).mockImplementation(async (_route, body) => {
    const request = body as ProjectRequest;
    sent.push(request);
    const queue = answers[request.action] ?? [];
    const next = queue.length > 1 ? queue.shift() : queue[0];
    if (next === undefined) {
      throw new Error(`keine Antwort für ${request.action}`);
    }
    return next();
  });
});

afterEach(async () => {
  await act(async () => root.unmount());
  container.remove();
  vi.unstubAllGlobals();
  vi.resetAllMocks();
});

async function show(node: ReactNode): Promise<void> {
  await act(async () => root.render(node));
}

function find(testId: string): HTMLElement | null {
  return container.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
}

function button(text: string): HTMLButtonElement | undefined {
  return Array.from(container.querySelectorAll("button")).find((el) => el.textContent === text);
}

function box(name: string): HTMLInputElement | null {
  return container.querySelector<HTMLInputElement>(`input[type="checkbox"][name="${name}"]`);
}

async function click(element: HTMLElement | null | undefined): Promise<void> {
  if (!element) {
    throw new Error("Element fehlt");
  }
  await act(async () => element.click());
}

async function type(input: HTMLInputElement | null, value: string): Promise<void> {
  const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set;
  await act(async () => {
    setter?.call(input, value);
    input?.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

function actions(): string[] {
  return sent.map((request) => request.action);
}

/** Öffnet die Seite und das eine Projekt darin. */
async function openProject(project: object, sources: object[] | null = [SOURCE]): Promise<void> {
  answers.open = [() => ok({ state: "ok", project, sources })];
  await show(<ProjectsWorkspace />);
  await click(button("Notes"));
}

/** Öffnet die Seite bis zur Vorschau eines neuen Projekts. */
async function previewNew(): Promise<void> {
  answers.preview_create = [() => ok(REVIEW)];
  await show(<ProjectsWorkspace />);
  await type(container.querySelector('form[aria-label="Neues Projekt"] input[type="text"]'), "Neu ");
  await click(button("Anlegen prüfen"));
}

describe("ProjectsLink", () => {
  it("zeigt den Eintrag nur, wenn der Host das anbietet", async () => {
    await show(<ProjectsLink />);
    expect(container.querySelector("a")?.getAttribute("href")).toBe("/projects");
    expect(sent).toEqual([{ action: "support" }]);
  });

  it.each(["unsupported", "no_host", "offline", "denied"])(
    "zeigt bei %s nichts",
    async (state) => {
      answers.support = [() => ok({ state })];
      await show(<ProjectsLink />);
      expect(container.innerHTML).toBe("");
    },
  );
});

describe("callProjects", () => {
  it("sendet ohne Route nichts", async () => {
    vi.mocked(findRoute).mockReturnValue(undefined);
    expect(await callProjects({ action: "list" })).toEqual({ state: "unsupported" });
    expect(callOperation).not.toHaveBeenCalled();
  });

  it("macht aus einer unlesbaren Antwort nie eine leere Liste", async () => {
    for (const projects of [undefined, null, [{ key: "notes" }]]) {
      answers.list = [() => ok({ state: "ok", projects, truncated: false })];
      expect(await callProjects({ action: "list" })).toEqual({ state: "offline" });
    }
  });

  it("lässt nach dem Bestätigen nur eine sichere Ablehnung als solche gelten", async () => {
    const confirm = { action: "confirm", review: "r-1" } as const;
    for (const [answer, state] of [
      [() => ({ ok: false, status: 403, error: "x" }) as const, "denied"],
      [() => ({ ok: false, status: 503, error: "x" }) as const, "unknown"],
      [() => ({ ok: false, status: 500, error: "x" }) as const, "unknown"],
      [() => ok({ state: "ok" }), "unknown"],
      [() => ok({ state: "done", kind: "create" }), "unknown"],
      [() => Promise.reject(new TypeError("offline")), "unknown"],
    ] as const) {
      answers.confirm = [answer];
      expect(await callProjects(confirm)).toEqual({ state });
    }
  });

  it("hält ein neues Zustandswort für unbekannt", async () => {
    const project = { ...ordinary, state: "archived" };
    answers.open = [() => ok({ state: "ok", project, sources: null })];
    expect(await callProjects({ action: "open", project: "notes" })).toMatchObject({
      project: { state: "unknown", unknownOriginEntries: null },
      sources: null,
    });
  });
});

describe("ProjectsWorkspace", () => {
  it("bleibt ohne die Funktion bei einem neutralen Satz", async () => {
    answers.list = [() => ok({ state: "unsupported" })];
    await show(<ProjectsWorkspace />);
    expect(find("projects-unsupported")).not.toBeNull();
    expect(container.querySelector("form, button")).toBeNull();
  });

  it("zeigt die Schalter nur beim eigenen Gedächtnis und schaltet sie aus", async () => {
    await show(<ProjectsWorkspace />);
    const radio = (value: string) =>
      container.querySelector<HTMLInputElement>(`input[type="radio"][value="${value}"]`);
    expect(radio("normal")?.checked).toBe(true);
    expect(container.querySelectorAll('input[type="checkbox"]')).toHaveLength(0);

    await click(radio("isolated"));
    for (const name of ["read_general", "read_projects", "released"]) {
      expect(box(name)?.checked).toBe(false);
    }
    await click(box("released"));
    expect(box("released")?.checked).toBe(true);
    await click(radio("normal"));
    expect(container.querySelectorAll('input[type="checkbox"]')).toHaveLength(0);
    await click(radio("isolated"));
    expect(box("released")?.checked).toBe(false);
  });

  it("gibt einem normalen Projekt nur die Auswahl freigegebener Projekte", async () => {
    answers.preview_update = [() => ok({ state: "unavailable" })];
    await openProject(ordinary);
    for (const name of ["read_general", "include_unknown_origin", "read_projects", "released"]) {
      expect(box(name)).toBeNull();
    }
    expect(find("project-state")?.textContent).toBe("Normales Gedächtnis");
    expect(container.textContent).not.toContain("Einstellungen nicht bekannt");
    expect(container.querySelector('form[aria-label="Gedächtnis löschen"]')).toBeNull();

    await click(box("source"));
    await click(button("Änderung prüfen"));
    expect(sent.at(-1)).toEqual({
      action: "preview_update",
      project: "notes",
      revision: "0",
      change: { sources: [PIN] },
    });
  });

  it("bestätigt nichts ohne Klick und lädt danach neu", async () => {
    answers.confirm = [() => ok({ state: "done", kind: "create", project: ordinary })];
    await previewNew();
    expect(actions()).toEqual(["list", "preview_create"]);
    expect(sent[1]).toEqual({ action: "preview_create", name: "Neu" });
    expect(find("project-review")?.textContent).toContain("Neues Projekt: Neu");

    await click(find("project-confirm"));
    expect(actions().slice(2)).toEqual(["confirm", "list", "open"]);
    expect(find("project-result")?.textContent).toBe("Erledigt.");
    expect(find("project-state")).not.toBeNull();
  });

  it("bricht eine Vorschau ab, ohne sie zu senden", async () => {
    await previewNew();
    await click(find("project-cancel"));
    expect(actions().slice(2)).toEqual(["discard"]);
    expect(find("project-review")).toBeNull();
  });

  it("verlangt für die Nachfrage des Hosts einen eigenen Klick", async () => {
    answers.confirm = [
      () => ok({ ...REVIEW, step: "host", review: "r-2" }),
      () => ok({ state: "refused", reason: "known_parent", existing: "Garden" }),
    ];
    await previewNew();
    await click(find("project-confirm"));
    expect(actions().filter((action) => action === "confirm")).toHaveLength(1);
    expect(find("project-confirm")).toBeNull();
    expect(find("project-review")?.textContent).toContain("Neues Projekt: Neu");

    await click(find("project-confirm-host"));
    expect(sent.at(-1)).toEqual({ action: "confirm", review: "r-2" });
    expect(find("project-result")?.textContent).toContain("Vorhandenes Projekt: Garden");
  });

  it("sendet ein unbekanntes Ergebnis nie noch einmal", async () => {
    answers.confirm = [() => Promise.reject(new TypeError("offline"))];
    await previewNew();
    await click(find("project-confirm"));
    expect(find("project-result")?.textContent).toContain("Das Ergebnis ist unbekannt.");
    expect(container.querySelectorAll("button")).toHaveLength(1);

    // Misslingt das Lesen, bleibt das Ergebnis unbekannt.
    answers.list = [
      () => ok({ state: "offline" }),
      () => ok({ state: "ok", projects: [], truncated: false }),
    ];
    await click(find("project-read-again"));
    expect(find("project-result")?.textContent).toContain("Das Ergebnis ist unbekannt.");
    expect(container.textContent).not.toContain("nichts geändert");
    expect(container.querySelector("form")).toBeNull();

    await click(find("project-read-again"));
    expect(container.querySelector("form")).not.toBeNull();
    expect(actions().filter((action) => action === "confirm")).toHaveLength(1);
  });

  it("zeigt eine unbekannte Anzahl nicht als 0", async () => {
    await openProject(isolated);
    expect(box("include_unknown_origin")?.checked).toBe(false);
    expect(find("project-older-entries")?.textContent).toBe("Anzahl nicht bekannt");
    await click(box("read_general"));
    expect(box("include_unknown_origin")).toBeNull();
    expect(find("project-older-entries")).toBeNull();
  });

  it("nennt unbekannte Einstellungen und eine unlesbare Liste nicht aus oder leer", async () => {
    await openProject({ ...isolated, state: "unavailable", settings: null });
    expect(container.textContent).toContain("Einstellungen nicht bekannt");
    expect(box("released")).toBeNull();
    answers.open = [
      () =>
        ok({
          state: "ok",
          project: { ...isolated, selected: [{ ...PIN, label: null }] },
          sources: null,
        }),
    ];
    await click(button("Notes"));
    expect(container.textContent).toContain(
      "Die Liste der freigegebenen Projekte ist gerade nicht lesbar.",
    );
    expect(container.textContent).not.toContain("Nicht mehr verfügbar");
    expect(box("source")?.checked).toBe(true);
  });

  it("schickt den getippten Namen unverändert und erklärt eine Ablehnung", async () => {
    answers.preview_delete = [() => ok({ state: "unavailable" })];
    await openProject(isolated);
    expect(box("delete-chats")?.checked).toBe(false);
    await click(box("delete-chats"));
    await type(container.querySelector('input[name="delete-name"]'), " notes");
    await click(button("Löschen prüfen"));
    expect(sent.at(-1)).toEqual({
      action: "preview_delete",
      project: "notes",
      revision: "3",
      name: " notes",
      delete_chats: true,
    });
    expect(find("project-result")?.textContent).toContain("Der Name stimmt nicht genau");
    expect(find("project-result")?.textContent).toContain("Chats noch nicht mitlöschen");
  });

  it("bietet für ein gesperrtes Projekt nur die drei Antworten an", async () => {
    await openProject({ ...isolated, state: "locked", settings: null });
    expect(container.querySelectorAll('[data-testid^="project-relink-"]')).toHaveLength(3);
    expect(container.querySelector('form[aria-label="Einstellungen"]')).toBeNull();

    await act(async () => root.render(null));
    await openProject({ ...ordinary, state: "locked" });
    expect(container.querySelectorAll('[data-testid^="project-relink-"]')).toHaveLength(0);
    expect(container.textContent).toContain("harw project memory show");
  });

  it("zeigt einen Projektnamen mit Markup als Text", async () => {
    const label = "<img src=x onerror=alert(1)>";
    answers.list = [() => ok({ state: "ok", projects: [row(label)], truncated: false })];
    answers.open = [
      () => ok({ state: "ok", project: { ...isolated, label }, sources: [{ ...SOURCE, label }] }),
    ];
    await show(<ProjectsWorkspace />);
    await click(button(label));
    expect(container.querySelector("img")).toBeNull();
    expect(container.querySelector("pre")?.textContent).toBe(label);
  });
});
