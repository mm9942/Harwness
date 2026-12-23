// Kontaktregeln und Serverschutz: Mehr Kontakt, neue Aufgaben und Arbeit brauchen
// Vorschau und Code. Gesendet wird einmal und genau das Geprüfte.
import { act, type JSX } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Message, Session } from "@/lib/assistant";
import { SlotMessages, SlotSections } from "..";
import type { State } from "../../useAssistant";

type Domain = "contact" | "defense";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
};
const until = "2026-01-02T10:00:00Z";
const code = "c".repeat(64);
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

const paint = (view: JSX.Element) => act(async () => root.render(view));
const stateOf = (domain: Domain, data: unknown): State => data === undefined ? {} : { domains: { [domain]: data } };

function show(domain: Domain, data: unknown, change: Partial<Session> = {}) {
  return paint(<SlotSections session={{ ...session, domains: [domain], ...change }} state={stateOf(domain, data)}
    busy={false} run={run} />);
}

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

async function tick(text: string) {
  const label = Array.from(container.querySelectorAll("label")).find(row => row.textContent?.startsWith(text));
  const found = label?.querySelector("input");
  if (!found) throw Error("Feld fehlt: " + text);
  await act(async () => { found.click(); });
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
const operation = (domain: Domain, value: unknown, given?: string) =>
  ({ action: { action: "domain", domain, operation: value }, code: given });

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

describe("Kontaktregeln", () => {
  const topic = "a".repeat(64);
  const rules = (change: object = {}) => ({
    status: "rules", valid_ms: 60_000, writable: true, sharing: "5", expected: "9", mode: "follow_ups",
    research: false, interval_hours: 72, daily_limit: 2, weekly_limit: null, quiet: null, paused_until: null,
    topics: 1, muted: 1, unmutable: [topic], next: null, ...change,
  });
  const review = (change: object = {}) => ({
    status: "review", valid_ms: 60_000, sharing: "6", expected: "10", change: { kind: "mode", mode: "personal" },
    review: "b".repeat(64), review_until: until, handle: "d".repeat(64), ...change,
  });
  const topics = (change: object = {}, offer: object = {}) => ({
    status: "topics", valid_ms: 60_000, writable: true, sharing: "5", expected: "9", look_back: { kind: "unknown" },
    next: null, offers: [{
      id: topic, label: "Garten", allowed: false, muted: false, can_allow: true, can_withdraw: false, ...offer,
    }], ...change,
  });
  const wish = (op: string, change: object) => operation("contact", { op, sharing: "5", expected: "9", change });

  it("prüft jede Ausweitung zuerst und übernimmt nur Einschränkungen sofort", async () => {
    await show("contact", rules());
    expect(container.textContent).toContain("Nachrichten pro Wochenicht festgelegt");
    expect(run).not.toHaveBeenCalled();
    for (const label of ["Kontakt: Nur auf Anfrage", "Kontakt: Eigene Initiative", "Recherche ohne Anfrage erlauben",
      "Mindestens 24 Stunden warten", "Mindestens 168 Stunden warten", "Stummes Thema 1 wieder erlauben"]) {
      await press(label);
    }
    expect(sent()).toEqual([
      wish("reduce", { kind: "mode", mode: "off" }), wish("preview", { kind: "mode", mode: "personal" }),
      wish("preview", { kind: "research", enabled: true }), wish("preview", { kind: "interval", hours: 24 }),
      wish("reduce", { kind: "interval", hours: 168 }), wish("preview", { kind: "unmute", topic }),
    ]);
  });

  it("sendet genau die gezeigte Änderung nur mit einem gültigen Code", async () => {
    await show("contact", review());
    expect(container.textContent).toContain("Der Assistent darf zu den von dir erlaubten Themen selbst ein Gespräch "
      + "beginnen. Ruhezeiten und Grenzen gelten weiter.");
    await enter("falsch");
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    const { status: _, valid_ms: __, ...reviewed } = review();
    expect(sent()).toEqual([operation("contact", { op: "apply", ...reviewed }, code)]);
    expect(secret()?.value).toBe("");
  });

  it("nimmt nach Ablauf der Vorschau keinen Code mehr an", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
    await show("contact", review());
    expect(secret()).not.toBeNull();
    await act(async () => { vi.advanceTimersByTime(60_000); });
    expect(container.textContent).toContain("Die Ansicht ist nicht mehr aktuell.");
    expect(secret()).toBeNull();
    expect(run).not.toHaveBeenCalled();
  });

  it.each([
    { status: "protected", text: "Für dieses Gerät nicht erlaubt" },
    { status: "uncertain", text: "Das Ergebnis ist unbekannt." },
    { status: "conflict", text: "Die Kontaktregeln haben sich inzwischen geändert." },
    { status: "newer", text: "Die Antwort konnte nicht gelesen werden." },
  ])("nennt den Ausgang und wiederholt nichts: $status", async ({ status, text }) => {
    await show("contact", { status });
    expect(container.textContent).toContain(text);
    expect(labels()).toEqual(["Neu laden"]);
    expect(run).not.toHaveBeenCalled();
  });

  it("bietet einem lesenden Gerät keine Änderung an", async () => {
    await show("contact", rules({ writable: false }));
    expect(container.textContent).toContain("Dieses Gerät darf die Regeln nur ansehen.");
    expect(labels()).toEqual(["Themen und täglicher Rückblick", "Neu laden"]);
    await show("contact", topics({ writable: false }, { can_allow: false }));
    expect(container.textContent).toContain("gerade nicht lesbar");
    expect(labels()).toEqual(["Zurück zu den Kontaktregeln"]);
  });

  it("nennt in der Bestätigung nur das gewählte Thema", async () => {
    await show("contact", topics());
    await press("Erlauben");
    expect(sent()).toEqual([wish("preview", { kind: "allow_topic", topic })]);
    await show("contact", review({ change: { kind: "allow_topic", topic } }));
    expect(container.textContent).toContain("Thema: Garten");
    await show("contact", review({ change: { kind: "allow_topic", topic: "e".repeat(64) } }));
    expect(secret()).not.toBeNull();
    expect(container.textContent).not.toContain("Garten");
  });

  it("zeigt den Grund nur an seiner Nachricht", async () => {
    const message: Message = {
      id: "m", text: "Hallo", role: "assistant", opening: true, truncated: false, more: null,
    };
    const reason = (change: object = {}) => ({
      status: "reason", message: "m", valid_ms: 60_000, writable: true, sharing: "5", expected: "9",
      contact: "topic_question", rule: "personal", source: { kind: "memory", label: "Garten", revision: "3" },
      topic: { id: topic, label: "Garten", muted: true, can_unmute: true }, sent_at: until, ...change,
    });
    const showMessage = (data: unknown) => paint(<SlotMessages session={{ ...session, domains: ["contact"] }}
      state={stateOf("contact", data)} busy={false} run={run} message={message} />);
    const always = ["Warum das?", "Thema stummschalten", "Seltener melden"];
    await showMessage(reason());
    await press("Thema wieder erlauben");
    expect(sent()).toEqual([wish("preview", { kind: "unmute", topic })]);
    await showMessage(reason({ writable: false }));
    expect(container.textContent).toContain("Garten");
    expect(labels()).toEqual(always);
    await showMessage(reason({ message: "other" }));
    expect(container.textContent).not.toContain("Garten");
    expect(labels()).toEqual(always);
    await show("contact", reason());
    expect(container.textContent).not.toContain("Garten");
    expect(labels()).toEqual(["Kontaktregeln anzeigen"]);
  });
});

