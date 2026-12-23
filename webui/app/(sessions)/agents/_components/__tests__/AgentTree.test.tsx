// Tests der Agentenansicht (Knoten UI-03) in einem echten React-Baum gegen
// ersetzte Antworten. Geprüft wird vor allem, dass „unbekannt", „keine" und
// „veraltet" verschieden aussehen.
import { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { OperationResult } from "@/lib/webClient";

import * as webRoutes from "../../_lib/webRoutes";
import { AgentTree } from "../AgentTree";

type Ask = (session?: string, after?: string) => Promise<OperationResult | undefined>;

const ok = (page: unknown): OperationResult => ({ ok: true, text: JSON.stringify(page) });

function wireNode(id: string, parent: string | null, more: object = {}) {
  return {
    id,
    parent,
    depth: 0,
    role: `Rolle ${id}`,
    kind: "background",
    activity: { state: "working" },
    task: null,
    started_at: null,
    job_work_id: null,
    last_milestone: null,
    tokens: null,
    tool_calls: null,
    model: null,
    ...more,
  };
}

function graph(root: string, more: object = {}) {
  return {
    revision: "r1",
    checked_at: "2026-12-01T10:00:00Z",
    unchanged: false,
    tree: {
      schema_version: 1,
      generated_at: "2026-12-01T10:00:00Z",
      root,
      nodes: [wireNode(root, null)],
      truncated: false,
      omitted: 0,
    },
    orphans: [],
    orphans_omitted: 0,
    jobs: [],
    jobs_truncated: false,
    ...more,
  };
}

const CHATS = [
  { id: "chat-1", title: "Erster", state: "running", updated_at: "2026-12-01T10:00:00Z" },
  { id: "chat-2", title: null, state: "later", updated_at: "2026-12-01T09:00:00Z" },
];

function page(session: string | undefined, shown: unknown, host = "running") {
  return {
    host,
    chats: CHATS,
    chats_truncated: false,
    session: session ?? null,
    graph: session === undefined ? null : shown,
  };
}

describe("AgentTree", () => {
  let container: HTMLDivElement;
  let root: Root;
  let visibility: DocumentVisibilityState;

  beforeEach(() => {
    // Nur der Takt der Ansicht: `act` braucht die übrigen Zeitgeber selbst.
    vi.useFakeTimers({ toFake: ["setInterval", "clearInterval"] });
    vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
    visibility = "visible";
    vi.spyOn(document, "visibilityState", "get").mockImplementation(() => visibility);
    vi.spyOn(webRoutes, "resolveAgentTreeRoute").mockReturnValue({
      operation: "agents.graph",
      path: "/api/agents/graph",
      method: "POST",
      permission: "Observer",
      approval: "None",
    });
    container = document.createElement("div");
    document.body.append(container);
    root = createRoot(container);
  });

  afterEach(async () => {
    await act(async () => root.unmount());
    container.remove();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  async function open(ask: Ask) {
    const spy = vi.spyOn(webRoutes, "fetchAgentTree").mockImplementation(ask);
    await act(async () => root.render(<AgentTree />));
    return spy;
  }

  const tick = () =>
    act(async () => {
      vi.advanceTimersByTime(5000);
    });

  function find(testId: string): HTMLElement | null {
    return container.querySelector<HTMLElement>(`[data-testid="${testId}"]`);
  }

  async function choose(session: string): Promise<void> {
    const select = container.querySelector("select");
    if (select === null) {
      throw new Error("Auswahl fehlt");
    }
    await act(async () => {
      select.value = session;
      select.dispatchEvent(new Event("change", { bubbles: true }));
    });
  }

  it("sagt ohne Sitzungs-Host, dass nichts bekannt ist", async () => {
    await open(async () =>
      ok({ host: "no_host", chats: null, chats_truncated: false, session: null, graph: null }),
    );
    expect(find("agent-no-host")).not.toBeNull();
    expect(container.querySelector("select")).toBeNull();
    expect(find("agent-jobs-none")).toBeNull();
  });

  it("nennt einen Host ohne Angebot und einen Host ohne Chats", async () => {
    await open(async (session) =>
      session === undefined ? ok(page(session, null)) : ok(page(session, null, "unsupported")),
    );
    expect(find("agent-unsupported")).not.toBeNull();
    expect(container.querySelector("select")).not.toBeNull();
    await act(async () => root.unmount());
    root = createRoot(container);
    await open(async () => ok({ ...page(undefined, null), chats: [] }));
    expect(find("agent-no-chats")).not.toBeNull();
  });

  it("wählt den ersten Chat und zeigt Werte, die niemand kennt, als unbekannt", async () => {
    const ask = await open(async (session) => ok(page(session, graph("chat-1", { jobs: null }))));
    expect(ask.mock.calls).toEqual([[], ["chat-1", undefined]]);
    expect(find("agent-jobs-unknown")).not.toBeNull();
    expect(find("agent-jobs-none")).toBeNull();
    const values = Array.from(container.querySelectorAll("pre")).map((pre) => pre.textContent);
    expect(values.filter((value) => value === "unbekannt")).toHaveLength(4);
    expect(values).not.toContain("0");
    const options = Array.from(container.querySelectorAll("option")).map((el) => el.textContent);
    expect(options).toEqual(["Erster — läuft", "chat-2 — unbekannt"]);
    expect(container.querySelector("button")).toBeNull();
  });

  it("unterscheidet keine Jobs von unbekannten Jobs", async () => {
    await open(async (session) => ok(page(session, graph("chat-1"))));
    expect(find("agent-jobs-none")).not.toBeNull();
    expect(find("agent-jobs-unknown")).toBeNull();
  });

  it("zeigt Agenten ohne bekannten übergeordneten Agenten getrennt und als Text", async () => {
    const orphan = wireNode("lost", "gone", { role: "<img src=x onerror=alert(1)>" });
    await open(async (session) =>
      ok(page(session, graph("chat-1", { orphans: [orphan], orphans_omitted: 2 }))),
    );
    const group = container.querySelector(
      '[aria-label="Agenten ohne bekannten übergeordneten Agenten"]',
    );
    expect(group?.textContent).toContain("<img src=x onerror=alert(1)>");
    expect(group?.textContent).toContain("Nicht gezeigte Agenten dieser Gruppe: 2");
    expect(container.querySelector("img")).toBeNull();
  });

  it("fragt mit der letzten Revision und behält bei unveränderter Antwort den Baum", async () => {
    let reads = 0;
    const ask = await open(async (session) => {
      if (session === undefined) {
        return ok(page(session, null));
      }
      reads += 1;
      return ok(
        page(
          session,
          reads === 1
            ? graph("chat-1")
            : graph("chat-1", {
                unchanged: true,
                tree: null,
                jobs: null,
                checked_at: "2026-12-01T10:00:05Z",
              }),
        ),
      );
    });
    await tick();
    expect(ask).toHaveBeenLastCalledWith("chat-1", "r1");
    expect(container.textContent).toContain("Rolle chat-1");
    expect(container.textContent).toContain("2026-12-01T10:00:05Z");
    expect(find("agent-jobs-none")).not.toBeNull();
    expect(find("agent-read-problem")).toBeNull();
  });

  it("markiert die alte Ansicht nach einem Fehler und leert sie ohne Host", async () => {
    let mode: "fine" | "failing" | "gone" = "fine";
    await open(async (session) => {
      if (mode === "failing") {
        return { ok: false, status: 503, error: "keine Antwort" };
      }
      return mode === "gone"
        ? ok({ host: "no_host", chats: null, chats_truncated: false, session: null, graph: null })
        : ok(page(session, graph("chat-1")));
    });
    mode = "failing";
    await tick();
    expect(find("agent-read-problem")?.textContent).toContain("Möglicherweise veraltet");
    expect(container.textContent).toContain("Rolle chat-1");
    mode = "gone";
    await tick();
    expect(find("agent-no-host")).not.toBeNull();
    expect(container.textContent).not.toContain("Rolle chat-1");
  });

  it("liest nach einem unbekannten Chat nur noch die Liste", async () => {
    let known = true;
    const ask = await open(async (session) => {
      if (session !== undefined && !known) {
        return { ok: false, status: 400, error: "unbekannter Chat" };
      }
      const answer = page(session, graph("chat-1"));
      return ok(known ? answer : { ...answer, chats: CHATS.slice(1) });
    });
    known = false;
    await tick();
    await tick();
    expect(ask.mock.calls.at(-1)).toEqual([]);
    expect(find("agent-read-problem")?.textContent).toContain("unbekannter Chat");
    expect(container.querySelector("option")?.textContent).toBe("chat-1 (nicht in der Liste)");
  });

  it("verwirft die Antwort zu einem abgewählten Chat und fragt nie doppelt", async () => {
    const waiting: ((result: OperationResult) => void)[] = [];
    const ask = await open(async (session) =>
      session === undefined
        ? ok(page(session, null))
        : new Promise<OperationResult>((resolve) => waiting.push(resolve)),
    );
    await tick();
    expect(ask).toHaveBeenCalledTimes(2);
    await choose("chat-2");
    expect(ask).toHaveBeenCalledTimes(2);
    await act(async () => waiting[0]?.(ok(page("chat-1", graph("chat-1")))));
    expect(container.textContent).not.toContain("Rolle chat-1");
    expect(ask).toHaveBeenLastCalledWith("chat-2", undefined);
    await act(async () => waiting[1]?.(ok(page("chat-2", graph("chat-2")))));
    expect(container.textContent).toContain("Rolle chat-2");
  });

  it("liest nicht, solange die Seite verborgen ist, und nach dem Schließen nie", async () => {
    const ask = await open(async (session) => ok(page(session, graph("chat-1"))));
    visibility = "hidden";
    await tick();
    expect(ask).toHaveBeenCalledTimes(2);
    visibility = "visible";
    await act(async () => document.dispatchEvent(new Event("visibilitychange")));
    expect(ask).toHaveBeenCalledTimes(3);
    await act(async () => root.unmount());
    await tick();
    expect(ask).toHaveBeenCalledTimes(3);
    root = createRoot(container);
  });
});
