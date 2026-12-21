# Freigegebene DoD-Hinweise mehrerer Hosts

Mit `harw dod assigned` kann ein angemeldeter Operator die Hinweise persönlich zugewiesener Assistenten für ausgewählte Hosts gemeinsam lesen. Die Abfrage löst weder eine Entscheidung noch einen Modellaufruf aus.

```sh
harw dod assigned --host ost --host west
harw --json dod assigned --host ost
```

Der Befehl gehört zum Feature `onion-dod-client`, das auch in `onion` enthalten ist. Die Beispiele setzen eingerichtete Onion-Aliase im aktiven Profil voraus. Die lokalen Zuweisungen und Lesefreigaben werden auf dem jeweiligen Host mit `harw dod assistant` verwaltet.

## Quellen und Freigaben

* Jede Option `--host` nennt genau einen Alias. Eine Abfrage umfasst einen bis acht verschiedene Hosts. Bei einem unbekannten Alias, einem direkten Ziel, einer abweichenden Profilbindung oder doppelten Knoten, Endpunkten oder Schlüsseln endet die Auswahl vor der ersten DoD-Abfrage.
* Die CLI liest ausschließlich die genannten Quellen. Sie authentifiziert jeden Host separat über dessen hinterlegten Schlüssel und stellt parallel die eingeschränkte Zuweisungsabfrage. Ein Host ohne Unterstützung dieser Abfrage gilt als nicht verfügbar. Ein Wechsel zu einer allgemeinen Befundliste, einer Direktverbindung oder einer anderen Quelle ist ausgeschlossen.
* Jeder Host liefert höchstens 16 freigegebene Hinweise. Bei leerer oder zurückgezogener Freigabe enthält eine erfolgreiche leere Antwort keine Angaben über Befunde, Uhrzeit oder Gesundheitszustand des Hosts.
* Vor der Anzeige liest die CLI positive Antworten noch einmal im selben authentifizierten Besuch. Die Reihenfolge darf sich ändern. Die Vorkommnisse, Datensatzprüfsummen, Zuweisungen, Freigaben und etwaigen Fragen müssen noch exakt übereinstimmen. Die zweite Antwort muss zeitlich mindestens der ersten entsprechen. Abgelaufene Hinweise und Antworten außerhalb des 30-Sekunden-Anzeigefensters scheiden aus.
* Die CLI prüft vor der Ausgabe den lokalen Anmeldeschlüssel, das Profil und die Bindung an die ursprünglich ausgewählten Ziele erneut. Ein Wechsel der verwalteten Route verwirft den betroffenen Stand. Schlägt eine letzte Prüfung während der Zusammenstellung fehl, verwirft die CLI die gesamte Ausgabe.

## Anzeige und Rückgabecodes

Die Reihenfolge folgt den `--host`-Optionen. Jede angezeigte Zeile gehört zu ihrem Host und bezeichnet genau einen Befund über Sentinel, Folgenummer und Prüfsumme. Die Zeile nennt außerdem Assistent, Regel, Hinweis, Epoche, Zuweisungsrevision, Freigaberevision und Ablaufzeit. Zeiten sind Unix-Sekunden. JSON überträgt Folgenummern, Epochen und Revisionen als Dezimalzeichenfolgen, damit auch große Ganzzahlen exakt bleiben.

`sources_for_rule` zählt die aktuell bestätigten Hosts mit derselben Regel. Zwei Treffer auf demselben Host zählen einmal. Die Zahl belegt keinen gemeinsamen Auslöser. Die einzelnen Befunde und Fragen bleiben getrennt. Interne Quellenkennungen, Adressen, Fragetickets, freie Befundtexte und Modellantworten fehlen in der Ausgabe.

| Code | Zustand | Bedeutung |
| --- | --- | --- |
| 0 | `current` oder `empty` | Alle ausgewählten Quellen antworteten. `empty` bedeutet, dass in dieser Abfrage kein Hinweis freigegeben war. |
| 1 | `partial` oder `unavailable` | Mindestens ein Host lieferte keinen verifizierbaren Stand. Dessen Eintrag enthält nur Alias, Status und eine leere Liste. |
| 2 | Ungültiger Aufruf | Prüfe die Namen, die Anzahl und die Eindeutigkeit der `--host`-Optionen. |
| 3 | `unavailable` | Auswahl, Anmeldung oder abschließende Prüfung fehlgeschlagen. Es werden keine Hostdaten ausgegeben. |

Eine leere Ausgabe sagt nichts über die Sicherheit oder vollständige Sensorabdeckung eines Hosts aus. Bei `partial` beziehen sich die Zählungen ausschließlich auf die bestätigten Quellen.

## Vom Hinweis zur Operatorfrage

Die Mehrhost-Abfrage bleibt rein lesend. Für die Prüfung einer Frage öffnet der Operator die reguläre DoD-Ansicht des betreffenden Hosts. Dort führt `a` zu den Zuweisungen. `Tab` wechselt die Ansicht, `r` lädt sie neu. Bei einem Hinweis mit offener Frage prüft `Enter` dieselbe Seite erneut und markiert die Frage in der Inbox nur bei gültiger, unveränderter Zuordnung. Eine Antwort erfordert anschließend die separate Prüfung und Bestätigung durch den berechtigten Menschen.
