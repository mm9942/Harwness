// Generische Listenfläche für eine Sicherheits-Datenquelle (Knoten UI-05).
//
// Trägt die zentrale Auflage dieses Knotens an einer einzigen Stelle:
// - **„keine Daten verfügbar" ≠ „keine Befunde".** Ein `route-missing`-,
//   `error`- oder `unavailable`-Ergebnis rendert eine Meldung mit
//   `data-testid="security-no-data"`; ein `ok`-Ergebnis mit leerer Liste
//   rendert eine eigene, textlich und per
//   `data-testid="security-no-findings"` unterscheidbare Meldung. Beide
//   sehen im DOM nicht gleich aus und tragen nicht denselben Text (siehe
//   Auftrag, Abschnitt „Tests").
// - **Eine leere Liste beweist nur mit voller Abdeckung etwas.** Ist die
//   Quelle ungeprüft, gekürzt oder veraltet oder fehlt der Beleg für
//   vollständige Sensoren, erscheint statt „keine Befunde" die eigene Meldung
//   `data-testid="security-coverage-unknown"`.
// - **Jeder Wert geht durch `DataBlock`/`DataBlockList`.** `toLines`
//   liefert nur Zeichenketten; diese Datei selbst ruft nirgends
//   `dangerouslySetInnerHTML` und baut kein `<a href>` aus einem Datenwert.
import type { JSX } from "react";

import { DataBlock, DataBlockList } from "@/components/ui/DataBlock";

import { pageToLines } from "../_lib/present";
import type {
  SecurityFetchResult,
  SecurityPageInfo,
  SecurityUnavailableState,
} from "../_lib/types";
import { SecurityRouteMissingNotice } from "./SecurityRouteMissingNotice";

export interface SecurityListPanelProps<T> {
  /** Überschrift der Fläche, z. B. "Befunde". Fest codiert, nicht aus Daten. */
  readonly title: string;
  /** Abrufergebnis dieser Datenquelle — siehe `SecurityFetchResult`. */
  readonly result: SecurityFetchResult<T>;
  /** Baut aus einem Element die Anzeigezeilen (siehe `_lib/present.ts`). */
  readonly toLines: (item: T) => readonly string[];
  /** Label für jedes einzelne Element in der Liste, z. B. "Befund". */
  readonly itemLabel: string;
  /** Fest codierter Hinweis unter der Überschrift, was die Liste zeigt. */
  readonly note?: string;
  /**
   * Ob eine leere Liste nur bei vollständigen, frischen Sensoren etwas belegt.
   * Vorgabe `true`; `false` für Aufzeichnungen, die nicht von Sensoren
   * stammen.
   */
  readonly dependsOnSensors?: boolean;
  /** Fest codiertes Label einer belegten leeren Liste. */
  readonly emptyLabel?: string;
}

const UNAVAILABLE_TEXT: Readonly<Record<SecurityUnavailableState, string>> = {
  missing: "Es liegt keine Aufzeichnung vor.",
  unreadable: "Eine Aufzeichnung ist vorhanden, aber nicht lesbar oder ungültig.",
  unavailable: "Diese Quelle steht hier nicht bereit.",
};

/** `true`, wenn die Seite belegt, dass eine leere Liste wirklich leer ist. */
function provesEmpty(page: SecurityPageInfo, dependsOnSensors: boolean): boolean {
  if (!page.verified || page.truncated || page.stale === true) {
    return false;
  }
  const health = page.status.health;
  return (
    !dependsOnSensors ||
    (health.state === "readable" &&
      health.stale === false &&
      health.degraded === 0 &&
      health.missing === 0 &&
      !health.truncated)
  );
}

/**
 * Rendert eine Sicherheits-Datenquelle nach dem einheitlichen Schema: lädt,
 * keine Route, Fehler, keine Daten, oder Ergebnis (leer oder gefüllt).
 *
 * # Returns
 * Ein `<section>` mit Überschrift und dem jeweils passenden Inhalt.
 */
export function SecurityListPanel<T>({
  title,
  result,
  toLines,
  itemLabel,
  note,
  dependsOnSensors = true,
  emptyLabel = "Keine Befunde",
}: SecurityListPanelProps<T>): JSX.Element {
  return (
    <section className="harw-security-panel" aria-label={title}>
      <h2>{title}</h2>
      {note !== undefined ? <p role="note">{note}</p> : null}
      {result.status === "ok" ? (
        <DataBlockList label="Angaben zur Quelle" values={pageToLines(result.page)} />
      ) : null}
      {result.status === "loading" ? (
        <p role="status" data-testid="security-loading">
          Wird geladen
        </p>
      ) : result.status === "route-missing" ? (
        <SecurityRouteMissingNotice operation={result.operation} />
      ) : result.status === "error" ? (
        <div role="alert" data-testid="security-no-data">
          <DataBlock
            label={`Fehler bei "${result.operation}"`}
            value={result.message}
          />
        </div>
      ) : result.status === "unavailable" ? (
        <div role="status" data-testid="security-no-data">
          <DataBlock label="Keine Daten verfügbar" value={UNAVAILABLE_TEXT[result.state]} />
        </div>
      ) : result.items.length === 0 ? (
        provesEmpty(result.page, dependsOnSensors) ? (
          <div role="status" data-testid="security-no-findings">
            <DataBlock
              label={emptyLabel}
              value="Die Quelle wurde vollständig gelesen und enthält keine Einträge."
            />
          </div>
        ) : (
          <div role="status" data-testid="security-coverage-unknown">
            <DataBlock
              label="Leere Liste ohne Beleg"
              value={
                dependsOnSensors
                  ? "Die Liste ist leer, die Sensordaten sind aber unvollständig, veraltet oder ungeprüft. Das heißt nicht, dass es nichts zu melden gibt."
                  : "Die Liste ist leer, die Aufzeichnung ist aber gekürzt, veraltet oder ungeprüft. Das heißt nicht, dass nichts geschehen ist."
              }
            />
          </div>
        )
      ) : (
        <ul className="harw-security-panel-list" data-testid="security-findings-list">
          {result.items.map((item, index) => (
            // eslint-disable-next-line react/no-array-index-key -- Einträge
            // sind reiner Anzeigeinhalt ohne vom Server garantierte stabile
            // Identität an dieser Stelle; Index ist hier sicher.
            <li key={index}>
              <DataBlockList label={itemLabel} values={toLines(item)} />
            </li>
          ))}
        </ul>
      )}
    </section>
  );
}
