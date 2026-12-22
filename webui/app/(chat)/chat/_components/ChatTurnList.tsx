// Rendert die Chat-Züge einer Sitzung (Knoten UI-02).
//
// Jeder Zug — egal ob vom Nutzer eingegeben oder vom Modell zurückgegeben —
// ist potenziell angreiferkontrollierter Text und geht ausschließlich durch
// [`DataBlock`]. Ein Modell-Zug `<img src=x onerror=...>` oder ein
// Markdown-Link `[klick](javascript:...)` erscheint dadurch als Text, nie
// als Markup (siehe Auftrag; siehe `__tests__/ChatTurnList.test.tsx`).
import type { JSX } from "react";

import { DataBlock } from "@/components/ui/DataBlock";
import { assistantInstruction, instructionLabel } from "@/lib/assistantInstruction";

import type { ChatTurn } from "../_lib/types";

export interface ChatTurnListProps {
  readonly turns: readonly ChatTurn[];
  /** A verified personal conversation has its own name and read controls. */
  readonly personal?: {
    readonly name: string;
    readonly opening: (id: string) => boolean;
    readonly recordedAt?: (id: string) => string | null | undefined;
    readonly continuation: (id: string) => JSX.Element | null;
  };
  /**
   * Aufgerufen, wenn der Nutzer für einen assistant-Zug Daumen-Runter
   * gibt. `undefined`, solange keine Signal-Route deklariert ist — die
   * Schaltfläche wird dann als Lücke gemeldet, nicht ausgeblendet.
   */
  readonly onNegativeFeedback?: (turn: ChatTurn) => void;
  /** `true`, solange keine Route für das Daumen-Runter-Signal existiert. */
  readonly feedbackRouteMissing: boolean;
}

function RecordedTime({ stamp }: { stamp?: string | null }): JSX.Element | null {
  if (!stamp) return null;
  return <time dateTime={stamp} title={stamp}>
    {new Date(stamp).toLocaleString("de-DE", { dateStyle: "medium", timeStyle: "medium" })}
  </time>;
}

/**
 * Rendert die Liste der Chat-Züge in chronologischer Reihenfolge.
 *
 * # Returns
 * Eine geordnete Liste; jeder Zug trägt seine Rolle als Beschriftung und
 * seinen Text ausschließlich über [`DataBlock`].
 */
export function ChatTurnList({
  turns,
  personal,
  onNegativeFeedback,
  feedbackRouteMissing,
}: ChatTurnListProps): JSX.Element {
  return (
    <ol className="harw-chat-turn-list" data-testid="chat-turn-list">
      {turns.map((turn) => {
        // Only the display changes. An answer that quotes the marker keeps it.
        const instruction = !personal && turn.role === "user" ? assistantInstruction(turn.text) : undefined;
        return (
          <li key={turn.id} className={`harw-chat-turn harw-chat-turn-${turn.role}`}>
            <DataBlock
              label={instruction !== undefined ? instructionLabel : turn.role === "user" ? "Du" : personal
                ? personal.name + (personal.opening(turn.id) ? " · Gesprächsanstoss" : "")
                : "Harwness"}
              value={instruction ?? turn.text}
            />
            {personal?.recordedAt && <RecordedTime stamp={personal.recordedAt(turn.id)} />}
            {personal ? personal.continuation(turn.id) : turn.role === "assistant" ? (
              <button
                type="button"
                aria-label="Antwort als negativ bewerten"
                aria-pressed={turn.feedback === "negative"}
                disabled={turn.feedback === "negative" || feedbackRouteMissing}
                onClick={() => onNegativeFeedback?.(turn)}
                data-testid={`thumbs-down-${turn.id}`}
              >
                {turn.feedback === "negative" ? "Signal gemeldet" : "Daumen runter"}
              </button>
            ) : null}
          </li>
        );
      })}
    </ol>
  );
}
