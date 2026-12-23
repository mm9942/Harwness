// Beobachtungen: Vor der Vorschau und der Bestätigung wird nichts geändert, die
// Bestätigung geht einmal und unverändert zurück, und Unbekanntes bleibt unbekannt.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Session } from "@/lib/assistant";
import { slotTabs } from "..";
import type { State } from "../../useAssistant";
import { readWatches } from "../Watches";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["watches"],
};
const until = "2026-01-02T10:00:00Z";
const token = "a".repeat(64);
const row = (change: object = {}) => ({
  id: "watch-1", revision: "3", source: { kind: "session", session: "sess-1" },
  predicate: { kind: "events", on: ["completed", "failed"] }, label: "Bauauftrag", status: "active",
  freshness: "fresh", last_verified_at: null, gap: null, events: 2, last_event_at: null, expires_at: null,
  max_events: null, ...change,
});
const list = (change: object = {}) => ({
  status: "watches", valid_ms: 60_000, writable: true, sharing: "7", rows: [row()], next: null, total: 1,
  decisions: null, ...change,
});
// Die Seite kennt `later` nicht und muss es trotzdem unverändert zurückgeben.
const exact = {
  kind: "create", id: "watch-new", source: { kind: "session", session: "sess-1" },
  predicate: { kind: "events", on: ["waiting", "completed", "failed"] }, expires_at: until, max_events: 1,
  later: "unverändert",
};
const review = (change: object = {}) => ({
  status: "review", valid_ms: 60_000, sharing: "8", change: exact, label: "Bauauftrag", review: token,
  review_until: until, ...change,
});
const asking = () => ({ status: "asking", sharing: "8", change: exact });
const off = { switch: null, recent: [], writable: true };

const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function show(data: unknown, { busy = false, pending = false } = {}) {
  const tab = slotTabs(session, {}).find(({ domain }) => domain === "watches");
  if (!tab) throw Error("Reiter fehlt");
  const state: State = data === undefined ? {} : { domains: { watches: data } };
  await act(async () => root.render(<tab.View session={{ ...session, pending }} state={state} busy={busy} run={run} />));
}

const buttons = () => Array.from(container.querySelectorAll("button"));
const button = (label: string) => buttons().find(found => found.textContent === label);
const labels = () => buttons().map(found => found.textContent);

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

function field(text: string) {
  const label = Array.from(container.querySelectorAll("label")).find(found => found.textContent?.startsWith(text));
  const found = label?.querySelector<HTMLInputElement | HTMLSelectElement>("input, select");
  if (!found) throw Error("Feld fehlt: " + text);
  return found;
}

async function choose(text: string, value: string) {
  const select = field(text);
  await act(async () => {
    select.value = value;
    select.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

async function type(text: string, value: string) {
  const input = field(text);
  await act(async () => {
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, "value")?.set?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
  });
}

// Muss vor der ersten Darstellung stehen, weil die Fristen ab der Ankunft zählen.
const holdTime = () => vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "performance"] });
const pass = (ms: number) => act(async () => { vi.advanceTimersByTime(ms); });

const sent = () => run.mock.calls.map(([action]) => action);
const operation = (value: unknown) => ({ action: "domain", domain: "watches", operation: value });
const applied = operation({ op: "apply", sharing: "8", change: exact, review: token, review_until: until });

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

