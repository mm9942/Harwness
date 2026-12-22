// Operationsanbindung für den Agentenbaum (Knoten UI-03).
//
// # Auflage
// Wie `(sessions)/_lib/webRoutes.ts`: ausschließlich `findRoute`/
// `callOperation`, kein roher Pfad-String. Kennt `WEB_ROUTES` die Operation
// nicht, liefert `fetchAgentTree` `undefined`, ohne etwas zu senden.
//
// # Nur lesend
// `agents.graph` (`harw-ops/src/agents_graph.rs`) liest Agenten und Jobs eines
// laufenden Chats. Es gibt hier keinen Aufruf, der etwas stoppt.
import { callOperation, findRoute, type OperationResult } from "@/lib/webClient";

/** Operationsname aus `harw-ops/src/agents_graph.rs`. */
export const AGENT_TREE_OPERATIONS = {
  agentTree: "agents.graph",
} as const;

/** Sucht die Agentenbaum-Route in [`WEB_ROUTES`]. */
export function resolveAgentTreeRoute() {
  return findRoute(AGENT_TREE_OPERATIONS.agentTree);
}

/**
 * Liest die Chats des Sitzungs-Hosts und den Graph eines davon.
 *
 * # Arguments
 * - `session` (`string`, optional): der Chat. Ohne ihn kommt nur die Liste.
 * - `after` (`string`, optional): die Revision, die schon gezeigt wird.
 *
 * # Returns
 * `undefined`, wenn die Route nicht existiert. Sonst das
 * [`OperationResult`] von `callOperation`.
 */
export async function fetchAgentTree(
  session?: string,
  after?: string,
): Promise<OperationResult | undefined> {
  const route = resolveAgentTreeRoute();
  if (route === undefined) {
    return undefined;
  }
  return callOperation(route, { session, after });
}
