// Liest die Antwort von `agents.graph` und baut daraus den Baum (Knoten UI-03).
//
// Getrennt von jeder Komponente, damit beides ohne DOM und ohne Netzwerk
// testbar ist.
//
// # Streng beim Lesen
// Die Form steht in `harw-protocol/src/agent_tree.rs` (`AgentGraph`) und
// `harw-ops/src/agents_graph.rs`. Eine Antwort mit unbekannter Form ist `null`
// und nie ein leerer Baum. `null` in einem Feld heißt „nicht bekannt" und wird
// nie zu 0 oder zu einer leeren Liste. Unbekannte Zustandswörter bleiben
// stehen; die Ansicht nennt sie „unbekannt".
//
// # Keine geratene Hierarchie
// Ein Agent steht nur unter dem `parent`, den der Host nennt. Fehlt dieser
// oder führt der Weg im Kreis, kommt der Agent in die Gruppe ohne bekannten
// übergeordneten Agenten.

/** Ob ein Sitzungs-Host läuft und den Graph anbietet. */
export type HostState = "running" | "no_host" | "unsupported";

/** Ein Chat des Sitzungs-Hosts. */
export interface ChatRow {
  readonly id: string;
  readonly title: string | null;
  readonly state: string;
}

/** Ein Agent; `null` heißt überall „nicht bekannt". */
export interface AgentNode {
  readonly id: string;
  readonly parent: string | null;
  readonly role: string;
  readonly kind: string;
  readonly activity: string;
  /** Grund eines Fehlschlags. */
  readonly reason: string | null;
  readonly task: string | null;
  readonly startedAt: string | null;
  readonly milestone: string | null;
  readonly tokens: number | null;
  readonly toolCalls: number | null;
  readonly model: string | null;
  /** Direkte Unteragenten, die der Host weggelassen hat. */
  readonly omittedChildren: number;
}

/** Ein Job des Chats. */
export interface JobRow {
  readonly workId: string;
  readonly kind: string;
  readonly state: string;
  readonly title: string;
  readonly summary: string | null;
}

/** Ein Agent samt seinen Unteragenten. */
export interface AgentTreeNode {
  readonly node: AgentNode;
  readonly children: readonly AgentTreeNode[];
}

/** Ergebnis von [`buildAgentForest`]. */
export interface AgentForest {
  readonly root: AgentTreeNode;
  /** Agenten ohne bekannten übergeordneten Agenten. */
  readonly orphans: readonly AgentTreeNode[];
}

/** Agenten und Jobs eines Chats. */
export interface GraphContent extends AgentForest {
  /** Agenten, die der Host im Baum weggelassen hat. */
  readonly omitted: number;
  readonly truncated: boolean;
  readonly orphansOmitted: number;
  /** `null`: der Host kennt die Jobs nicht. Eine leere Liste heißt „keine". */
  readonly jobs: readonly JobRow[] | null;
  readonly jobsTruncated: boolean;
}

/** Ein Lesevorgang; `content` ist `null`, wenn sich nichts geändert hat. */
export interface AgentGraph {
  readonly revision: string;
  readonly checkedAt: string;
  readonly content: GraphContent | null;
}

/** Die ganze Antwort von `agents.graph`. */
export interface AgentsPage {
  readonly host: HostState;
  /** `null` ohne Sitzungs-Host: nicht bekannt, nicht leer. */
  readonly chats: readonly ChatRow[] | null;
  readonly chatsTruncated: boolean;
  readonly session: string | null;
  readonly graph: AgentGraph | null;
}

/**
 * Baut den Baum unter `rootId` und die Gruppe der übrigen Agenten.
 *
 * # Returns
 * `null`, wenn die Wurzel fehlt oder eine Kennung doppelt vorkommt.
 */
export function buildAgentForest(
  rootId: string,
  nodes: readonly AgentNode[],
): AgentForest | null {
  const byId = new Map(nodes.map((node) => [node.id, node]));
  const root = byId.get(rootId);
  if (root === undefined || byId.size !== nodes.length) {
    return null;
  }
  const childrenOf = new Map<string, AgentNode[]>();
  for (const node of nodes) {
    if (node.parent !== null) {
      const siblings = childrenOf.get(node.parent) ?? [];
      siblings.push(node);
      childrenOf.set(node.parent, siblings);
    }
  }

  // Jeder Agent erscheint genau einmal; das beendet auch einen Kreis.
  const placed = new Set<string>();
  const place = (node: AgentNode): AgentTreeNode => {
    placed.add(node.id);
    const children: AgentTreeNode[] = [];
    for (const child of childrenOf.get(node.id) ?? []) {
      if (!placed.has(child.id)) {
        children.push(place(child));
      }
    }
    return { node, children };
  };

  const tree = place(root);
  const orphans: AgentTreeNode[] = [];
  const placeAsOrphans = (candidates: readonly AgentNode[]): void => {
    for (const node of candidates) {
      if (!placed.has(node.id)) {
        orphans.push(place(node));
      }
    }
  };
  placeAsOrphans(nodes.filter((node) => node.parent === null || !byId.has(node.parent)));
  // Was jetzt noch fehlt, hängt an einem Kreis.
  placeAsOrphans(nodes);
  return { root: tree, orphans };
}

