// DoD-Status der Sicherheitszentrale.
//
// Jede der fünf Seiten trägt denselben Status; diese Fläche nimmt ihn aus der
// ersten Antwort, die eine Seite enthält. Vor der ersten Antwort zeigt sie
// „Wird geladen", ohne jede Seite „Keine Daten verfügbar" — nie Nullen. Rein
// lesend, jeder Wert geht durch `DataBlockList`.
import type { JSX } from "react";

import { DataBlock, DataBlockList } from "@/components/ui/DataBlock";

import { statusToLines } from "../_lib/present";
import type { SecurityFetchResult, SecurityPageInfo } from "../_lib/types";

export interface SecurityStatusPanelProps {
  /** Seiten aus dem DoD-Export; nur ihr `verified` gilt für den Status. */
  readonly exportResults: readonly SecurityFetchResult<unknown>[];
  /** Seiten aus dem aufgezeichneten Verlauf mit eigener Herkunft. */
  readonly historyResults: readonly SecurityFetchResult<unknown>[];
}

function firstPage(
  results: readonly SecurityFetchResult<unknown>[],
): SecurityPageInfo | undefined {
  for (const result of results) {
    if (result.status === "ok" || result.status === "unavailable") {
      return result.page;
    }
  }
  return undefined;
}

/**
 * Rendert den DoD-Status.
 *
 * # Returns
 * Ein `<section>` mit den Statuszeilen, dem Ladehinweis oder der Meldung,
 * dass keine Daten verfügbar sind.
 */
export function SecurityStatusPanel({
  exportResults,
  historyResults,
}: SecurityStatusPanelProps): JSX.Element {
  const exported = firstPage(exportResults);
  const page = exported ?? firstPage(historyResults);
  const loading = [...exportResults, ...historyResults].some(
    (result) => result.status === "loading",
  );
  return (
    <section className="harw-security-panel" aria-label="DoD-Status">
      <h2>DoD-Status</h2>
      {page !== undefined ? (
        <div data-testid="security-status">
          <DataBlockList values={statusToLines(page, exported?.verified ?? null)} />
        </div>
      ) : loading ? (
        <p role="status" data-testid="security-loading">
          Wird geladen
        </p>
      ) : (
        <div role="status" data-testid="security-no-data">
          <DataBlock
            label="Keine Daten verfügbar"
            value="Keine der Sicherheits-Operationen hat einen DoD-Status geliefert."
          />
        </div>
      )}
    </section>
  );
}
