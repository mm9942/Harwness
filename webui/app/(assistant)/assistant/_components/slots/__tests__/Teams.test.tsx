// Teams: Der Server prüft jede Änderung, bevor sie genau einmal bestätigt wird.
// Ein Code verlässt die Seite nur mit der Vorschau, zu der er gehört.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Session } from "@/lib/assistant";
import { SlotSections } from "..";
import { readTeams } from "../Teams";

const h = (character: string) => character.repeat(64);
const session: Session = {
  csrf: h("1"), selection: h("2"), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["teams"],
};
const operation = (value: unknown) => ({ action: "domain", domain: "teams", operation: value });
const later = "2030-01-01T10:00:00Z";
const me = { person: h("a"), name: "Nora", own: true };
const emil = { person: h("b"), name: "Emil", own: false };
const content = {
  name: "Haus", members: [{ who: me, role: "contributor" }, { who: emil, role: "reviewer" }], coordinator: me,
  goal: { kind: "text", text: "Ordnung" }, max_tokens: "1000", wall_secs: 600, deadline: later,
};
const team = (change: object = {}) => ({
  row: h("1"), team: "haus", revision: "3", archived: false, content, used_tokens: null, used_wall_secs: "0",
  editable: true, plannable: false, ask: "ready", ...change,
});
const page = (change: object = {}) => ({
  status: "page", section: "teams", archived: false, team: null, writable: true, valid_ms: 60_000, more: false,
  limited: false, people: [me, emil], ask_first_supported: true, rows: [team()], ...change,
});
const grant = {
  row: h("2"), project: null, plan: null, plan_revision: null, step: null, team: "haus", issuer: me, recipient: emil,
  kind: "analysis", max_bytes: null, max_tokens: "500", wall_secs: "60", expires_at: later, revoked: false,
  revocable: true, requestable: true, artifacts: [h("e")],
};
/** Ohne Angabe die Vorschau für „Archivieren“. */
const review = (change: object = {}) => ({
  status: "review", review: h("c"), device: false, change: { kind: "archive", team: "haus", revision: "3" },
  shared: [], invalidated: 0, review_until: later, fingerprint: h("d"), valid_ms: 60_000, grant: null, ...change,
});
const archive = { kind: "archive", row: h("1") };
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function show(data: unknown, current: Session = session) {
  await act(async () => root.render(
    <SlotSections session={current} state={{ domains: { teams: data } }} busy={false} run={run} />,
  ));
}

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
    ?.querySelector<HTMLTextAreaElement | HTMLInputElement>("textarea, input");
  if (!found) throw Error("Feld fehlt: " + label);
  return found;
}

