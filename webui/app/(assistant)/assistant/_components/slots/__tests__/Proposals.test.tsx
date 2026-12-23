// Vorschläge und Ergebnisse: Nichts wirkt ohne Vorschau und Bestätigung. Eine
// Entscheidung ohne Antwort wird nie erneut gesendet, nur ihr Stand gelesen.
import { act, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { History, Message, Session } from "@/lib/assistant";
import { SlotHeaders, SlotMessages, slotTabs } from "..";
import type { State } from "../../useAssistant";
import { followUp, readResultDecision } from "../ResultDecision";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["proposals"],
};
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function render(node: ReactNode) {
  await act(async () => root.render(node));
}

function button(label: string) {
  return Array.from(container.querySelectorAll("button")).find(row => row.textContent === label);
}

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

const labels = () => Array.from(container.querySelectorAll("button")).map(row => row.textContent);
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

describe("Vorschläge", () => {
  const operation = (value: unknown) => ({ action: "domain", domain: "proposals", operation: value });
  const messages: Message[] = [
    { id: "m1", role: "user", text: "Frage", opening: false, truncated: false, more: null },
    { id: "m2", role: "assistant", text: "Antwort", opening: false, truncated: false, more: null },
  ];
  const row = (change: object = {}) => ({
    id: "p1", message: "m1", body: { kind: "note", text: "Milch kaufen" }, state: "pending", question: null,
    candidates: [], block: null, receipt: null, expires_at: "2030-01-01T10:00:00Z", confirm: true, dismiss: true,
    retract: false, unsettled: false, ...change,
  });
  const answer = (change: object = {}) => ({
    status: "proposals", thread: null, writable: true, partial: false, rows: [row()], outcome: null, review: null,
    ...change,
  });
  const token = "a".repeat(64);
  const review = (change: object = {}) => ({ review: token, id: "p1", decision: "confirm", valid_ms: 60_000, ...change });

  async function show(data: unknown, thread: string | null = null) {
    const history: History = { messages, older: null, head: "h", thread };
    const state: State = data === undefined ? { history } : { history, domains: { proposals: data } };
    const props = { session, state, busy: false, run };
    await render(<>
      <SlotHeaders {...props} />
      {messages.map(message => <SlotMessages key={message.id} {...props} message={message} />)}
    </>);
  }

  it("bestätigt erst nach der Vorschau und genau diese", async () => {
    await show(answer());
    expect(container.textContent).toContain("Milch kaufen");
    expect(button("Jetzt bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
    await press("Prüfen und bestätigen");
    expect(operations()).toEqual([operation({ op: "preview", id: "p1", decision: "confirm" })]);
    run.mockClear();
    await show(answer({ review: review() }));
    expect(container.textContent).toContain("Milch kaufen");
    expect(container.textContent).toContain("Genau diese Wirkung wird einmal ausgeführt.");
    // Jedes Lesen im Hintergrund würde die offene Vorschau beenden.
    await wait(30_000);
    expect(run).not.toHaveBeenCalled();
    await press("Jetzt bestätigen");
    expect(operations()).toEqual([operation({ op: "apply", review: token })]);
  });

  it("verlängert eine Vorschau nicht durch erneutes Anzeigen", async () => {
    const data = answer({ review: review({ valid_ms: 5_000 }) });
    await show(data);
    await wait(4_000);
    await show(undefined);
    await show(data);
    expect(button("Jetzt bestätigen")).toBeDefined();
    await wait(1_000);
    expect(container.textContent).toContain("Die Prüfung ist abgelaufen. Bitte erneut prüfen.");
    expect(button("Jetzt bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("liest nach einer fehlenden Antwort nur den Stand und das begrenzt oft", async () => {
    const lost = () => answer({
      rows: [row({ unsettled: true })], outcome: { kind: "uncertain", id: "p1", reason: null },
    });
    await show(lost());
    expect(container.textContent).toContain("Die Antwort fehlt. Die Entscheidung wird nicht erneut gesendet.");
    expect(button("Stand prüfen")).toBeDefined();
    expect(button("Prüfen und bestätigen")).toBeUndefined();
    expect(button("Jetzt bestätigen")).toBeUndefined();
    for (const delay of [2_000, 4_000, 8_000, 15_000, 30_000]) {
      await wait(delay);
      await show(lost());
    }
    await wait(120_000);
    // Die Liste wird daneben gelesen. Alles andere darf nur den Stand erfragen.
    const list = JSON.stringify(operation({ op: "list" }));
    expect(operations().filter(action => JSON.stringify(action) !== list))
      .toEqual(Array.from({ length: 5 }, () => operation({ op: "status", id: "p1" })));
  });

  it.each<[string, string | null, string]>([
    ["refused", "paused",
      "Der Server hat das nicht zugelassen. Es wurde nichts geändert. Neue Arbeit ist gerade pausiert."],
    ["protected", null, "Dieses Gerät darf hier nicht entscheiden. Es wurde nichts geändert."],
  ])("nennt eine Ablehnung (%s) als solche", async (kind, reason, text) => {
    await show(answer({ outcome: { kind, id: "p1", reason } }));
    expect(container.textContent).toContain(text);
    expect(button("Jetzt bestätigen")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("zeigt eine unlesbare Antwort nicht an und fragt nicht nach", async () => {
    await show(answer({ rows: "x" }));
    expect(container.childNodes).toHaveLength(0);
    run.mockClear();
    await wait(60_000);
    expect(run).not.toHaveBeenCalled();
  });

  it("lässt nichts bestätigen, was die Seite nicht ganz zeigen kann", async () => {
    const rows = [row({ body: { kind: "newer" } })];
    for (const data of [answer({ rows }), answer({ rows, review: review() })]) {
      await show(data);
      expect(container.textContent).toContain("Dieser Vorschlag wird von dieser Seite nicht unterstützt.");
      expect(button("Prüfen und bestätigen")).toBeUndefined();
      expect(button("Jetzt bestätigen")).toBeUndefined();
      expect(button("Verwerfen")).toBeDefined();
    }
  });

  it("bietet einem lesenden Gerät keine Entscheidung an", async () => {
    await show(answer({ writable: false }));
    expect(container.textContent).toContain("Milch kaufen");
    expect(container.textContent).toContain("Dieses Gerät darf Vorschläge nur lesen.");
    expect(labels()).toEqual([]);
  });

  it("zeigt Vorschläge nur in ihrem eigenen Gespräch", async () => {
    const main = answer();
    await show(main);
    await wait(0);
    run.mockClear();
    await show(main, "thread-1");
    expect(container.textContent).not.toContain("Milch kaufen");
    await wait(0);
    expect(operations()).toEqual([operation({ op: "list" })]);
    const named = answer({ thread: "thread-1", rows: [row({ body: { kind: "note", text: "Nur hier" } })] });
    await show(named, "thread-1");
    expect(container.textContent).toContain("Vorschläge aus diesem Gespräch (1)");
    expect(container.textContent).toContain("Nur hier");
    await show(named);
    expect(container.textContent).not.toContain("Nur hier");
    // Ein Projekt mit eigenem Gedächtnis hat keine Vorschläge.
    await show(named, "project-" + "a".repeat(64));
    expect(container.childNodes).toHaveLength(0);
    run.mockClear();
    await wait(60_000);
    expect(run).not.toHaveBeenCalled();
  });
});

describe("Ergebnisse", () => {
  const current: Session = { ...session, domains: ["result_decision"] };
  const operation = (value: unknown) => ({ action: "domain", domain: "result_decision", operation: value });
  const listed = (change: object = {}) => ({
    item: "a", title: null, from: "helper", server: "node-b", updated_at: "2026-01-02T10:00:00Z", open: true,
    can_open: true, ...change,
  });
  const results = (change: object = {}) => ({
    status: "results", valid_ms: 60_000, partial: false, other_servers: "included", rows: [listed()], ...change,
  });
  const result = (change: object = {}) => ({
    status: "result", valid_ms: 60_000, writable: true, peer: true, comparable: true,
    content: {
      kind: "peer", from: "helper", server: "node-b", work_kind: "analysis", state: "completed", receipt: "r",
      output: null,
    },
    current: null, history: [], ...change,
  });
  const compared = (item: string, change: object = {}) => ({
    item, from: "helper", server: null, outcomes: ["met"], output: null, gap: null, ...change,
  });
  const output = { findings: ["Fund"], limitations: [], open_questions: [], checks: [] };
  const comparison = (rows: unknown[]) => ({
    status: "comparison", valid_ms: 60_000, partial: false, criteria: ["Vollständig"], rows,
  });
  const review = (change: object = {}) => ({
    status: "review", valid_ms: 60_000, review: "r1", decision: "accepted", note: "Bitte Quelle nennen", peer: false,
    ...change,
  });

  async function show(data: unknown) {
    const state: State = data === undefined ? {} : { domains: { result_decision: data } };
    const tab = slotTabs(current, state).find(({ domain }) => domain === "result_decision");
    if (!tab) throw Error("Reiter fehlt");
    await render(<tab.View session={current} state={state} busy={false} run={run} />);
  }

  function note() {
    const found = container.querySelector("textarea");
    if (!found) throw Error("Notiz fehlt");
    return found;
  }

  async function write(text: string) {
    const input = note();
    await act(async () => {
      Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, "value")?.set?.call(input, text);
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
  }

  it("nennt den anderen Server und öffnet nur mit dem Recht dazu", async () => {
    await show(results());
    expect(container.querySelector("h4")?.textContent).toBe("Beitrag von helper · Server node-b");
    await press("Ergebnis öffnen");
    expect(operations()).toEqual([operation({ op: "open", item: "a" })]);
    await show(results({ rows: [listed({ can_open: false })] }));
    expect(container.querySelector("h4")?.textContent).toBe("Beitrag von helper · Server node-b");
    expect(button("Ergebnis öffnen")).toBeUndefined();
  });

  it("unterscheidet verborgene und nicht angebotene Ergebnisse von keinen", async () => {
    await show(results({ rows: [], partial: true, other_servers: "hidden" }));
    expect(container.textContent)
      .toContain("Ergebnisse von anderen Servern sieht nur ein Gerät, das entscheiden darf.");
    expect(container.textContent).not.toContain("Keine fertigen Ergebnisse");
    await show(results({ rows: [], other_servers: "not_offered" }));
    expect(container.textContent).toContain("Ergebnisse von anderen Servern sind auf diesem Server nicht verfügbar.");
  });

  it("zeigt ein fremdes Ergebnis als ungeprüft", async () => {
    await show(result());
    expect(container.textContent).toContain("ungeprüfter Hinweis, kein Nachweis");
    expect(container.textContent).toContain("Analyse · Als fertig gemeldet");
    expect(container.textContent).toContain("Der Inhalt kann hier nicht gezeigt werden.");
    expect(container.textContent).not.toContain("Nur eine Datei wurde geprüft");
    await press("Mit den anderen Antworten vergleichen");
    expect(operations()).toEqual([operation({ op: "compare" })]);
    await show(result({ comparable: false }));
    expect(button("Mit den anderen Antworten vergleichen")).toBeUndefined();
  });

  it("vergleicht Antworten, ohne eine Lücke zu verdecken", async () => {
    await show(comparison([
      compared("a", { output }), compared("b", { server: "node-b", outcomes: ["not_met"] }),
      compared("c", { outcomes: [], gap: "unconfirmed" }),
    ]));
    expect(container.textContent).toContain("Widerspruch");
    expect(container.textContent).toContain("Dieser Text ist zu lang für den Vergleich.");
    expect(container.textContent).toContain("Der Ausgang dieser Arbeit ist nicht bestätigt.");
    expect(labels().filter(label => label === "Ergebnis öffnen")).toHaveLength(2);
  });

  it("speichert genau die geprüfte Entscheidung und wiederholt sie nicht", async () => {
    await show(result());
    expect(button("Rückfrage stellen")?.disabled).toBe(true);
    await write("Bitte Quelle nennen");
    expect(button("Rückfrage stellen")?.disabled).toBe(false);
    expect(run).not.toHaveBeenCalled();
    await press("Annehmen");
    expect(operations()).toEqual([operation({ op: "preview", decision: "accepted", note: "Bitte Quelle nennen" })]);
    run.mockClear();
    await show(review());
    expect(container.textContent).toContain("Bitte Quelle nennen");
    expect(run).not.toHaveBeenCalled();
    await press("Diese Entscheidung speichern");
    expect(operations()).toEqual([operation({ op: "apply", review: "r1" })]);
    run.mockClear();
    await show({ status: "uncertain" });
    expect(container.textContent).toContain("Das Ergebnis ist unbekannt. Lade neu, bevor du etwas änderst.");
    expect(labels()).toEqual(["Neu laden"]);
    await wait(120_000);
    expect(run).not.toHaveBeenCalled();
  });

  it("speichert nach Ablauf der Vorschau nichts mehr", async () => {
    await show(review({ valid_ms: 5_000 }));
    expect(button("Diese Entscheidung speichern")).toBeDefined();
    await wait(5_000);
    expect(container.textContent).toContain("Die Ansicht ist abgelaufen.");
    expect(button("Diese Entscheidung speichern")).toBeUndefined();
    expect(run).not.toHaveBeenCalled();
  });

  it("verlangt das Recht und trägt keine Notiz zu einem anderen Ergebnis", async () => {
    await show(result({ writable: false }));
    expect(container.textContent).toContain("Dieses Gerät kann Ergebnisse nur ansehen.");
    expect(button("Annehmen")).toBeUndefined();
    await show(result());
    await write("Geheim");
    expect(note().value).toBe("Geheim");
    await show(undefined);
    await show(result());
    expect(note().value).toBe("");
  });

  it("bereitet eine Rückfrage nur vor", async () => {
    await show({
      status: "saved", replay: false, peer: true, record: {
        revision: "1", decision: "clarification_requested", note: "Warum?", decided_at: "2026-01-02T10:00:00Z",
        receipt: "r",
      },
    });
    expect(followUp("Warum?", true)).toBe("Rückfrage zu einem Ergebnis von einem anderen Server:\nWarum?");
    expect(followUp("Warum?", false)).toBe("Rückfrage zu einem deiner Ergebnisse:\nWarum?");
    expect(note().value).toBe(followUp("Warum?", true));
    expect(container.textContent).toContain("Es wurde nichts gesendet.");
    expect(run).not.toHaveBeenCalled();
  });

  it("liest Antworten streng", () => {
    expect(readResultDecision({ status: "missing", reason: null })).toEqual({ status: "missing", reason: null });
    expect(readResultDecision(results())).toBeDefined();
    expect(readResultDecision(comparison([compared("a", { output }), compared("b")]))).toBeDefined();
    for (const wrong of [
      { status: "missing", reason: "other" }, results({ other_servers: "other" }),
      results({ rows: [listed(), listed()] }),
      comparison([compared("a", { outcomes: [], output, gap: "failed" })]),
      comparison([compared("a", { outcomes: ["met", "met"] })]), comparison([compared("a"), compared("a")]),
    ]) expect(readResultDecision(wrong)).toBeUndefined();
  });
});
