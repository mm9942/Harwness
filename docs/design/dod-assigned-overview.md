# Freigegebene DoD-Hinweise mehrerer Hosts

Mit `harw dod assigned` kann ein angemeldeter Operator die Hinweise persönlich zugewiesener Assistenten für ausgewählte Hosts gemeinsam lesen. Die Abfrage löst weder eine Entscheidung noch einen Modellaufruf aus.

```sh
harw dod assigned --host ost --host west
harw --json dod assigned --host ost
```

Der Befehl gehört zum Feature `onion-dod-client`, das auch in `onion` enthalten ist. Die Beispiele setzen eingerichtete Onion-Aliase im aktiven Profil voraus. Die lokalen Zuweisungen und Lesefreigaben werden auf dem jeweiligen Host mit `harw dod assistant` verwaltet.

## Einrichtung für mehrere Hosts

Jeder Server benötigt seine eigene DoD-Lesefreigabe `HARW_DOD_MOBILE_READ_GRANT`, die aktive Owner-Mitgliedschaft des angemeldeten Geräts und einen eigenen verifizierten Onion-Schlüssel. Für mehrere Hosts bestätigt ein ausgewählter Server, welche konkreten Mitgliedschaften zu diesem Owner gehören. In der CLI übernimmt der erste `--host` diese Rolle. Android verwendet die aktive verwaltete Onion-Chatverbindung. Der aktive Server muss auf Android nur dann als Datenquelle ausgewählt werden, wenn seine eigenen Befunde erscheinen sollen.

1. Als lokaler Administrator auf jedem beteiligten Server `harw --json dod overview-binding --device "$DEVICE"` ausführen. Die Ausgabe enthält das Feld `binding`. Es bindet den lokalen Server und Schlüssel, Mandanten, Benutzer, Gerät, Geräte-Node, Schlüssel und die ausgestellte Mitgliedschaftsrevision. Es gewährt keinen Zugriff.
2. Vor dem Verknüpfen die Identität des Owners und die Zugehörigkeit sämtlicher ausgewählter Mitgliedschaften selbst prüfen. Die Gerätekennung kann auf jedem Server anders heißen. Der Mandant und der authentifizierte Geräte-Node samt Schlüssel müssen übereinstimmen.
3. Nur beim Start des bestätigenden Gateways `HARW_DOD_MOBILE_OVERVIEW_PEERS` auf die eigene Kennung und anschließend bis zu sieben weitere geprüfte Kennungen setzen, jeweils durch Leerzeichen getrennt. Für den ersten Beispielaufruf auf `ost` wäre das `HARW_DOD_MOBILE_OVERVIEW_PEERS="$OST_BINDING $WEST_BINDING"`. Keine Benutzerkennungen oder vollständigen Mitgliedschaftsdateien übertragen. Ein Server kann seine Freigabe nicht über einen weiteren Server vererben.
4. Zum Entfernen einer Verknüpfung die betreffende Kennung aus der Startkonfiguration streichen und das bestätigende Gateway neu starten. Ein laufender Besuch endet auch beim Entzug der Mitgliedschaft, des Geräte-Pins oder der Lesefreigabe. Neue Mitgliedschaftsrevisionen erfordern eine erneute Prüfung.

Eine einzelne Quelle bleibt unabhängig von der Liste lesbar. Ohne ausdrückliche Zuordnung lassen sich getrennte Server weder anhand gleicher Anzeigenamen noch über ähnlich benannte Konten verknüpfen. Ein Leserecht, eine Assistentenzuweisung und die Befugnis zur Beantwortung einer Frage bleiben getrennt.

## Quellen und Freigaben

* Jede Option `--host` nennt genau einen Alias. Eine Abfrage umfasst einen bis acht verschiedene Hosts. Bei einem unbekannten Alias, einem direkten Ziel, einer abweichenden Profilbindung oder doppelten Knoten, Endpunkten oder Schlüsseln endet die Auswahl vor der ersten DoD-Abfrage.
* Die CLI liest ausschließlich die genannten Quellen. Sie authentifiziert jeden Host separat über dessen hinterlegten Schlüssel und stellt parallel die eingeschränkte Zuweisungsabfrage. Ein Host ohne Unterstützung dieser Abfrage gilt als nicht verfügbar. Ein Wechsel zu einer allgemeinen Befundliste, einer Direktverbindung oder einer anderen Quelle ist ausgeschlossen.
* Jeder Host liefert höchstens 16 freigegebene Hinweise. Bei leerer oder zurückgezogener Freigabe enthält eine erfolgreiche leere Antwort keine Angaben über Befunde, Uhrzeit oder Gesundheitszustand des Hosts.
* Vor der Anzeige liest die CLI positive Antworten noch einmal im selben authentifizierten Besuch. Die Reihenfolge darf sich ändern. Die Vorkommnisse, Datensatzprüfsummen, Zuweisungen, Freigaben und etwaigen Fragen müssen noch exakt übereinstimmen. Die zweite Antwort muss zeitlich mindestens der ersten entsprechen. Abgelaufene Hinweise und Antworten außerhalb des 30-Sekunden-Anzeigefensters scheiden aus.
* Die CLI prüft vor der Ausgabe den lokalen Anmeldeschlüssel, das Profil und die Bindung an die ursprünglich ausgewählten Ziele erneut. Ein Wechsel der verwalteten Route verwirft den betroffenen Stand. Schlägt eine letzte Prüfung während der Zusammenstellung fehl, verwirft die CLI die gesamte Ausgabe.

## Android und SDK

Android öffnet im Vordergrund höchstens drei ausgewählte verwaltete Onion-Quellen gleichzeitig. Der bestätigende Server beantwortet eine getrennte Identitätsabfrage. Jede ausgewählte Quelle erhält ein eigenes Zeitlimit. Ein nicht erreichbarer Server und eine abgelehnte Freigabe erscheinen getrennt. Bei der Auswahl „Nur Zuweisungen“ bleibt eine leere Antwort frei von Uhrzeit und Gesundheitsdaten. Die alternative Übersicht zeigt den Sensorzustand, die Abdeckung und Zählwerte des eigenen Servers. Freie Befundtexte, Fragetickets, Antwortbelege und Ausführungsdaten sind in beiden Fällen ausgeschlossen.

Die Anzeigedauer beträgt höchstens 30 Sekunden ab dem Absenden der Datenabfrage. Die Übertragungsdauer, die ursprüngliche Sensorveröffentlichung und der früheste Ablauf einer Zuweisung werden berücksichtigt. Bei Verbindungsverlust, Wechsel der aktiven Verbindung oder Ablauf verwirft der Client die betreffende Ansicht. Ein Widerruf am bestätigenden Server beendet die gemeinsame Ansicht. Erneutes Öffnen erfordert eine neue Prüfung.

Im SDK öffnet `DodClient::overview_source()` einen eigenen Lesezugang pro Quelle. `DodOverviewSource::read_assignments(&issuer)` verwendet jeweils denselben bestätigenden Zugang. `DodAssignmentOverview::from_sources` nimmt nur entsprechend geprüfte Ansichten gemeinsam an. Die Verbindungen und zugehörigen Clients müssen bis zur Ausgabe aktiv bleiben. `DodClient::read_assignments()` bleibt für den einzelnen Host verfügbar.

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
