// Gelerntes und Lernregel: Jede Änderung wird erst gezeigt und dann einmal genau
// so gesendet. Eine unbestätigte Änderung wiederholt nur der Eigentümer selbst.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Session } from "@/lib/assistant";
import { SlotSections } from "..";
import type { State } from "../../useAssistant";

type Domain = "learning_control" | "persona_editor";
type Options = { busy?: boolean; state?: State; session?: Partial<Session> };

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
};
const time = "2026-01-02T10:00:00Z";
const code = "c".repeat(64);
const handle = "a".repeat(64);
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

function paint(domain: Domain, data: unknown, { busy = false, state = {}, session: change = {} }: Options = {}) {
  root.render(<SlotSections session={{ ...session, domains: [domain], ...change }}
    state={{ ...state, domains: { [domain]: data } }} busy={busy} run={run} />);
}
const show = (domain: Domain, data: unknown, options?: Options) =>
  act(async () => paint(domain, data, options));

const buttons = () => Array.from(container.querySelectorAll("button"));
const button = (label: string) => buttons().find(row => row.textContent === label);
const labels = () => buttons().map(row => row.textContent);
const secret = () => container.querySelector<HTMLInputElement>("input[type=password]");
const alert = () => container.querySelector("[role=alert]")?.textContent;

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

function field(text: string) {
  const label = Array.from(container.querySelectorAll("label")).find(row => row.textContent?.startsWith(text));
  const found = label?.querySelector("input");
  if (!found) throw Error("Feld fehlt: " + text);
  return found;
}

async function tick(text: string) {
  const found = field(text);
  await act(async () => { found.click(); });
}

