# Getrennte Client-Verbindungen über Onion

Der interaktive `Session`-Kanal behält das Erstellen, Anhängen, Absenden, Unterbrechen und Bestätigen einer Sitzung. Die folgenden Verbindungen verwenden jeweils einen eigenen WebSocket-Pfad und ein eigenes Subprotokoll. Die Sitzung stellt ihre tatsächlich ausgehandelten Rechte als Obergrenze bereit. Das Gateway prüft Gerät, Schlüssel, Rolle und Freigabe auf jeder Verbindung eigenständig.

| Kanal | Übertragene Daten | Nachrichtengrenze | Gleichzeitige Aufrufe |
| --- | --- | ---: | ---: |
| `SessionQuery` | Sitzungsverzeichnis, Projekte, Verlauf und Seiten eines bestehenden Archivpunkts | 1 MiB | 2 |
| `Attachments` | Hochladen, Lesen von Chatdateien, Medien und Vorschauen | 1 MiB | 2 |
| `JobEvents` | Gefilterte Übersicht und Stand eines Auftrags mit Cursor | 512 KiB | 2 |
| `JobControl` | Abbruch oder erneuter Start genau des angezeigten Versuchs | 16 KiB | 1 |
| `Library` | Befehle für die verschlüsselte Cloud-Bibliothek | 1 MiB | 2 |
| `DodAction` | Frische Prüfung des handelnden Menschen, Antwort und Belegabfrage | 1 MiB | 1 |

Das Gateway reserviert pro Gerät zwei der zwölf Plätze für `Session` und je einen für `JobControl` und `DodAction`. Für jeden neuen Kanal sind höchstens zwei Besuche gleichzeitig zulässig. Der Verbindungsmanager verwendet eine Verbindung nur bei unveränderter Route, Gegenstelle, lokaler Identität, Sitzung, Aushandlung und Netzwerk-Generation erneut. Ein abgebrochener Aufruf kann seine eigene Zusatzverbindung beenden. Es gibt keine automatische Wiederholung einer fachlichen Entscheidung.

Die sechs Subprotokolle der Version 1 verwenden jeweils Sitzungsschema 5. Beide Seiten prüfen die ausgehandelten Rechte und Funktionen für die jeweilige Methode. Für Medienvorschau, Dateiübertragung und DoD-Belege sind separate Funktionen erforderlich. Die Verzeichnisabfrage übernimmt die Information, ob das aktive Gerät eine Sitzung fortsetzen darf. Sie enthält keine Methode, um diese Sitzung zu ändern.

Der Server zählt die vollständige codierte Antwort einschließlich Anfragenummer und hält einen Platz bis zum Ende der Übertragung belegt. Ein Transportabbruch nach der Annahme eines Auftrags lässt dessen Ergebnis offen. Der Client muss den Zustand erneut lesen. Die Frist für die Bearbeitung einer einzelnen Zusatzanfrage beträgt 60 Sekunden. Bei gleichzeitiger Bereitschaft wechseln sich Eingaben, Antworten, Sitzungsereignisse und Verbindungsprüfungen ab. Verbindungsende und Zeitgrenzen haben Vorrang. Mit dem letzten Sitzungszugriff enden die zugehörigen Zusatzbesuche einschließlich abgelehnter Aushandlungen.

Der Sitzungskanal zählt auch noch unbestätigte Anfragen zum Anhängen einer Sitzung. Für alle Sitzungsereignisse einer Verbindung zusammen gelten höchstens 512 Warteschlangenplätze und 8 MiB für die codierten Nachrichten. Der Austausch eines Streams setzt diese Grenzen nicht zurück. Der Schreiber verwirft veraltete Ereignisse und zugehörige Fehler anhand ihrer Stream-Generation.

## Dateien

Vor dem Absenden bleibt ein entfernter Upload an den ursprünglichen Teilnehmer, sein Gerät, die Sitzung und deren Generation gebunden. Bereits veröffentlichte Dateien folgen dem Leserecht der kanonischen Nachricht. Der Server löst die Nutzerzeile und den Dateiplatz im gültigen Verlauf auf. Er bindet auch Sequenz, Herkunftsnachweis, Dateibeschreibung und Inhaltsprüfsumme an die Fortsetzung. Eine kopierte Zeile nach einer Umschreibung erfordert einen neuen Start. Das Gateway prüft die gespeicherten Bytes gegen SHA-256 und bei Fortsetzungen die betroffenen Blöcke gegen einen begrenzten Index. Der mobile Client prüft vor der Übernahme in die private Zieldatei erneut den gesamten Inhalt. Dateinamen und Textauszüge bleiben unzuverlässige Nutzerdaten. Alte unveröffentlichte Fern-Uploads ohne Gerätebindung müssen neu begonnen werden.

## Aufträge

`JobEvents` liefert begrenzte Zustandsbilder. Der Cursor unterscheidet Fortschritt, Lücke, geänderten Versuch und beides zusammen. Vergangene Zwischenzustände werden bei einer Lücke nicht rekonstruiert. Ein Bedienvorgang braucht einen frischen Cursor für denselben Auftrag, Versuch, Lease-Stand, Empfänger und dieselbe Revision. Der Speicher prüft vor dem atomaren Austausch nochmals den gesamten autorisierten Ausgangszustand. Private Personal-UIA-Aufträge bleiben ausgeschlossen.

Der Android-Bestätigungsdialog merkt sich die ausgewählte Auftragsversion. Eine Hintergrundaktualisierung darf diese Auswahl nicht überschreiben. Ändert sich der angezeigte Auftrag, ist eine neue Bestätigung erforderlich. Beim Wechsel der Sitzung verfällt die Auswahl. Eine Lücke im Verlauf wird in der Detailansicht angezeigt.

## Gemeinsame Umstellung

Aktuelle Clients benutzen diese Kanäle bei einer verwalteten Route sowie bei einer fest hinterlegten Onion-Adresse. Eine frühere Gateway-Version kann die neuen Aufrufe ablehnen. Der Client weicht dann weder auf den Sitzungskanal noch auf eine Direktverbindung aus. Bei verwalteten Routen müssen Gateway und Clients gemeinsam umgestellt werden, da das neue Gateway die ausgelagerten Methoden auf `Session` sperrt. Die unverwaltete Sitzung behält die bisherigen Lese- und Auftragsmethoden für ältere Clients. Entfernte DoD-Antworten und die Abfrage bestimmter Belege erfordern immer `DodAction`. Die lokale Unix-Schnittstelle bleibt separat geschützt.

Die angegebenen Größen sind konfigurierte Grenzen. Messungen zu Durchsatz, Latenz und Energieverbrauch sowie die Prüfung mit echten Veröffentlichungen stehen aus.