type JsonObject = Readonly<Record<string, unknown>>;

/** Interner Abbruch: die Form ist unbekannt. Nennt nie einen Wert. */
class UnknownShape extends Error {}

function asObject(value: unknown): JsonObject {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw new UnknownShape();
  }
  return value as JsonObject;
}

function asList(value: unknown): readonly unknown[] {
  if (!Array.isArray(value)) {
    throw new UnknownShape();
  }
  return value;
}

function text(source: JsonObject, field: string): string {
  const value = source[field];
  if (typeof value !== "string") {
    throw new UnknownShape();
  }
  return value;
}

function optionalText(source: JsonObject, field: string): string | null {
  return source[field] === null || source[field] === undefined ? null : text(source, field);
}

function count(source: JsonObject, field: string): number {
  const value = source[field];
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0) {
    throw new UnknownShape();
  }
  return value;
}

function optionalCount(source: JsonObject, field: string): number | null {
  return source[field] === null || source[field] === undefined ? null : count(source, field);
}

function flag(source: JsonObject, field: string): boolean {
  const value = source[field];
  if (typeof value !== "boolean") {
    throw new UnknownShape();
  }
  return value;
}

function readNode(value: unknown): AgentNode {
  const source = asObject(value);
  const activity = asObject(source.activity);
  return {
    id: text(source, "id"),
    parent: optionalText(source, "parent"),
    role: text(source, "role"),
    kind: text(source, "kind"),
    activity: text(activity, "state"),
    reason: optionalText(activity, "reason"),
    task: optionalText(source, "task"),
    startedAt: optionalText(source, "started_at"),
    milestone: optionalText(source, "last_milestone"),
    tokens: optionalCount(source, "tokens"),
    toolCalls: optionalCount(source, "tool_calls"),
    model: optionalText(source, "model"),
    // Das Feld fehlt, wenn nichts weggelassen wurde.
    omittedChildren: optionalCount(source, "omitted_children") ?? 0,
  };
}

function readJob(value: unknown): JobRow {
  const source = asObject(value);
  return {
    workId: text(source, "work_id"),
    kind: text(source, "kind"),
    state: text(source, "state"),
    title: text(source, "title"),
    summary: optionalText(source, "summary"),
  };
}

function readGraph(value: unknown): AgentGraph {
  const source = asObject(value);
  const revision = text(source, "revision");
  const checkedAt = text(source, "checked_at");
  if (flag(source, "unchanged")) {
    return { revision, checkedAt, content: null };
  }
  const tree = asObject(source.tree);
  const nodes = [...asList(tree.nodes), ...asList(source.orphans)].map(readNode);
  const forest = buildAgentForest(text(tree, "root"), nodes);
  if (forest === null || source.jobs === undefined) {
    throw new UnknownShape();
  }
  const jobs = source.jobs === null ? null : asList(source.jobs).map(readJob);
  if (jobs !== null && new Set(jobs.map((job) => job.workId)).size !== jobs.length) {
    throw new UnknownShape();
  }
  return {
    revision,
    checkedAt,
    content: {
      ...forest,
      omitted: count(tree, "omitted"),
      truncated: flag(tree, "truncated"),
      orphansOmitted: count(source, "orphans_omitted"),
      jobs,
      jobsTruncated: flag(source, "jobs_truncated"),
    },
  };
}

function readChat(value: unknown): ChatRow {
  const source = asObject(value);
  return {
    id: text(source, "id"),
    title: optionalText(source, "title"),
    state: text(source, "state"),
  };
}

function readHost(value: unknown): HostState {
  if (value === "running" || value === "no_host" || value === "unsupported") {
    return value;
  }
  throw new UnknownShape();
}

/**
 * Liest den Text einer `agents.graph`-Antwort.
 *
 * # Returns
 * Die [`AgentsPage`] oder `null`, wenn die Form unbekannt ist.
 */
export function parseAgentsPage(answer: string): AgentsPage | null {
  try {
    const source = asObject(JSON.parse(answer));
    const host = readHost(source.host);
    if ((source.chats === null) !== (host === "no_host") || source.graph === undefined) {
      return null;
    }
    const graph = source.graph === null ? null : readGraph(source.graph);
    const session = optionalText(source, "session");
    // Ein Chat ohne Graph ist nur bei einem Host möglich, der keinen anbietet.
    if (host === "running" ? (session === null) !== (graph === null) : graph !== null) {
      return null;
    }
    return {
      host,
      chats: source.chats === null ? null : asList(source.chats).map(readChat),
      chatsTruncated: flag(source, "chats_truncated"),
      session,
      graph,
    };
  } catch {
    // Kein JSON oder eine unbekannte Form; die Meldung könnte Inhalt zitieren.
    return null;
  }
}
