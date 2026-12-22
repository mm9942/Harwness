// Operationsanbindung der Bestätigungsfläche (Knoten UI-06).
//
// # Auflage
// Jeder Aufruf geht ausschließlich über `findRoute`/`callOperation` aus
// `@/lib/webClient` — es gibt in dieser Datei keine Funktion, die einen
// rohen Pfad-String entgegennimmt (dasselbe Muster wie
// `_lib/securityOperations.ts`, Knoten UI-05). Die Operationen deklariert
// `harw-ops/src/approval.rs`. Kennt `WEB_ROUTES` eine davon nicht, ist das
// Ergebnis `{ status: "route-missing" }`.
//
// # Strenge Prüfung der Antwort
// Beide Operationen liefern ihr JSON als Text. Eine Liste, die sich nicht
// vollständig lesen lässt, ist ein `error` und nie eine leere Liste. Die
// Meldung des JSON-Parsers wird nicht gezeigt, weil sie den Inhalt zitiert.
//
// # Eine Entscheidung geht höchstens einmal hinaus
// Ist nach dem Absenden unklar, ob der Server die Entscheidung gespeichert
// hat (Netzfehler, Serverfehler, unlesbare Bestätigung), ist das Ergebnis
// `uncertain`. Diese Datei wiederholt keinen Aufruf.
//
// # Der Actor geht nie im Anfragerumpf mit
// `submitApprovalDecision` sendet bewusst **keinen** `actor` im
// POST-Rumpf — `harw-web` leitet ihn serverseitig aus den
// Peer-Credentials der Verbindung ab (siehe `harw-web/src/security.rs`,
// `ApprovalActorResolver`). Ein `actor`-Feld hier wäre wertlos: der
// Absender könnte es sich selbst aussuchen.
import { callOperation, findRoute, type OperationResult } from "@/lib/webClient";

import type {
  ApprovalActor,
  ApprovalResolutionRecord,
  ApprovalSubmitResult,
  PendingApprovalsResult,
  PendingApprovalView,
  ReviewDecision,
} from "./approvalTypes";

/** Operationsnamen aus `harw-ops/src/approval.rs`. */
export const APPROVAL_OPERATIONS = {
  pending: "approval.pending",
  resolve: "approval.resolve",
} as const;

const UNREADABLE_ANSWER = "Antwort ließ sich nicht lesen";

type JsonObject = Readonly<Record<string, unknown>>;

/** Nennt nur das Feld, nie dessen Wert. */
function invalid(field: string): Error {
  return new Error(`Ungültige Antwort: Feld "${field}"`);
}

function asObject(value: unknown, field: string): JsonObject {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw invalid(field);
  }
  return value as JsonObject;
}

function readText(source: JsonObject, field: string): string {
  const value = source[field];
  if (typeof value !== "string") {
    throw invalid(field);
  }
  return value;
}

function parseActor(value: unknown): ApprovalActor {
  const source = asObject(value, "actor");
  switch (source.kind) {
    case "operator":
      return { kind: "operator", id: readText(source, "id") };
    case "channel_peer":
      return {
        kind: "channel_peer",
        channel: readText(source, "channel"),
        peer: readText(source, "peer"),
      };
    default:
      throw invalid("actor.kind");
  }
}

/** Fehlender Text, unlesbarer Text und Text bleiben drei verschiedene Fälle. */
function parseQuestion(
  source: JsonObject,
): Pick<PendingApprovalView, "rationale" | "rationaleUnreadable"> {
  if (!("summary" in source)) {
    return { rationale: null };
  }
  if (source.summary === null) {
    return { rationale: null, rationaleUnreadable: true };
  }
  return { rationale: readText(source, "summary") };
}

function parsePendingItem(value: unknown): PendingApprovalView {
  const source = asObject(value, "pending");
  return {
    record: {
      request: readText(source, "request"),
      session: readText(source, "session"),
      callId: readText(source, "call_id"),
      actor: parseActor(source.actor),
      issuedAt: readText(source, "issued_at"),
    },
    actionKind: null,
    irreversible: null,
    ...parseQuestion(source),
  };
}