async function write(label: string, text: string) {
  const input = field(label);
  await act(async () => {
    Object.getOwnPropertyDescriptor(Object.getPrototypeOf(input), "value")?.set?.call(input, text);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

const alert = () => container.querySelector("[role=alert]")?.textContent;
const operations = () => run.mock.calls.map(([action]) => action);
const wait = (ms: number) => act(async () => { vi.advanceTimersByTime(ms); });

/** Nur nach einer eigenen Prüfung lässt sich etwas bestätigen. */
async function askArchive() {
  await show(page());
  await press("Archivieren");
  run.mockClear();
}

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

describe("Teams", () => {
  it("archiviert erst nach der Vorschau und nur einmal", async () => {
    await show(page());
    // Unbekannt ist nicht null.
    expect(container.textContent).toContain("Tokens: Unbekannt · Sekunden: 0");
    expect(run).not.toHaveBeenCalled();
    await press("Archivieren");
    expect(operations()).toEqual([operation({ op: "preview", change: archive })]);
    run.mockClear();
    await show(review());
    expect(run).not.toHaveBeenCalled();
    await press("Bestätigen");
    const applied = [operation({ op: "apply", review: h("c"), change: archive })];
    expect(operations()).toEqual(applied);
    expect(alert()).toContain("Die Änderung ist nicht bestätigt.");
    expect(button("Bestätigen")).toBeUndefined();
    await wait(120_000);
    expect(operations()).toEqual(applied);
  });

  it("fordert einen Beitrag nur mit dem Code des Geräts an", async () => {
    await show(page({ section: "grants", rows: [grant] }));
    await press("Beitrag anfordern");
    await write("Aufgabe", "Lies den Plan");
    expect(run).not.toHaveBeenCalled();
    await press("Auf dem Server prüfen");
    const change = {
      kind: "request", row: h("2"), brief: "Lies den Plan", criteria: [], dependencies: [], artifacts: [h("e")],
      max_tokens: "500", wall_secs: 60, lifetime_secs: 86_400,
    };
    expect(operations()).toEqual([operation({ op: "preview", change })]);
    run.mockClear();
    const asked = (device: boolean) => review({
      device, shared: [{ digest: h("e"), bytes: null }], change: {
        kind: "request", team: "haus", revision: "1", recipient: emil, work: "analysis", spec: {
          brief: "Lies den Plan", criteria: [], dependencies: [], artifacts: [h("e")], max_tokens: "500",
          wall_secs: 60, deadline: later,
        },
      },
    });
    // Eine Vorschau, die den Code nicht verlangt, wird nicht angenommen.
    await show(asked(false));
    expect(alert()).toBe("Die Antwort konnte nicht gelesen werden.");
    expect(button("Bestätigen")).toBeUndefined();
    await show(asked(true));
    expect(container.textContent).toContain("Größe unbekannt");
    await press("Bestätigen");
    expect(run).not.toHaveBeenCalled();
    const code = container.querySelector<HTMLInputElement>("input[type=password]");
    if (!code) throw Error("Codefeld fehlt");
    code.value = h("f");
    await press("Bestätigen");
    expect(run.mock.calls).toEqual([[operation({ op: "apply", review: h("c"), change }), h("f")]]);
    expect(container.querySelector("input[type=password]")).toBeNull();
  });

  it("bestätigt eine abgelaufene Vorschau nicht", async () => {
    await askArchive();
    await show(review({ valid_ms: 5_000 }));
    expect(button("Bestätigen")).toBeDefined();
    await wait(5_000);
    expect(container.textContent).toContain("Die Vorschau ist abgelaufen. Prüfe erneut.");
    expect(button("Bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it.each<[string, object, string]>([
    ["eine Ablehnung", { status: "protected" }, "Nicht geändert. Der Server erlaubt diese Änderung nicht."],
    ["eine neue Revision", { status: "conflict", current_revision: "4" },
      "Nicht geändert. Der Eintrag hat jetzt Revision 4."],
    ["einen fehlenden Eintrag", { status: "conflict", current_revision: null },
      "Nicht geändert. Der Eintrag existiert nicht mehr."],
    ["einen neuen Stand", { status: "changed" }, "Es wurde nichts gespeichert."],
    ["einen unbekannten Ausgang", { status: "uncertain" }, "Die Änderung ist nicht bestätigt."],
    ["eine unlesbare Antwort", { status: "newer" }, "Die Antwort konnte nicht gelesen werden."],
  ])("nennt %s und wiederholt nichts", async (_, data, text) => {
    await askArchive();
    await show(data);
    expect(alert()).toContain(text);
    expect(button("Bestätigen")).toBeUndefined();
    await wait(120_000);
    expect(run).not.toHaveBeenCalled();
  });

  it("prüft eine unbestätigte Freigabe nur auf Wunsch erneut", async () => {
    await show(page());
    await press("Freigabe für eine Arbeit erstellen");
    await write("Aufgabe", "Lies den Plan");
    await write("Höchstens Tokens", "500");
    await write("Höchstens Arbeitszeit in Sekunden", "60");
    expect(run).not.toHaveBeenCalled();
    await press("Auf dem Server prüfen");
    const preview = operation({
      op: "preview", change: {
        kind: "grant", row: h("1"), member: h("b"), work: "analysis", brief: "Lies den Plan", step: null, results: [],
        max_tokens: "500", wall_secs: 60, lifetime_secs: 86_400,
      },
    });
    expect(operations()).toEqual([preview]);
    run.mockClear();
    await show({ status: "uncertain" });
    await wait(120_000);
    expect(run).not.toHaveBeenCalled();
    await press("Dieselbe Freigabe erneut prüfen");
    expect(operations()).toEqual([preview]);
  });

  it("bietet ohne das Recht keine Änderung an", async () => {
    await show(page({ writable: false, rows: [team({ editable: false, ask: "read_only" })] }));
    expect(container.textContent).toContain("Haus");
    expect(container.textContent).toContain("Dieses Gerät darf nur ansehen.");
    for (const label of ["Bearbeiten", "Archivieren", "Neues Team", "Freigabe für eine Arbeit erstellen",
      "Anfragen an einen anderen Assistenten erlauben"]) expect(button(label)).toBeUndefined();
    await show({ status: "not_shared", instance: "haus" });
    expect(container.textContent).toContain("Dieser Zugriff ist für dieses Gerät nicht freigegeben.");
    expect(Array.from(container.querySelectorAll("button")).map(row => row.textContent)).toEqual(["Erneut laden"]);
  });

  it("gibt Entwurf und Vorschau keinem anderen Assistenten weiter", async () => {
    const other: Session = { ...session, selection: h("3") };
    const data = page();
    await show(data);
    await press("Neues Team");
    await write("Bezeichnung", "Geheim");
    expect(field("Bezeichnung").value).toBe("Geheim");
    await show(data, other);
    expect(container.textContent).toContain("Haus");
    expect(container.querySelector("input")).toBeNull();
    await askArchive();
    await show(review(), other);
    expect(button("Bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("schließt einen Entwurf, sobald die Seite verborgen ist", async () => {
    await show(page());
    await press("Neues Team");
    await write("Bezeichnung", "Geheim");
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("hidden");
    try {
      await act(async () => { document.dispatchEvent(new Event("visibilitychange")); });
    } finally {
      visibility.mockRestore();
    }
    expect(container.querySelector("input")).toBeNull();
    expect(run).not.toHaveBeenCalled();
  });

  it("liest Antworten streng", () => {
    const terms = {
      project: null, plan: null, plan_revision: null, step: null, team: "haus", issuer: me, recipient: emil,
      kind: "analysis", brief: "Lies den Plan", shared: [{ digest: h("e"), bytes: 13 }], max_tokens: "500",
      wall_secs: "60", expires_at: later, provider: "anbieter", model: "modell",
    };
    const allowed = [
      { kind: "create_grant", team: "haus", recipient: emil, work: "analysis", results: [] },
      { kind: "accept_wish", revision: "1", team: "haus", purpose: "analysis", issuer: me, recipient: emil },
    ].map(change => ({ device: true, change }));
    for (const valid of [page(), review(), ...allowed.map(change => review({ ...change, grant: terms }))]) {
      expect(readTeams(valid)).toBeDefined();
    }
    for (const wrong of [
      page({ rows: [team({ content: { ...content, max_tokens: 1000 } })] }),
      page({ rows: [team({ used_tokens: "01" })] }), page({ rows: [team({ row: "1" })] }),
      page({ people: [{ ...me, person: "a" }] }), page({ valid_ms: 90_001 }),
      // Was Arbeit erlaubt, ist ohne die ganzen Bedingungen nicht prüfbar.
      ...allowed.map(change => review(change)), review({ grant: terms }), review({ device: true }),
    ]) expect(readTeams(wrong)).toBeUndefined();
  });
});