async function type(text: string, value: string) {
  const input = field(text);
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

async function enter(value: string) {
  const input = secret();
  const form = input?.form;
  if (!input || !form) throw Error("Codeformular fehlt");
  input.value = value;
  await act(async () => { form.dispatchEvent(new Event("submit", { bubbles: true, cancelable: true })); });
}

// Das zweite Argument ist der Einmalcode.
const sent = () => run.mock.calls.map(([action, given]) => ({ action, code: given }));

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

describe("Was die UIA gelernt hat", () => {
  const domain = "learning_control";
  const operation = (value: unknown, given?: string) =>
    ({ action: { action: "domain", domain, operation: value }, code: given });
  const slot = { field: "communication_style", scope: "converse" };
  // Jede Antwort nennt ihr Gespräch. null ist das Hauptgespräch.
  const answer = (status: string, change: object = {}) => ({ status, thread: null, valid_ms: 60_000, ...change });
  const learnedField = (pinned: boolean) =>
    ({ field: "communication_style", ceiling: "propose", owner_set: false, pinned });
  const view = (change: object = {}) => answer("view", {
    writable: true, conflict: false, generation: "4", checked_at: time, paused: false, pending: 0, remembered: true,
    fields: [learnedField(false)],
    slots: [{ slot, mode: "propose", last_check: null, incomplete: false, policy: {
      sources: ["owner_messages"], interval_seconds: 3_600, remaining: 4, expires_at: time, until_revoked: false,
      expires_raw: time, expired: false, allow_model: false, allow_remote_review: true,
    } }],
    preferences: [{ slot, value: "concise", reference: "ref-1", explicit: true, evidence: null, sensitivity: "normal",
      valid_until: null }],
    ...change,
  });
  const correct = { kind: "correct", slot, value: "formal", replaces: "ref-1" };
  // Die Seite kennt `later` nicht und muss es trotzdem unverändert zurückgeben.
  const confirm = { handle, change: correct, later: "unverändert" };
  const review = (change: object = {}) => answer("review", {
    change: correct, narrows: false, discards: 0, values_removed: 0, confirm, ...change,
  });

  it("korrigiert nur mit Code und wiederholt eine unbestätigte Änderung nur auf Wunsch", async () => {
    await show(domain, view());
    await press("förmlich");
    expect(sent()).toEqual([operation({ op: "preview", expected: "4", change: correct })]);
    run.mockClear();
    const shown = review();
    await show(domain, shown);
    expect(container.textContent).toContain("Vorher: knapp");
    expect(container.textContent).toContain("Danach: förmlich");
    expect(button("Anwenden")).toBeUndefined();
    await enter("falsch");
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    const applied = operation({ op: "apply", confirm }, code);
    expect(sent()).toEqual([applied]);
    await show(domain, shown);
    expect(alert()).toContain("Die Änderung ist nicht bestätigt. Sie kann schon gespeichert sein.");
    expect(sent()).toEqual([applied]);
    await press("Dieselbe Änderung erneut bestätigen");
    expect(sent()).toEqual([applied, operation({ op: "renew", confirm })]);
    run.mockClear();

    const renewed = { ...confirm, later: "neu" };
    const next = "d".repeat(64);
    await show(domain, answer("renewed", { confirm: renewed }));
    expect(container.textContent).toContain("Danach: förmlich");
    expect(run).not.toHaveBeenCalled();
    await enter(next);
    expect(sent()).toEqual([operation({ op: "apply", confirm: renewed }, next)]);
    // Eine andere Änderung wird nie als dieselbe angeboten.
    await show(domain, answer("renewed", { confirm: { ...confirm, handle: "e".repeat(64) } }));
    expect(container.textContent).toContain("Die Zeit für diese Bestätigung ist abgelaufen.");
    expect(secret()).toBeNull();
  });

  it("trennt einen abgelehnten Code von einem unbekannten Ausgang", async () => {
    const shown = review();
    await show(domain, shown);
    run.mockImplementationOnce(async () => {
      paint(domain, shown, { busy: true });
      return undefined;
    });
    await enter(code);
    expect(container.textContent).toContain("Die Änderung wird gespeichert …");
    await show(domain, shown, { state: { notice: "review" } });
    expect(alert()).toContain("Die Bestätigung wurde nicht angenommen. Bei diesem Versuch wurde nichts gesendet.");
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("vergisst einen Wert erst nach der Vorschau und nur einmal", async () => {
    const forget = { kind: "forget", slot };
    await show(domain, view());
    await press("Gelernten Wert vergessen");
    expect(sent()).toEqual([operation({ op: "preview", expected: "4", change: forget })]);
    run.mockClear();
    await show(domain, review({ change: forget, narrows: true, values_removed: 1 }));
    expect(secret()).toBeNull();
    expect(run).not.toHaveBeenCalled();
    await press("Anwenden");
    expect(sent()).toEqual([operation({ op: "apply", confirm })]);
    expect(button("Anwenden")).toBeUndefined();
  });

  it("nimmt nach Ablauf der Vorschau keinen Code mehr an", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    await show(domain, review({ valid_ms: 5_000 }));
    expect(secret()).not.toBeNull();
    await act(async () => { vi.advanceTimersByTime(5_000); });
    expect(container.textContent).toContain("Die Vorschau ist abgelaufen.");
    expect(secret()).toBeNull();
    expect(run).not.toHaveBeenCalled();
  });

  it("bietet ohne Recht oder Freigabe keine Änderung an", async () => {
    await show(domain, view({ writable: false }));
    expect(container.textContent).toContain("Dieses Gerät darf hier nur lesen.");
    expect(labels()).toEqual(["Lernaktivität", "Kurze Notizen", "Geteilte Lehren", "Neu laden"]);
    await show(domain, view({ fields: [learnedField(true)] }));
    expect(button("förmlich")).toBeUndefined();
    expect(container.textContent).toContain("Eine Korrektur braucht eine gültige Freigabe");
    await show(domain, view({ remembered: null }));
    expect(container.textContent).toContain("Es ist unbekannt, ob dieses Gespräch");
    await show(domain, view(), { session: { pending: true } });
    expect(labels()).toContain("förmlich");
    expect(buttons().every(row => row.disabled)).toBe(true);
  });

  it.each([
    { data: answer("refused", { reason: "pinned" }), text: "Der Server hat das abgelehnt. Das Feld ist angeheftet." },
    { data: answer("refused", { reason: "toString" }), text: "Der Server hat das abgelehnt. Nicht unterstützt" },
    { data: answer("protected"), text: "Dieses Gerät darf hier nur lesen." },
    { data: answer("uncertain"), text: "Die Änderung ist nicht bestätigt." },
    { data: answer("newer"), text: "Die Antwort konnte nicht gelesen werden." },
  ])("nennt den Ausgang und wiederholt nichts: $text", async ({ data, text }) => {
    await show(domain, data);
    expect(container.textContent).toContain(text);
    expect(labels()).toEqual(["Neu laden"]);
    expect(run).not.toHaveBeenCalled();
  });

  it("teilt eine Lehre erst nach der Prüfung von Text und Empfängern", async () => {
    const wording = "Erst messen, dann ändern.";
    const shareReview = (text: string | null) => answer("share_review", {
      change: { kind: "share", space: "team" }, narrows: false, space: "team", text,
      readers: [{ instance: "uia-b", state: "active", provider: "anbieter", model: "modell" }], until: null,
      sources: ["owner_entry"], replaces: false, duplicate: false, confirm,
    });
    await show(domain, answer("notes", {
      writable: true, generation: "4", checked_at: time, fields: null, automatic_notes: null, next: null, rows: [{
        id: "n1", field: "lessons_learned", text: "Erst messen.", reason: "Erfahrung", sources: ["owner_entry"],
        assertion: "stated", scope: "instance", project: null, confidence: null, observed_at: null, valid_until: null,
        expired: false, sensitivity: "normal", for_model: false, state: "active", shareable: true,
      }],
    }));
    // Ohne bekannte Felder lässt sich keine Notiz ändern.
    expect(button("Entfernen")).toBeUndefined();
    await press("Diese Lehre teilen");
    expect(sent()).toEqual([operation({ op: "sharing" })]);
    run.mockClear();
    await show(domain, answer("sharing", {
      writable: true, generation: "5", copies: [], next: null,
      destinations: [{ space: "team", until: null, readers: ["uia-b"], reader_count: 1 }],
    }));
    await type("Text, der geteilt wird", wording);
    expect(run).not.toHaveBeenCalled();
    await press("Prüfen, was gesendet wird");
    // Es gilt der Stand der gelesenen Notiz, nicht der des geteilten Speichers.
    expect(sent()).toEqual([operation({
      op: "preview", expected: "4", change: { kind: "share", note: "n1", space: "team", text: wording },
    })]);
    run.mockClear();
    await show(domain, shareReview(null));
    expect(alert()).toBe("Die Antwort konnte nicht gelesen werden.");
    expect(secret()).toBeNull();
    await show(domain, shareReview(wording));
    expect(container.querySelector("blockquote")?.textContent).toBe(wording);
    expect(container.textContent).toContain("uia-b");
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    expect(sent()).toEqual([operation({ op: "apply", confirm }, code)]);
  });

  it("zeigt eine Vorschau nicht in einem anderen Gespräch", async () => {
    const shown = review();
    await show(domain, shown);
    expect(secret()).not.toBeNull();
    await show(domain, shown, { state: { threads: { writable: true, current: "haus", rows: [] } } });
    expect(labels()).toEqual(["Gelerntes anzeigen"]);
    expect(secret()).toBeNull();
  });
});

describe("Lernregel", () => {
  const domain = "persona_editor";
  const operation = (value: unknown, given?: string) =>
    ({ action: { action: "domain", domain, operation: value }, code: given });
  const proposals = { mode: "proposals", automatic_fields: [] };
  const automatic = { mode: "automatic", automatic_fields: ["interests"] };
  const learning = (change: object = {}) => ({
    status: "learning", valid_ms: 60_000, writable: true, revision: "6", chosen: null, inherited: proposals,
    enabled: true, selectable: ["communication_style", "interests"], ...change,
  });
  const confirm = { handle, change: { kind: "learning" }, later: "unverändert" };
  const review = (change: object = {}) => ({
    status: "learning_review", valid_ms: 60_000, previous: proposals, next: automatic, inherits: false, confirm,
    ...change,
  });
  const preview = (choice: unknown) =>
    operation({ op: "preview", expected: "6", change: { kind: "learning", choice } });

  it("erlaubt automatisches Lernen nur für gewählte Felder und nur mit Code", async () => {
    await show(domain, learning());
    await tick("Automatisch für ausgewählte Felder");
    expect(button("Vorschau")?.disabled).toBe(true);
    await tick("Interessen");
    expect(run).not.toHaveBeenCalled();
    await press("Vorschau");
    expect(sent()).toEqual([preview(automatic)]);
    run.mockClear();
    const shown = review();
    await show(domain, shown);
    for (const text of ["Vorher: Vorschläge, jede Änderung wartet auf dich", "Danach: Automatisch für: Interessen",
      "Mit dieser Änderung endet jede bisher erteilte automatische Erlaubnis."]) {
      expect(container.textContent).toContain(text);
    }
    await enter("falsch");
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    await show(domain, shown);
    expect(alert()).toContain("Die Änderung ist nicht bestätigt.");
    expect(labels()).toEqual(["Dieselbe Änderung erneut bestätigen", "Verlauf", "Neu laden"]);
    expect(sent()).toEqual([operation({ op: "apply", confirm }, code)]);
  });

  it("unterscheidet Ausschalten von der Regel der Definition", async () => {
    await show(domain, learning());
    await tick("Aus");
    await press("Vorschau");
    await tick("Der Definition folgen");
    await press("Vorschau");
    expect(sent()).toEqual([preview({ mode: "off", automatic_fields: [] }), preview(null)]);
  });

  it("bietet nichts über die Definition, das Recht oder eine lesbare Vorschau hinaus an", async () => {
    await show(domain, learning({ enabled: false, chosen: automatic }));
    expect(container.textContent).toContain("Die installierte Definition verbietet das Lernen.");
    expect(container.textContent).not.toContain("Automatisch für ausgewählte Felder");
    expect(button("Vorschau")?.disabled).toBe(true);
    await show(domain, learning({ writable: false }));
    expect(container.textContent).toContain("Dieses Gerät darf hier nur lesen.");
    expect(button("Vorschau")).toBeUndefined();
    await show(domain, { status: "learning_unavailable" });
    expect(container.textContent).toContain("Das heißt nicht, dass keine gilt.");
    for (const wrong of [
      { confirm: { ...confirm, change: { kind: "edit" } } }, { next: { mode: "automatic", automatic_fields: [] } },
    ]) {
      await show(domain, review(wrong));
      expect(alert()).toBe("Die Antwort konnte nicht gelesen werden.");
      expect(secret()).toBeNull();
    }
    expect(run).not.toHaveBeenCalled();
  });
});