/**
 * Lädt die offenen Genehmigungsanfragen.
 *
 * # Returns
 * Ein [`PendingApprovalsResult`]. Jede Abweichung von der erwarteten Form
 * und jeder Netzfehler ist ein `error`.
 */
export async function fetchPendingApprovals(): Promise<PendingApprovalsResult> {
  const operation = APPROVAL_OPERATIONS.pending;
  const route = findRoute(operation);
  if (route === undefined) {
    return { status: "route-missing", operation };
  }
  try {
    const result = await callOperation(route);
    if (!result.ok) {
      return { status: "error", operation, message: result.error };
    }
    const page = asObject(JSON.parse(result.text), "text");
    const { limit, pending } = page;
    if (typeof limit !== "number" || !Number.isSafeInteger(limit) || limit <= 0) {
      throw invalid("limit");
    }
    if (!Array.isArray(pending)) {
      throw invalid("pending");
    }
    return { status: "ok", items: pending.map(parsePendingItem), limit };
  } catch {
    return { status: "error", operation, message: UNREADABLE_ANSWER };
  }
}

/** Liest die Bestätigung; sie muss genau die gesendete Entscheidung nennen. */
function parseResolution(
  text: string,
  session: string,
  request: string,
  decision: ReviewDecision,
): ApprovalResolutionRecord {
  const source = asObject(JSON.parse(text), "text");
  if (source.id !== request) {
    throw invalid("id");
  }
  if (source.session !== session) {
    throw invalid("session");
  }
  if (source.decision !== decision) {
    throw invalid("decision");
  }
  return {
    request,
    session,
    decision,
    resolvedAt: readText(source, "resolved_at"),
    actor: parseActor(source.actor),
  };
}

/**
 * Löst eine anstehende Genehmigungsanfrage über `harw-web` auf.
 *
 * # Description
 * Sendet ausschließlich `session`, `request`, `decision` und `comment` —
 * niemals einen `actor` (siehe Dateikopf) — und das genau einmal. Eine
 * fehlende Route wird nie stillschweigend als Erfolg oder als „keine
 * Anfrage" behandelt.
 *
 * # Arguments
 * - `session` (`string`): die betroffene Sitzung.
 * - `request` (`string`): die Kennung der Genehmigungsanfrage.
 * - `decision` (`ReviewDecision`): die menschliche Entscheidung.
 * - `comment` (`string | null`): optionaler Freitextkommentar.
 *
 * # Returns
 * Ein [`ApprovalSubmitResult`]. `ok` nur, wenn die Bestätigung des Servers
 * zur gesendeten Entscheidung passt.
 */
export async function submitApprovalDecision(
  session: string,
  request: string,
  decision: ReviewDecision,
  comment: string | null,
): Promise<ApprovalSubmitResult> {
  const operation = APPROVAL_OPERATIONS.resolve;
  const route = findRoute(operation);
  if (route === undefined) {
    return { status: "route-missing", operation };
  }
  let result: OperationResult;
  try {
    result = await callOperation(route, { session, request, decision, comment });
  } catch {
    return { status: "uncertain", operation };
  }
  if (!result.ok) {
    // `harw-web`: 400 heißt unbekannt, beantwortet oder abgelaufen, 503
    // heißt vor dem Speichern abgelehnt. Eine 2xx-Antwort ohne Text und
    // jeder andere Serverfehler lassen offen, ob gespeichert wurde.
    if (result.status === 400) {
      return { status: "closed", operation, message: result.error };
    }
    const refused = result.status === 503 || (result.status >= 400 && result.status < 500);
    return refused
      ? { status: "error", operation, message: result.error }
      : { status: "uncertain", operation };
  }
  try {
    return {
      status: "ok",
      resolution: parseResolution(result.text, session, request, decision),
    };
  } catch {
    return { status: "uncertain", operation };
  }
}
