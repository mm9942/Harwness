// Was die Agentenansicht zeigt und wie eine Antwort sie ändert (Knoten UI-03).
//
// Reine Funktionen: `applyAnswer` entscheidet, ob eine Antwort die alte Ansicht
// ersetzt, bestätigt oder nur als möglicherweise veraltet markiert.
import type { OperationResult } from "@/lib/webClient";

import { parseAgentsPage, type ChatRow, type GraphContent, type HostState } from "./buildTree";

/** Ein gelesener Graph samt der Zeit, zu der er zuletzt bestätigt wurde. */
export interface ShownGraph {
  readonly revision: string;
  readonly checkedAt: string;
  readonly content: GraphContent;
}

export interface AgentView {
  /** `null`: noch keine lesbare Antwort. */
  readonly host: HostState | null;
  readonly chats: readonly ChatRow[];
  readonly chatsTruncated: boolean;
  /** Der gezeigte Chat. */
  readonly session: string | null;
  readonly graph: ShownGraph | null;
  /** Warum der letzte Lesevorgang nichts ergab; alles Übrige ist dann alt. */
  readonly problem: string | null;
  /** Der Host kennt den Chat nicht mehr; nur noch die Liste wird gelesen. */
  readonly sessionLost: boolean;
}

export const EMPTY_VIEW: AgentView = {
  host: null,
  chats: [],
  chatsTruncated: false,
  session: null,
  graph: null,
  problem: null,
  sessionLost: false,
};

const UNREADABLE = "Die Antwort ließ sich nicht lesen.";

/** Wechselt den Chat; vom vorigen bleibt nichts stehen. */
export function chooseChat(view: AgentView, session: string): AgentView {
  return { ...view, session, graph: null, problem: null, sessionLost: false };
}

/** Behält die alte Ansicht und nennt den Grund. */
export function markFailed(view: AgentView, problem: string): AgentView {
  return { ...view, problem };
}

/** Übernimmt eine Antwort auf die Frage nach `view.session`. */
export function applyAnswer(view: AgentView, result: OperationResult): AgentView {
  if (!result.ok) {
    // 400 heißt hier: der Host kennt diesen Chat nicht (mehr).
    const sessionLost = view.sessionLost || (result.status === 400 && view.session !== null);
    return { ...markFailed(view, result.error), sessionLost };
  }
  const page = parseAgentsPage(result.text);
  if (page === null) {
    return markFailed(view, UNREADABLE);
  }
  if (page.chats === null) {
    return { ...EMPTY_VIEW, host: page.host };
  }
  const { host, chats, chatsTruncated } = page;
  const listed = { ...view, chats, chatsTruncated };
  if (view.session === null) {
    return { ...listed, host, session: chats[0]?.id ?? null, problem: null };
  }
  if (view.sessionLost) {
    return { ...listed, sessionLost: !chats.some((chat) => chat.id === view.session) };
  }
  if (page.session !== view.session) {
    return markFailed(view, UNREADABLE);
  }
  if (page.graph === null) {
    return { ...listed, host, graph: null, problem: null };
  }
  const { revision, checkedAt } = page.graph;
  const content =
    page.graph.content ?? (view.graph?.revision === revision ? view.graph.content : null);
  return content === null
    ? markFailed(view, UNREADABLE)
    : { ...listed, host, graph: { revision, checkedAt, content }, problem: null };
}
