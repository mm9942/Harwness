// Tests für den Baum und das strenge Lesen von `agents.graph` (Knoten UI-03).
import { describe, expect, it } from "vitest";

import { buildAgentForest, parseAgentsPage, type AgentNode, type AgentTreeNode } from "../buildTree";

function node(id: string, parent: string | null): AgentNode {
  return {
    id,
    parent,
    role: id,
    kind: "foreground",
    activity: "working",
    reason: null,
    task: null,
    startedAt: null,
    milestone: null,
    tokens: null,
    toolCalls: null,
    model: null,
    omittedChildren: 0,
  };
}

/** `a(b c)`: ein Agent mit zwei Unteragenten. */
function shape(tree: AgentTreeNode): string {
  const children = tree.children.map(shape).join(" ");
  return children === "" ? tree.node.id : `${tree.node.id}(${children})`;
}

describe("buildAgentForest", () => {
  it("baut den Baum aus dem genannten übergeordneten Agenten", () => {
    const forest = buildAgentForest("root", [
      node("root", null),
      node("a", "root"),
      node("a1", "a"),
      node("b", "root"),
    ]);
    expect(forest && shape(forest.root)).toBe("root(a(a1) b)");
    expect(forest?.orphans).toEqual([]);
  });

  it("stellt einen Agenten ohne bekannten übergeordneten Agenten nie in den Baum", () => {
    const forest = buildAgentForest("root", [
      node("root", null),
      node("lost", "gone"),
      node("below", "lost"),
      node("free", null),
    ]);
    expect(forest && shape(forest.root)).toBe("root");
    expect(forest?.orphans.map(shape)).toEqual(["lost(below)", "free"]);
  });

  it("endet bei einem Kreis und zeigt jeden Agenten genau einmal", () => {
    const forest = buildAgentForest("root", [
      node("root", null),
      node("x", "y"),
      node("y", "x"),
      node("self", "self"),
    ]);
    expect(forest && shape(forest.root)).toBe("root");
    expect(forest?.orphans.map(shape)).toEqual(["x(y)", "self"]);
  });

  it("lehnt eine fehlende Wurzel und doppelte Kennungen ab", () => {
    expect(buildAgentForest("root", [node("a", null)])).toBeNull();
    expect(buildAgentForest("root", [node("root", null), node("root", null)])).toBeNull();
  });
});

const WIRE_NODE = {
  id: "chat-1",
  parent: null,
  depth: 0,
  role: "root",
  kind: "unknown",
  activity: { state: "working" },
  task: null,
  started_at: null,
  job_work_id: null,
  last_milestone: null,
  tokens: null,
  tool_calls: null,
  model: null,
};
const GRAPH = {
  revision: "r1",
  checked_at: "2026-12-01T10:00:00Z",
  unchanged: false,
  tree: {
    schema_version: 1,
    generated_at: "2026-12-01T10:00:00Z",
    root: "chat-1",
    nodes: [WIRE_NODE],
    truncated: false,
    omitted: 0,
  },
  orphans: [],
  orphans_omitted: 0,
  jobs: null as unknown,
  jobs_truncated: false,
};
const PAGE = {
  host: "running",
  chats: [{ id: "chat-1", title: null, state: "running", updated_at: "2026-12-01T10:00:00Z" }],
  chats_truncated: false,
  session: "chat-1",
  graph: GRAPH as unknown,
};

describe("parseAgentsPage", () => {
  const parse = (page: unknown) => parseAgentsPage(JSON.stringify(page));

  it("liest unbekannte Werte und Jobs als unbekannt, nie als 0 oder leer", () => {
    const content = parse(PAGE)?.graph?.content;
    expect(content?.jobs).toBeNull();
    expect(content?.root.node).toMatchObject({
      tokens: null,
      toolCalls: null,
      model: null,
      startedAt: null,
      omittedChildren: 0,
    });
    expect(parse({ ...PAGE, graph: { ...GRAPH, jobs: [] } })?.graph?.content?.jobs).toEqual([]);
  });

  it("behält unbekannte Zustandswörter, statt die Seite zu verwerfen", () => {
    const nodes = [{ ...WIRE_NODE, kind: "later", activity: { state: "dreaming" } }];
    const page = parse({ ...PAGE, graph: { ...GRAPH, tree: { ...GRAPH.tree, nodes } } });
    expect(page?.graph?.content?.root.node).toMatchObject({ kind: "later", activity: "dreaming" });
  });

  it("liest unveränderte Antworten, fehlenden Host und fehlendes Angebot", () => {
    const unchanged = {
      ...GRAPH,
      unchanged: true,
      tree: null,
    };
    expect(parse({ ...PAGE, graph: unchanged })?.graph).toEqual({
      revision: "r1",
      checkedAt: "2026-12-01T10:00:00Z",
      content: null,
    });
    const none = { host: "no_host", chats: null, chats_truncated: false, session: null, graph: null };
    expect(parse(none)).toMatchObject({ host: "no_host", chats: null });
    expect(parse({ ...PAGE, host: "unsupported", graph: null })?.host).toBe("unsupported");
  });

  it.each<[string, unknown]>([
    ["eine Liste", []],
    ["unbekannter Host", { ...PAGE, host: "maybe" }],
    ["Host ohne Chatliste", { ...PAGE, chats: null }],
    ["Chat ohne Graph", { ...PAGE, graph: null }],
    ["Graph ohne Baum", { ...PAGE, graph: { ...GRAPH, tree: null } }],
    ["Graph ohne Angabe zu Jobs", { ...PAGE, graph: { ...GRAPH, jobs: undefined } }],
    ["Baum ohne Wurzel", { ...PAGE, graph: { ...GRAPH, tree: { ...GRAPH.tree, nodes: [] } } }],
    [
      "Tokens als Text",
      {
        ...PAGE,
        graph: { ...GRAPH, tree: { ...GRAPH.tree, nodes: [{ ...WIRE_NODE, tokens: "7" }] } },
      },
    ],
  ])("liefert null statt eines leeren Baums: %s", (_, page) => {
    expect(parse(page)).toBeNull();
  });

  it("liefert null für Text, der kein JSON ist", () => {
    expect(parseAgentsPage("kein json")).toBeNull();
  });
});
