// Werkzeuge des Assistenten: Die Seite liest nur auf Klick, verspricht nichts
// und hält Ungeprüftes von Fehlendem und Unbekanntes von null getrennt.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { Session } from "@/lib/assistant";
import { slotTabs } from "..";
import type { State } from "../../useAssistant";
import { readCapabilities } from "../Capabilities";

const session: Session = {
  csrf: "1".repeat(64), selection: "2".repeat(64), expires_in: 899, host: "trusted",
  view: null, pending: false, exportable: false, watching: false, permissions_supported: true,
  domains: ["capabilities"],
};
const tool = (name: string, access: object) => ({ name, access });
const gone = (reason: string, change: object = {}) => ({ kind: "unavailable", reason, ...change });
const view = (change: object = {}) => ({
  status: "view", surface: "conversation", checked_at: "2026-01-02T10:00:00Z", partial: false, parity: null,
  rows: [tool("work_status", { kind: "direct" })], ...change,
});
const run = vi.fn(async (..._: unknown[]) => undefined);
let container: HTMLDivElement;
let root: Root;

async function show(data: unknown) {
  const tab = slotTabs(session, {}).find(({ domain }) => domain === "capabilities");
  if (!tab) throw Error("Reiter fehlt");
  const state: State = data === undefined ? {} : { domains: { capabilities: data } };
  await act(async () => root.render(<tab.View session={session} state={state} busy={false} run={run} />));
}

function button(label: string) {
  return Array.from(container.querySelectorAll("button")).find(row => row.textContent === label);
}

async function press(label: string) {
  const found = button(label);
  if (!found || found.disabled) throw Error("Bedienelement fehlt oder ist gesperrt: " + label);
  await act(async () => { found.click(); });
}

// Der Text zwischen einer Überschrift und der nächsten.
function section(title: string) {
  let node = Array.from(container.querySelectorAll("h4")).find(row => row.textContent === title)?.nextElementSibling;
  let text = "";
  while (node && node.tagName !== "H4") {
    text += node.textContent;
    node = node.nextElementSibling;
  }
  return text;
}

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

describe("Werkzeuge des Assistenten", () => {
  it("hat ohne die Funktion keinen Reiter", () => {
    expect(slotTabs({ ...session, domains: [] }, {}).map(({ domain }) => domain)).not.toContain("capabilities");
    expect(slotTabs(session, {})).toEqual([expect.objectContaining({ domain: "capabilities", label: "Werkzeuge" })]);
  });

  it("fragt erst nach einem Klick und genau nach dem gewählten Bereich", async () => {
    await show(undefined);
    expect(run).not.toHaveBeenCalled();
    await press("Im Chat");
    await press("In der Hintergrundarbeit");
    expect(run.mock.calls.map(([action]) => action)).toEqual(["conversation", "work"]
      .map(surface => ({ action: "domain", domain: "capabilities", operation: { op: "show", surface } })));
  });

  it("trennt verfügbar, Helfer, nur du selbst, fehlt und nicht geprüft", async () => {
    await show(view({ rows: [
      tool("fs.read", { kind: "direct" }),
      tool("shell.exec", { kind: "delegated", roles: ["worker", "reviewer"] }),
      tool("model", { kind: "operator_only", permission: "owner" }),
      tool("git.status", gone("not_granted")),
      tool("hosts.write", gone("node_unreachable", { node: "node-2", feature: "assistant.x.v1" })),
    ] }));
    expect(button("Im Chat")?.getAttribute("aria-pressed")).toBe("true");
    expect(button("In der Hintergrundarbeit")?.getAttribute("aria-pressed")).toBe("false");
    expect(section("Als verfügbar gemeldet")).toBe("Dateien im Arbeitsordner: fs.read");
    expect(section("Nur über einen Helfer")).toBe("Helfer: worker, reviewerBefehle und Programme: shell.exec");
    expect(section("Nur du selbst, nicht der Assistent")).toBe("Andere Werkzeuge: model");
    expect(section("Fehlt")).toBe("Das Recht fehlt.Versionsverlauf (Git): git.status");
    expect(section("Nicht geprüft")).toContain("Der Rechner war nicht erreichbar.Rechner: node-2"
      + "Benötigte Funktion: assistant.x.v1Dateien und Befehle auf deinen Rechnern: hosts.write");
    expect(section("Nicht geprüft")).toContain("Ob ein Werkzeug gerade funktionieren würde.");
    expect(container.textContent).toContain("Es erteilt keine Erlaubnis");
  });

  it("zählt nur, was geprüft ist", async () => {
    const parity = { baseline: 3, available: 0 };
    await show(view({ parity, rows: [tool("fs.read", gone("turn_does_not_allow_tools"))] }));
    expect(container.textContent).toContain("die hier verfügbar sind: 0 von 3");
    expect(container.textContent).toContain("Der Server meldet keine als verfügbar.");
    await show(view({ parity, rows: [tool("fs.read", gone("work_session_unavailable"))] }));
    expect(container.textContent).toContain("Wie viele hier verfügbar sind, ist unbekannt.");
    expect(container.textContent).not.toContain("0 von 3");
    expect(section("Fehlt")).toBe("");
    await show(view({ parity, partial: true, rows: [] }));
    expect(container.textContent).toContain("Wie viele hier verfügbar sind, ist unbekannt.");
    expect(container.textContent).toContain("Das ist nur ein Teil der Liste.");
    expect(container.textContent).not.toContain("Der Server meldet keine als verfügbar.");
    await show(view());
    expect(container.textContent).toContain("Der Server hat nicht verglichen.");
  });

  it("gibt einen unbekannten Grund nicht als bekannten aus", async () => {
    await show(view({ rows: [tool("fs.read", gone("toString"))] }));
    expect(section("Nicht geprüft")).toContain("Unbekannter Grund.");
    expect(section("Fehlt")).toBe("");
  });

  it("sagt, wenn es keine Liste gibt", async () => {
    await show({ status: "changed" });
    expect(container.querySelector("[role=status]")?.textContent).toContain("Lade die Liste neu.");
    await show({ status: "unavailable" });
    expect(container.querySelector("[role=status]")?.textContent).toContain("Über die Werkzeuge sagt das nichts aus.");
    await show({ status: "newer" });
    expect(container.querySelector("[role=status]")?.textContent).toBe("Die Antwort konnte nicht gelesen werden.");
    await show({ status: "unsupported" });
    expect(container.querySelector("[role=status]")?.textContent).toBe("Dieser Server bietet die Liste nicht an.");
    expect(container.querySelector("button")).toBeNull();
  });
});

describe("Antworten der Brücke", () => {
  it("liest die Liste streng", () => {
    expect(readCapabilities(view())).toMatchObject({ status: "view", parity: null, rows: [{ baseline: null }] });
    const direct = tool("fs.read", { kind: "direct" });
    for (const wrong of [
      { surface: "all" }, { checked_at: "gestern" }, { partial: undefined }, { parity: undefined },
      { parity: { baseline: 1, available: 2 } }, { rows: null }, { rows: [direct, direct] },
      { rows: [tool("", { kind: "direct" })] }, { rows: [tool("fs.read", { kind: "newer" })] },
      { rows: [tool("fs.read", { kind: "delegated", roles: [] })] }, { rows: [tool("fs.read", { kind: "unavailable" })] },
    ]) expect(readCapabilities(view(wrong))).toBeUndefined();
    expect(readCapabilities(null)).toBeUndefined();
  });
});