describe("Serverschutz", () => {
  const id = "a".repeat(64);
  const review = "b".repeat(64);
  const fingerprint = "d".repeat(64);
  const finding = "e".repeat(64);
  const assignment = {
    assignment: id, revision: "2", scope: { rules: ["ssh-login"], classes: [], sources: [] }, policy: null,
    processor: null, until_revoked: true, grant: { duties: ["orient"], until_revoked: true },
  };
  const view = (change: object = {}) => ({
    status: "view", writable: true, valid_ms: 60_000, assignments: [assignment],
    choices: { rules: ["ssh-login"], classes: [], sources: [], processors: [] },
    human_only: ["answer_tickets", "enforce", "sign"], ...change,
  });
  const reviewOf = (change: object, device: boolean) =>
    ({ status: "review", review, device, change, fingerprint, valid_ms: 60_000 });

  it("entzieht Aufgaben erst nach der Bestätigung und genau einmal", async () => {
    const revoke = { kind: "revoke", assignment: id };
    // Ohne eigene Anfrage gibt es nichts zu bestätigen.
    await show("defense", reviewOf(revoke, false));
    expect(labels()).toEqual(["Erneut öffnen"]);
    await show("defense", view());
    await press("Alle Aufgaben entziehen");
    expect(sent()).toEqual([operation("defense", { op: "preview", change: revoke })]);
    run.mockClear();
    const shown = reviewOf(revoke, false);
    await show("defense", shown);
    expect(run).not.toHaveBeenCalled();
    await press("Bestätigen");
    await show("defense", shown);
    expect(alert()).toContain("Die Änderung ist nicht bestätigt.");
    expect(labels()).toEqual(["Erneut öffnen"]);
    expect(sent()).toEqual([operation("defense", { op: "apply", review, change: revoke })]);
  });

  it("erteilt neue Aufgaben nur mit einem Code und nur wie gezeigt", async () => {
    const grant = { kind: "grant", assignment: id, duties: ["orient", "recommend"] };
    const change = { ...grant, lifetime_secs: null };
    await show("defense", view());
    await press("Aufgaben ändern");
    await tick("Nächste Schritte empfehlen");
    expect(run).not.toHaveBeenCalled();
    await press("Auf dem Server prüfen");
    expect(sent()).toEqual([operation("defense", { op: "preview", change })]);
    run.mockClear();
    // Neue Aufgaben ohne Code des Geräts sind keine gültige Vorschau.
    await show("defense", reviewOf({ ...grant, until_revoked: true }, false));
    expect(alert()).toBe("Die Antwort konnte nicht gelesen werden.");
    expect(button("Bestätigen")).toBeUndefined();
    await show("defense", reviewOf({ ...grant, until_revoked: true }, true));
    expect(Array.from(container.querySelectorAll("li")).map(row => row.textContent)).toEqual([
      "Lage erklären · Fasst zusammen, was passiert ist.",
      "Nächste Schritte empfehlen · Schlägt Maßnahmen vor und führt nichts aus.",
    ]);
    await enter("falsch");
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    expect(sent()).toEqual([operation("defense", { op: "apply", review, change }, code)]);
    expect(secret()).toBeNull();
  });

  it("verwirft den Entwurf bei einer anderen UIA", async () => {
    const shown = view();
    await show("defense", shown);
    await press("Aufgaben ändern");
    expect(button("Auf dem Server prüfen")).toBeDefined();
    await show("defense", shown, { selection: "3".repeat(64) });
    expect(button("Auf dem Server prüfen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("startet nur die angeforderte Arbeit und fragt danach nur ihren Stand ab", async () => {
    const work = { kind: "recommend" };
    const workReview = (of: string) => ({
      status: "work_review", review, finding: of, rule: "ssh-login", work, processor: null, reviewer: null,
      device: true, fingerprint, valid_ms: 60_000,
    });
    await show("defense", {
      status: "findings", writable: true, valid_ms: 60_000, reviewers: null,
      findings: [{ finding, rule: "ssh-login", work: ["recommend"], processor: null }],
    });
    await press("Empfehlung");
    expect(sent()).toEqual([operation("defense", { op: "ask", finding, work })]);
    run.mockClear();
    await show("defense", workReview("f".repeat(64)));
    expect(container.textContent).toContain("Die Vorschau ist abgelaufen. Prüfe erneut.");
    expect(secret()).toBeNull();
    const shown = workReview(finding);
    await show("defense", shown);
    expect(run).not.toHaveBeenCalled();
    await enter(code);
    const started = operation("defense", { op: "start", review, finding, work }, code);
    expect(sent()).toEqual([started]);
    await show("defense", shown);
    expect(alert()).toContain("Die Antwort ging verloren.");
    expect(labels()).toEqual(["Stand abfragen", "Befunde erneut abrufen"]);
    await press("Stand abfragen");
    expect(sent()).toEqual([started, operation("defense", { op: "state" })]);
  });

  it("nimmt Prüfungen einmal zurück und hält Unbekanntes von null getrennt", async () => {
    const control = { kind: "withdraw_checks" };
    const checks = (started_24h: number | null) => ({
      status: "checks", assignment: id, valid_ms: 60_000, state: "allowed", current: null, same_permission: false,
      permitted: null, started_24h, missing: [],
    });
    await show("defense", checks(0));
    expect(container.textContent).toContain("Prüfungen in den letzten 24 Stunden: 0");
    await show("defense", checks(null));
    expect(container.textContent).toContain("Prüfungen in den letzten 24 Stunden: unbekannt");
    await press("Automatische Prüfungen zurücknehmen");
    expect(sent()).toEqual([operation("defense", { op: "propose", control })]);
    run.mockClear();
    const shown = {
      status: "control_review", review, device: false, assignment: id, control, about: {},
      until: { until_revoked: true }, replaces: false, removed: 0, fingerprint, valid_ms: 60_000,
    };
    await show("defense", shown);
    expect(run).not.toHaveBeenCalled();
    await press("Bestätigen");
    await show("defense", shown);
    expect(alert()).toContain("Sie wird nicht erneut gesendet.");
    expect(labels()).toEqual(["Diesen Stand neu lesen"]);
    expect(sent()).toEqual([operation("defense", { op: "settle", review, control })]);
  });

  it("bietet ohne Schreibrecht keine Änderung an", async () => {
    await show("defense", view({ writable: false }));
    expect(container.textContent).toContain("Nur Ansicht.");
    expect(labels()).toEqual(["Erneut öffnen"]);
  });

  it.each([
    { status: "protected", text: "Der Server kann seine Schutzdaten nicht prüfen" },
    { status: "changed", text: "Der Stand auf dem Server hat sich geändert. Es wurde nichts gespeichert." },
    { status: "uncertain", text: "Die Änderung ist nicht bestätigt." },
    { status: "newer", text: "Die Antwort konnte nicht gelesen werden." },
  ])("nennt den Ausgang und wiederholt nichts: $status", async ({ status, text }) => {
    await show("defense", { status });
    expect(alert()).toContain(text);
    expect(labels()).toEqual(["Erneut öffnen"]);
    expect(run).not.toHaveBeenCalled();
  });
});
