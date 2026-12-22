"use client";

// Die Bestätigungsfläche selbst (Knoten UI-06) — der einzige Ort, an dem
// ein Mensch eine irreversible Aktion freigibt.
//
// # Kein zweiter Autoritätspfad
// Diese Komponente **zeigt** eine Anfrage und nimmt eine menschliche
// Entscheidung entgegen; sie führt selbst nichts aus. Jede Entscheidung
// geht ausschließlich über `submitApprovalDecision` →
// `findRoute`/`callOperation` (`_lib/approvalOperations.ts`) — es gibt in
// dieser Datei keinen Knopf, der eine cgroup einfriert oder einen
// Prozessbaum beendet, und keinen Pfad, der eine Aktion ohne eine über
// `harw-web` deklarierte Route auslöst (fehlt die Route, zeigt diese
// Komponente [`ApprovalRouteMissingNotice`] statt einen Ersatzweg zu
// erfinden). Die Autorisierung selbst entsteht weiterhin ausschließlich in
// `authorize` (`harw-dod-escalate`, `pub(crate)`) — siehe Auftrag,
// Abschnitt „Die Regel, die dieser Knoten durchsetzt".
//
// # Umkehrbarkeit ist keine Stilfrage
// `view.irreversible` bestimmt, welcher der beiden — textlich und über
// `role`/`data-testid` unterscheidbaren — Warnblöcke gerendert wird.
// „Prozessbaum beenden" und „cgroup einfrieren" sehen als Knopf gleich aus
// und sind es nicht (siehe Auftrag, Abschnitt „Was sieht der Mensch?").
// Ist sie nicht bekannt (`null`), sagt ein dritter, neutraler Block genau
// das; unbekannt gilt nie als umkehrbar.
//
// # Ohne lesbaren Fragetext nur eine Ablehnung
// Fehlt der Text, ist er leer oder nicht lesbar, wüsste der Mensch nicht,
// was er genehmigt. Die Fläche bietet dann ausschließlich „Ablehnen" an.
//
// # Anfragen laufender Chats
// Sie hält der Sitzungs-Host. Er nennt die möglichen Entscheidungen; mehr
// Knöpfe gibt es nicht. Eine Frage des Agenten braucht eine Antwort, für die
// es hier kein Feld gibt; auch dann bleibt nur „Ablehnen". Wurde nicht alles
// gelesen, sagt die Liste das und behauptet nie, es sei nichts offen.
//
// # Keine Entscheidung wird wiederholt
// Nach einer übermittelten, geschlossenen oder ungewissen Entscheidung
// verschwinden die Knöpfe. Weder Neuladen noch ein Zeitgeber sendet erneut.
//
// # Jeder angezeigte Wert geht durch `DataBlock`
// `view.rationale` stammt aus Sensordaten/Modellausgabe und ist
// angreiferkontrolliert — der Text, mit dem jemand einen Bediener zu einer
// Freigabe bewegen möchte. Diese Datei ruft nirgends
// `dangerouslySetInnerHTML` auf, bindet kein Markdown ein und baut kein
// `<a href>` aus einem angezeigten Wert.
//
// # Woher der Anzeigeinhalt kommt
// [`PendingApprovalsPanel`] lädt die offenen Anfragen über
// `fetchPendingApprovals` und reicht jede als [`PendingApprovalView`] an
// [`ApprovalRequestPanel`]; dieses lädt selbst nichts.
import { useCallback, useEffect, useId, useRef, useState, type JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";

import { fetchPendingApprovals, submitApprovalDecision } from "../_lib/approvalOperations";
import type {
  ApprovalActor,
  ApprovalHostView,
  PendingApprovalsResult,
  PendingApprovalView,
  ReviewDecision,
} from "../_lib/approvalTypes";
import { ApprovalRouteMissingNotice } from "./ApprovalRouteMissingNotice";
import { SecurityRouteMissingNotice } from "./SecurityRouteMissingNotice";

export interface ApprovalRequestPanelProps {
  /** Anzeigeinhalt der anstehenden Anfrage. */
  readonly view: PendingApprovalView;
  /**
   * Wird nach einer erfolgreich übermittelten Entscheidung aufgerufen —
   * z. B. damit ein Aufrufer die Anfrage aus einer Liste entfernt. Löst
   * selbst keine Aktion aus.
   */
  readonly onResolved?: (decision: ReviewDecision) => void;
}

const DECISION_LABELS: Record<ReviewDecision, string> = {
  approved: "Genehmigen",
  approved_once: "Einmalig genehmigen",
  rejected: "Ablehnen",
};

const ALL_DECISIONS = Object.keys(DECISION_LABELS) as readonly ReviewDecision[];
const REJECT_ONLY: readonly ReviewDecision[] = ["rejected"];

/** Wie ein Absendeversuch endete, wenn die Fläche danach geschlossen ist. */
type Outcome =
  | { readonly kind: "resolved"; readonly decision: ReviewDecision }
  | { readonly kind: "route-missing"; readonly operation: string }
  | { readonly kind: "closed"; readonly message: string }
  | { readonly kind: "uncertain" };

function actorText(actor: ApprovalActor): string {
  return actor.kind === "operator" ? actor.id : `${actor.channel}/${actor.peer}`;
}

/** Sagt, was über die Umkehrbarkeit bekannt ist — auch, dass nichts bekannt ist. */
function ReversibilityNotice({ view }: { readonly view: PendingApprovalView }): JSX.Element {
  if (view.irreversible === null) {
    return (
      <div
        className="harw-approval-reversibility-unknown"
        role="note"
        data-testid="approval-reversibility-unknown"
      >
        <DataBlock
          label="Umkehrbarkeit unbekannt"
          value="Ob sich die Wirkung zurücknehmen lässt, ist nicht bekannt. Bitte vor der Entscheidung den ganzen Fragetext lesen."
        />
      </div>
    );
  }
  const action = view.actionKind === null ? "Diese Aktion" : `Diese Aktion (${view.actionKind})`;
  return view.irreversible ? (
    <div
      className="harw-approval-irreversible"
      role="alert"
      data-testid="approval-irreversible-warning"
    >
      <DataBlock
        label="Nicht umkehrbar"
        value={`${action} lässt sich nach Ausführung nicht rückgängig machen.`}
      />
    </div>
  ) : (
    <div
      className="harw-approval-reversible"
      role="status"
      data-testid="approval-reversible-notice"
    >
      <DataBlock
        label="Umkehrbar"
        value={`${action} lässt sich nach Ausführung wieder aufheben.`}
      />
    </div>
  );
}

/** Warum es keinen Fragetext zu lesen gibt; die drei Fälle bleiben getrennt. */
function missingQuestionText(view: PendingApprovalView): string {
  if (view.rationale !== null) {
    return "Der gespeicherte Fragetext ist leer.";
  }
  return view.rationaleUnreadable === true
    ? "Der gespeicherte Fragetext ist nicht lesbar."
    : "Zu dieser Anfrage ist kein Fragetext gespeichert.";
}

/** Der Hinweis, der nach einem Absendeversuch die Knöpfe ersetzt. */
function OutcomeNotice({ outcome }: { readonly outcome: Outcome }): JSX.Element {
  switch (outcome.kind) {
    case "resolved":
      return (
        <div role="status" data-testid="approval-resolved-notice">
          <DataBlock
            label="Entschieden"
            value={`Diese Anfrage wurde als "${DECISION_LABELS[outcome.decision]}" übermittelt.`}
          />
        </div>
      );
    case "route-missing":
      return <ApprovalRouteMissingNotice operation={outcome.operation} />;
    case "closed":
      return (
        <div role="alert" data-testid="approval-closed-notice">
          <DataBlock label="Anfrage nicht mehr offen" value={outcome.message} />
        </div>
      );
    case "uncertain":
      return (
        <div role="alert" data-testid="approval-uncertain-notice">
          <DataBlock
            label="Ergebnis unklar"
            value="Es ist unklar, ob die Entscheidung angekommen ist. Sie wird nicht erneut gesendet. Bitte die Anfragen neu laden."
          />
        </div>
      );
  }
}

/**
 * Zeigt eine anstehende Genehmigungsanfrage und nimmt eine menschliche
 * Entscheidung entgegen.
 *
 * # Description
 * Rendert Umkehrbarkeit, den vollen Text (über `DataBlock`), Kennungen,
 * gebundenen Genehmiger und die Entscheidungsknöpfe: drei mit lesbarem
 * Text, sonst nur „Ablehnen", in beiden Fällen höchstens die von
 * `view.decisions`. Nach dem Absenden verschwinden die Knöpfe
 * lokal, außer der Server hat die Entscheidung sicher abgelehnt
 * (`error`) — eine zweite Bestätigung derselben Anfrage weist
 * `harw-web`/`ApprovalStore::resolve` ohnehin serverseitig ab
 * (`ApprovalAlreadyResolved`); dieses lokale Ausblenden ist nur eine
 * Bedienhilfe, keine Sicherheitsgrenze.
 *
 * # Arguments
 * - `view` (`PendingApprovalView`): der anzuzeigende Anfrageinhalt.
 * - `onResolved` (`(decision: ReviewDecision) => void`, optional): Rückruf
 *   nach erfolgreicher Auflösung.
 *
 * # Returns
 * Ein `<section>` mit Warnblock, Befundtext und (solange unaufgelöst)
 * Entscheidungsknöpfen.
 */
export function ApprovalRequestPanel({
  view,
  onResolved,
}: ApprovalRequestPanelProps): JSX.Element {
  const commentId = useId();
  const [comment, setComment] = useState("");
  const [submitting, setSubmitting] = useState<ReviewDecision | null>(null);
  const [errorMessage, setErrorMessage] = useState<string | null>(null);
  const [outcome, setOutcome] = useState<Outcome | null>(null);

  async function handleDecision(decision: ReviewDecision): Promise<void> {
    setSubmitting(decision);
    setErrorMessage(null);
    const result = await submitApprovalDecision(
      view.record.session,
      view.record.request,
      decision,
      comment.trim().length > 0 ? comment.trim() : null,
    );
    setSubmitting(null);
    switch (result.status) {
      case "error":
        setErrorMessage(result.message);
        return;
      case "route-missing":
        setOutcome({ kind: "route-missing", operation: result.operation });
        return;
      case "closed":
        setOutcome({ kind: "closed", message: result.message });
        return;
      case "uncertain":
        setOutcome({ kind: "uncertain" });
        return;
      case "ok":
        setOutcome({ kind: "resolved", decision });
        onResolved?.(decision);
    }
  }

  // Unverändert, wenn etwas zu lesen ist; ein leerer Text ist keine Frage.
  const question =
    view.rationale !== null && view.rationale.trim().length > 0 ? view.rationale : null;
  const offered = question === null || view.isQuestion === true ? REJECT_ONLY : ALL_DECISIONS;
  const decisions = offered.filter((decision) => view.decisions?.includes(decision) ?? true);

  return (
    <section className="harw-approval-panel" aria-label="Genehmigungsanfrage">
      <h3>Genehmigungsanfrage</h3>

      <ReversibilityNotice view={view} />

      {question !== null ? (
        <DataBlock
          label={view.actionKind !== null ? "Begründung" : "Fragetext"}
          value={question}
        />
      ) : (
        <div role="note" data-testid="approval-question-missing">
          <DataBlock label="Fragetext" value={missingQuestionText(view)} />
        </div>
      )}
      <DataBlock label="Anfrage-ID" value={view.record.request} />
      <DataBlock label="Aufruf-ID" value={view.record.callId} />
      <DataBlock label="Sitzung" value={view.record.session} />
      <DataBlock label="Gebundener Genehmiger" value={actorText(view.record.actor)} />
      <DataBlock label="Ausgestellt am" value={view.record.issuedAt} />
      {view.expiresAt !== undefined ? (
        <DataBlock label="Läuft ab am" value={view.expiresAt} />
      ) : null}
      {view.hosted === true ? <p>Aus einem laufenden Chat</p> : null}

      {outcome !== null ? (
        <OutcomeNotice outcome={outcome} />
      ) : decisions.length === 0 ? (
        <p role="note" data-testid="approval-no-decision">
          Diese Anfrage lässt sich hier nicht beantworten. Bitte im Chat oder auf dem Telefon
          antworten.
        </p>
      ) : (
        <>
          {view.isQuestion === true ? (
            <p role="note" data-testid="approval-needs-answer">
              Diese Frage braucht eine Antwort. Bitte im Chat oder auf dem Telefon antworten; hier
              ist nur eine Ablehnung möglich.
            </p>
          ) : question === null ? (
            <p>Ohne lesbaren Fragetext ist nur eine Ablehnung möglich.</p>
          ) : null}
          <label className="harw-approval-comment-label" htmlFor={commentId}>
            Kommentar (optional)
          </label>
          <textarea
            id={commentId}
            className="harw-approval-comment"
            value={comment}
            onChange={(event) => setComment(event.target.value)}
            disabled={submitting !== null}
          />
          {errorMessage !== null ? (
            <div role="alert" data-testid="approval-submit-error">
              <DataBlock label="Fehler bei der Übermittlung" value={errorMessage} />
            </div>
          ) : null}
          <div className="harw-approval-actions">
            {decisions.map((decision) => (
              <button
                key={decision}
                type="button"
                data-testid={`approval-decision-${decision}`}
                disabled={submitting !== null}
                onClick={() => {
                  void handleDecision(decision);
                }}
              >
                {DECISION_LABELS[decision]}
              </button>
            ))}
          </div>
        </>
      )}
    </section>
  );
}

/** Ob Anfragen laufender Chats fehlen können. Ein älterer Server nennt keinen Host. */
function mayMissRequests(host: ApprovalHostView | undefined): boolean {
  return (
    host !== undefined &&
    (host.state === "unavailable" || host.state === "not_permitted" || host.complete === false)
  );
}

/** Sagt, was über die Anfragen laufender Chats bekannt ist. */
function HostNotice({ host }: { readonly host: ApprovalHostView }): JSX.Element | null {
  switch (host.state) {
    case "unavailable":
      return (
        <p role="alert" data-testid="approval-host-notice">
          Der Sitzungs-Host antwortet nicht. Anfragen laufender Chats können fehlen.
        </p>
      );
    case "not_permitted":
      return (
        <p role="note" data-testid="approval-host-notice">
          Anfragen laufender Chats zeigt nur der lokale Zugang des Besitzers.
        </p>
      );
    case "no_host":
      return (
        <p role="note" data-testid="approval-host-notice">
          Es läuft kein Sitzungs-Host.
        </p>
      );
    case "running":
      return host.complete === false ? (
        <p role="alert" data-testid="approval-host-notice">
          Nicht alle Chats konnten geprüft werden; weitere Anfragen können offen sein.
          {host.unsearchedChats !== null && host.unsearchedChats > 0
            ? ` Nicht geprüfte Chats: ${host.unsearchedChats}.`
            : null}
        </p>
      ) : null;
  }
}

/** Zeigt das Ergebnis des letzten Ladens; `generation` zählt diese Ergebnisse. */
function PendingApprovalList({
  result,
  generation,
}: {
  readonly result: PendingApprovalsResult;
  readonly generation: number;
}): JSX.Element {
  switch (result.status) {
    case "loading":
      return (
        <p role="status" data-testid="approval-list-loading">
          Wird geladen
        </p>
      );
    case "route-missing":
      return <SecurityRouteMissingNotice operation={result.operation} />;
    case "error":
      return (
        <div role="alert" data-testid="approval-list-error">
          <DataBlock label="Anfragen nicht geladen" value={result.message} />
        </div>
      );
    case "ok":
      return (
        <>
          {result.host !== undefined ? <HostNotice host={result.host} /> : null}
          {result.items.length === 0 ? (
            <p role="status" data-testid="approval-list-empty">
              {mayMissRequests(result.host)
                ? "Keine Anfragen gefunden"
                : "Keine offenen Genehmigungsanfragen"}
            </p>
          ) : null}
          {result.items.map((view) => (
            <ApprovalRequestPanel
              key={`${generation}:${view.record.session}:${view.record.request}`}
              view={view}
            />
          ))}
          {result.items.length >= result.limit ? (
            <p role="note" data-testid="approval-list-limit">
              Es werden höchstens {result.limit} Anfragen gezeigt; weitere können offen sein.
            </p>
          ) : null}
        </>
      );
  }
}

/**
 * Lädt die offenen Genehmigungsanfragen und zeigt jede einzeln.
 *
 * # Description
 * Lädt beim Mount und auf Knopfdruck, nie über einen Zeitgeber. Eine
 * beantwortete Anfrage behält ihren Hinweis, bis der Leser neu lädt.
 *
 * # Returns
 * Ein `<section>` mit der Liste oder ihrem Lade-, Fehler- oder Leerzustand.
 */
export function PendingApprovalsPanel(): JSX.Element {
  const [loading, setLoading] = useState(true);
  const [loaded, setLoaded] = useState<{
    readonly result: PendingApprovalsResult;
    readonly generation: number;
  }>({ result: { status: "loading" }, generation: 0 });
  // Nur der neueste Ladevorgang darf den Zustand setzen, nach dem Unmount keiner.
  const newest = useRef(0);

  const load = useCallback(async (): Promise<void> => {
    newest.current += 1;
    const current = newest.current;
    setLoading(true);
    const result = await fetchPendingApprovals();
    if (newest.current !== current) {
      return;
    }
    setLoading(false);
    setLoaded((previous) => ({ result, generation: previous.generation + 1 }));
  }, []);

  useEffect(() => {
    void load();
    return () => {
      newest.current += 1;
    };
  }, [load]);

  return (
    <section className="harw-approval-list" aria-label="Offene Genehmigungsanfragen">
      <h2>Offene Genehmigungsanfragen</h2>
      <p role="note">
        Anfragen laufender Chats beantwortet der Sitzungs-Host. Andere Anfragen
        kann nur ihr gebundener Genehmiger beantworten.
      </p>
      <button
        type="button"
        data-testid="approval-reload"
        disabled={loading}
        onClick={() => {
          void load();
        }}
      >
        Anfragen neu laden
      </button>
      <PendingApprovalList result={loaded.result} generation={loaded.generation} />
    </section>
  );
}