describe("Beobachtungen", () => {
  it("legt erst nach Vorschau und Bestätigung an und sendet genau das Geprüfte einmal", async () => {
    await show(undefined);
    expect(run).not.toHaveBeenCalled();
    await press("Beobachtungen anzeigen");
    expect(sent()).toEqual([operation({ op: "page", sharing: null, after: null })]);
    run.mockClear();

    await show(list());
    await press("Neue Beobachtung");
    await choose("Was soll beobachtet werden?", "session");
    await type("Kennung", "sess-1 ");
    expect(button("Prüfen")?.disabled).toBe(true);
    await type("Kennung", "sess-1");
    expect(button("Prüfen")?.disabled).toBe(false);
    expect(run).not.toHaveBeenCalled();
    await press("Prüfen");
    expect(sent()).toEqual([operation({ op: "preview", sharing: "7", change: {
      kind: "create", source: { kind: "session", session: "sess-1" },
      predicate: { kind: "events", on: ["waiting", "completed", "failed"] }, days: 7, max_events: 1,
    } })]);
    run.mockClear();

    const shown = review();
    await show(shown);
    expect(container.textContent).toContain("Diese Beobachtung anlegen?");
    expect(container.textContent).toContain("Bauauftrag");
    expect(run).not.toHaveBeenCalled();
    await press("Bestätigen");
    expect(sent()).toEqual([applied]);
    // Ohne neue Antwort ist der Ausgang unbekannt. Nur neues Lesen bleibt.
    await show(shown);
    expect(container.textContent).toContain("Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.");
    expect(labels()).toEqual(["Zur Liste"]);
    await show(shown, { busy: true });
    expect(container.textContent).toContain("Wird gespeichert …");
    expect(sent()).toEqual([applied]);
  });

  it("beendet nur die Beobachtung in der gelesenen Fassung", async () => {
    await show(list());
    await press("Diese Beobachtung beenden");
    expect(sent()).toEqual([operation({
      op: "preview", sharing: "7", change: { kind: "remove", id: "watch-1", expected: "3" },
    })]);
    await show(review({ change: { kind: "remove", id: "watch-1", expected: "4" } }));
    expect(container.textContent).toContain("Die Antwort konnte nicht gelesen werden.");
    expect(button("Bestätigen")).toBeUndefined();
    await show(review({ change: { kind: "remove", id: "watch-1", expected: "3" } }));
    expect(container.textContent).toContain("Diese Beobachtung beenden?");
    expect(button("Bestätigen")).toBeDefined();
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("bietet eine abgelaufene Vorschau nicht mehr an", async () => {
    holdTime();
    await show(review({ valid_ms: 5_000 }));
    expect(button("Bestätigen")).toBeDefined();
    await pass(5_000);
    expect(container.textContent).toContain("Der Stand ist nicht mehr aktuell. Lade ihn neu.");
    expect(button("Bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("wiederholt nur dieselbe Anfrage und nur bis zum Ende der Vorschau", async () => {
    holdTime();
    await show(review({ valid_ms: 5_000 }));
    await press("Bestätigen");
    await show(asking());
    expect(container.textContent).toContain("Der andere Server wird gefragt. Dieselbe Anfrage wird wiederholt.");
    await pass(1_999);
    expect(sent()).toEqual([applied]);
    await pass(1);
    expect(sent()).toEqual([applied, applied]);
    await show(asking());
    expect(container.textContent).toContain("Der andere Server wird noch gefragt. Es wurde nichts geändert.");
    expect(labels()).toEqual(["Erneut fragen", "Zur Liste"]);
    await pass(60_000);
    expect(run).toHaveBeenCalledTimes(2);
    await press("Erneut fragen");
    expect(run).toHaveBeenCalledTimes(2);
    expect(labels()).toEqual(["Zur Liste"]);
  });

  it.each([
    { data: { status: "protected" }, text: "Das ist für dieses Gerät nicht erlaubt. Es wurde nichts geändert." },
    { data: { status: "protected", reason: "no_right" },
      text: "Dieser Server lässt diesen Assistenten eine solche Quelle nicht sehen." },
    { data: { status: "protected", reason: "toString" },
      text: "aus einem Grund abgelehnt, den diese Version nicht kennt" },
    { data: { status: "uncertain" }, text: "Das Ergebnis ist unbekannt." },
    { data: { status: "newer" }, text: "Die Antwort konnte nicht gelesen werden." },
  ])("nennt den Ausgang und tut von selbst nichts: $text", async ({ data, text }) => {
    await show(data);
    expect(container.textContent).toContain(text);
    expect(labels()).toEqual(["Zur Liste"]);
    expect(run).not.toHaveBeenCalled();
  });

  it("bietet ohne Schreibrecht nichts an und sperrt alles bei einer offenen Nachricht", async () => {
    await show(list({ writable: false, decisions: off }));
    expect(container.textContent).toContain("Dieses Gerät darf die Beobachtungen nur lesen.");
    expect(labels()).toEqual(["Neu laden"]);
    await show(list({ decisions: off }), { pending: true });
    expect(labels()).toContain("Neue Beobachtung");
    expect(buttons().every(found => found.disabled)).toBe(true);
  });

  it("schaltet Entscheidungen erst nach der Prüfung der Grenzen ein", async () => {
    const limits = { per_day: 4, quiet_from_minute: 1_320, quiet_until_minute: 480 };
    const change = { kind: "decisions", change: { kind: "on", limits } };
    const terms = { time_zone: "Europe/Berlin", provider: "anbieter", model: "modell", effort: null };
    const decisionsReview = (part: object = {}) => ({
      status: "decisions_review", valid_ms: 60_000, sharing: "8", change, terms, review: token, review_until: until,
      ...part,
    });
    await show(list({ decisions: off }));
    await press("Entscheidungen einschalten");
    expect(container.textContent).toContain("Entwurf. Noch ist nichts umgeschaltet.");
    expect(run).not.toHaveBeenCalled();
    await press("Diese Grenzen prüfen");
    expect(sent()).toEqual([operation({ op: "preview", sharing: "7", change })]);
    run.mockClear();
    await show(decisionsReview());
    expect(run).not.toHaveBeenCalled();
    await press("Mit diesen Grenzen einschalten");
    expect(sent()).toEqual([operation({ op: "apply", sharing: "8", change, review: token, review_until: until })]);
    expect(labels()).toEqual(["Zur Liste"]);
    // Ohne die Bedingungen kann niemand beurteilen, was eingeschaltet wird.
    await show(decisionsReview({ terms: null }));
    expect(container.textContent).toContain("Die Antwort konnte nicht gelesen werden.");
    expect(button("Mit diesen Grenzen einschalten")).toBeUndefined();
    await show(list({ decisions: {
      ...off, switch: { limits, time_zone: "Europe/Berlin", used_today: null, waits_for: null },
    } }));
    expect(container.textContent).toContain("unbekannt, höchstens 4");
    expect(container.textContent).not.toContain("0 von 4");
    expect(run).toHaveBeenCalledTimes(1);
  });

  it("liest Listen streng, aber unlesbare Entscheidungen verdecken sie nicht", () => {
    expect(readWatches(list())).toBeDefined();
    for (const wrong of [
      { writable: undefined }, { valid_ms: 90_001 }, { sharing: 7 }, { rows: [row(), row()] },
      { rows: [row({ revision: 3 })] },
      { rows: [row({ source: { kind: "approvals" }, predicate: { kind: "events", on: ["completed"] } })] },
    ]) expect(readWatches(list(wrong))).toBeUndefined();
    expect(readWatches(list({ decisions: { switch: "x" } }))).toMatchObject({ status: "watches", decisions: "unread" });
  });
});
