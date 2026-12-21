# Mit einer persönlichen UIA über Onion sprechen

Auf dem Linux-Client das aktive Profil mit dem bereits eingerichteten Onion-Zugang zum Koordinator verwenden. `ALIAS` ist der gespeicherte Hostname aus diesem Profil. Die Anmeldung und der Hostschlüssel müssen zum eingerichteten Gerät passen. Die Oberfläche öffnet eine persönliche Unterhaltung. Allgemeine Sitzungen und Programmierwerkzeuge sind davon getrennt.

```sh
harw uia discover --host ALIAS
harw uia chat --host ALIAS
harw uia chat --host ALIAS --instance UIA select
harw --json uia chat --host ALIAS status
```

`UIA` durch die exakte Instanz-ID aus der Übersicht ersetzen. Pro Profil stehen bis zu 64 Instanzen zur Auswahl. Mehrere Instanzen können denselben Namen haben. Ohne ID verwendet der Client die zuletzt auf diesem Gerät ausgewählte und aktuell bestätigte Instanz. Fehlt sie, zeigt die interaktive Ansicht die Auswahl. Mit `--json` führt der Aufruf ohne Unterbefehl eine Statusabfrage aus.

## In der Vollbildansicht

| Taste | Aktion |
|---|---|
| F1 | Ungelesene Nachrichten prüfen und den gemeinsamen Lesestand ausdrücklich bestätigen |
| F2 | Eine persönliche UIA auswählen |
| F3 | Freigegebene Modelloptionen prüfen und auswählen |
| F4 | Namen, Instanz, Verbindung und wirksame Geräterechte prüfen |
| F5 | Das Gespräch auf der neuesten Seite öffnen |
| F6 | Wenn vorhanden die vorige Seite abrufen |
| F7 | Ungeklärte Zustellung abfragen |
| F8 | Den zuletzt ausgewählten Hintergrundauftrag aktualisieren |
| F9 | Die freigegebene Persona-Revisionsnummer lesen |
| F10 | Für das letzte in dieser Ansicht bestätigte Nachrichtenpaar einen bereits genehmigten Leseauftrag prüfen |
| F11 | Die Instanz pausieren oder fortsetzen |
| F12 | Lokale Auswahl und Wiederherstellungsdaten der Instanz entfernen |
| Strg+E | Die freigegebene lokale Einrichtung abrufen |
| Strg+N | Das für dieses Gerät freigegebene Notizbuch öffnen |
| Strg+T | Freigegebene Termine und ihren letzten Stand lesen |
| Strg+Q | Schließen |

Pfeiltasten wählen eine Option aus. Bild auf und Bild ab verschieben den Text. Eingabe sendet einen vorhandenen Entwurf oder öffnet die gewählte Option. Strg+J fügt einen Zeilenumbruch ein. Änderungen mit Sicherheitsabfrage erst nach der Prüfung mit `Y` bestätigen. Escape verwirft die Abfrage. Der Chat kennzeichnet eine eigenständig begonnene Nachricht der UIA als Initiative.

Eine offene neueste Seite ohne Entwurf wird nach einer Minute neu geprüft. Andere Ansichten, Entwürfe und Bestätigungen verfallen nach fünf Minuten. Bei einer geänderten Berechtigung erneut auswählen. Nachrichten werden erst nach dem Abruf aus dem freigegebenen Verlauf angezeigt.

## Verlauf und Versand im Terminal

```sh
harw --json uia chat --host ALIAS --instance UIA history
harw uia chat --host ALIAS --instance UIA history --before MESSAGE
harw uia chat --host ALIAS --instance UIA history --item MESSAGE --part 2
```

`data.messages` enthält die Nachrichten der abgerufenen Seite in zeitlicher Reihenfolge. Bei Unterstützung durch den Koordinator enthält jedes Element unter `recorded_at` den gespeicherten UTC-Zeitpunkt. Dieser gilt auch für alle weiteren Textteile. Bei älteren Koordinatoren bleibt das Feld `null` und die Anzeige lässt die Zeit weg. `data.before` bezeichnet den Einstieg zur vorigen Seite. Längere Texte mit `has_more` lassen sich in Teilen lesen. Bei einem neuen Aufruf wird die gesuchte ID in einem begrenzten Rückblick über höchstens 64 Seiten gesucht. `data.continuity=gap` bedeutet, dass die vorherige lokale Position auf der aktuellen Seite fehlt. Dann ältere Seiten nachladen. Das Öffnen des Verlaufs ändert den gemeinsamen Lesestand nicht.

Für eine neue Nachricht die neueste Seite lesen und ihr aktuelles `data.review` übernehmen. Der Befehl liest über die Standardeingabe höchstens 4096 Byte UTF-8. Leerraum und Zeilenumbrüche bleiben erhalten. Bei einem geänderten Verlauf, einer anderen Auswahl oder einer neuen Konfiguration die Seite erneut prüfen.

```sh
printf '%s' 'Was steht für heute an?' | harw uia chat --host ALIAS --instance UIA send --review TOKEN
harw --json uia chat --host ALIAS --instance UIA receipt
```

Für einen Arbeitsbezug optional `--export PATH` an `send` anhängen. Eine direkte Bestätigung des Nachrichtenpaars kann die Referenz als neue private Datei im eigenen Verzeichnis speichern. Die Datei enthält eine Zuordnung zum Arbeitseingang und gehört unter Zugriffsschutz. Ein späterer Belegabruf kann diesen Export nicht nachholen.

Bei unklarer Übertragung den Beleg und den Verlauf prüfen. Der Client sendet von sich aus kein zweites Mal. `user_committed` bestätigt allein die eigene Nachricht. `unknown` und `unavailable` lassen die Zustellung offen. Der Client sperrt erneuten Versand bei einem offenen Beleg. Erst nach manueller Prüfung kann man ihn mit `acknowledge --review TOKEN` lokal entfernen. Den dafür ausgewiesenen Token aus `receipt` verwenden. Die ursprüngliche Nachricht kann weiterhin eintreffen.

Mit F8 den genehmigten Auftrag öffnen und „Auftragsstatus im Chat laufend anzeigen“ wählen. Diese Option setzt eine aktuelle Auskunft über beide Geräterechte für Verlauf und Aktivitätsstatus voraus. Die Zeile im Gespräch aktualisiert sich im Abstand von 30 Sekunden, auch während der Texteingabe. Eine Eingabe zum Senden hat Vorrang vor der Abfrage. Mit F8 lässt sich das Mitlesen wieder ausschalten. Ein Wechsel der Identität, des Auftrags oder der Freigabe beendet die Beobachtung. Sie startet keinen Auftrag und gilt nur für diese Sitzung.

```sh
harw --json uia chat --host ALIAS --instance UIA inbox
harw uia chat --host ALIAS --instance UIA mark-read --review TOKEN
```

Für `mark-read` den Wert aus `data.read_review` verwenden. Der Lesestand gilt bis zur letzten geprüften Nachricht für die eigenen Geräte. Der Client zeigt Initialen und die Zahl ungelesener Nachrichten an. Im JSON steht `has_avatar` für ein verfügbares Profilbild.

## Rechte und Bedienaktionen

Die Übersicht gibt Auskunft über freigegebene Instanzen. Für jede weitere Aktion prüft der Koordinator die konkrete Berechtigung erneut. Die JSON-Statusansicht zeigt die Rechte in `data.capabilities`, den Prüfstand in `data.permissions_verified` und die zugehörigen Methoden und Eingaben in `data.operator_routes`. Ein älterer Koordinator kann diese zusätzliche Abfrage ablehnen. In diesem Fall bleibt der Umfang optionaler Rechte ungeklärt. `check_at_use` erfordert weiterhin die erfolgreiche Aushandlung und Prüfung beim Aufruf. Dem Gesprächsmodell stehen keine lokalen Werkzeuge zur Verfügung.

Die folgenden Befehle zeigen jeweils die freigegebene Ansicht. Bei Änderungen den gerade geprüften Wert aus `data.review` für die jeweilige Aktion übernehmen.

```sh
harw uia chat --host ALIAS --instance UIA persona
harw uia chat --host ALIAS --instance UIA settings
harw uia chat --host ALIAS --instance UIA setup
harw uia chat --host ALIAS --instance UIA apply --index 2 --review TOKEN
harw uia chat --host ALIAS --instance UIA lifecycle
harw uia chat --host ALIAS --instance UIA pause --review TOKEN
harw uia chat --host ALIAS --instance UIA resume --review TOKEN
```

Die Einrichtungsansicht ruft die zuletzt an dieses Gerät freigegebene Übergabe aus dem Notizbuch ab. Sie erfordert eine eigene Notizbuchfreigabe und das aktuelle Recht, den Verlauf zu lesen und Nachrichten zu senden. Eine fehlende Übergabe oder Prüfung bleibt ausdrücklich unbekannt. Die angezeigten lokalen Beobachtungen gelten für den angegebenen Zeitpunkt. Der Abruf prüft keine Verbindung zum Anbieter oder Gateway und speichert keine Kopie auf dem Client.

Die Persona-Ansicht zeigt bei eigener Freigabe den Revisionszähler. Die [Freigabe beschreibender Felder für einen Prozessor](../design/personal-uia-persona-disclosure.md) bleibt eine gesonderte Entscheidung. Das Modellmenü enthält nur die vom Owner genehmigten Einträge. Jede Änderung erhöht die Konfigurationsrevision. Ältere Belege und Auftragsbezüge können damit ungültig werden. Bei unklarer Bestätigung zuerst den aktuellen Zustand lesen.

Am Koordinator kann der Owner einem Gerät mit Freigabe- und Steuerungsrecht zeitlich begrenzt das Pausieren und Fortsetzen erlauben. Die Grant-Vorschau enthält alle neuen Rechte und ersetzt bei Bestätigung die bisherige Freigabe. Dieses Beispiel gewährt nur Auswahl und Betriebszustand.

```sh
harw uia grant-personal --device DEVICE --instance UIA --manage-lifecycle --expires-at RFC3339_TIME
harw uia grant-personal --device DEVICE --instance UIA --manage-lifecycle --expires-at RFC3339_TIME --confirm TOKEN
```

Die Frist beträgt höchstens 24 Stunden. `--until-revoked` ist dafür ausgeschlossen. Bei einer aktiven Instanz weitere gewünschte Rechte ausdrücklich in beide Aufrufe aufnehmen. Während einer Pause bleiben bisherige Leserechte wirksam. Neue Nachrichten und Aufträge sind gesperrt. Die Wiederherstellung der Betriebsfreigabe für eine pausierte Instanz kann ohne weitere Zugriffe erfolgen. Übergabe, Übernahme und Stilllegung sind lokale Owner-Aktionen.

## Hintergrundarbeit und lokale Daten

```sh
harw uia chat --host ALIAS --instance UIA watch --kind cycle --reference PATH
harw uia chat --host ALIAS --instance UIA watch --kind work-driver --reference PATH
harw uia chat --host ALIAS --instance UIA activity
harw uia chat --host ALIAS --instance UIA forget --confirm
```

`watch` benötigt eine private Statusreferenz des Owners und die Aktivitätsfreigabe. Die zuletzt erfolgreich geöffnete Referenz bleibt für `activity` ausgewählt. Ein mit F10 geprüfter Leseauftrag erfordert ein gesondertes Delegationsrecht sowie eine konkrete Vorabgenehmigung. Bei unklarer Aufnahme zuerst F8 verwenden. Die Aufnahme bestätigt noch keine Ausführung oder fachliche Abnahme.

Das Gerät speichert die Auswahl, die zuletzt geladene Nachrichten-ID, einen gegebenenfalls offenen Versandbeleg und die aktuelle Statusreferenz verschlüsselt im Profil unter `personal-uia-chat`. Die Schlüssel liegen lokal im geschützten Profil. Ein vollständiger Zugriff auf Profil und Schlüssel kann diese Daten offenlegen. Ein lokales Gesprächsarchiv wird nicht angelegt. `forget --confirm` entfernt die lokalen Daten für die ausgewählte Instanz. Auf dem Koordinator bleiben Verlauf und freigegebene Aufträge erhalten.


## Notizen über ein freigegebenes Gerät

Der Owner schaltet am Koordinator den Fernzugriff je Gerät und Notizbuch ausdrücklich ein. Das Gerät braucht die aktive Mitgliedschaft, eine eigene Notizbuchfreigabe und das Recht, die UIA auszuwählen, ihren Verlauf zu lesen und Nachrichten zu senden. Zunächst den gewünschten Umfang mit `read` oder `edit` prüfen. Zum Entziehen `off` verwenden. Die Freigabe mit dem angezeigten Token und denselben Parametern bestätigen.

```sh
harw uia notebook --device DEVICE --instance UIA share --access read
harw uia notebook --device DEVICE --instance UIA share --access read --confirm TOKEN
```

Auf dem Client öffnet Strg+N die Notizen. Mit den Pfeiltasten einen Eintrag, die Suche oder die nächste Seite wählen und die Eingabetaste drücken. Für eine neue Notiz die ID in die erste Zeile schreiben und nach Strg+J den Text eingeben. Die ID beginnt mit einem Buchstaben oder einer Ziffer und enthält bis zu 80 ASCII-Buchstaben, Ziffern, Bindestriche und Unterstriche. Speichern und Löschen erfordern eine eigene Bestätigung. Geschützte Einträge bleiben schreibgeschützt. Für den privaten Editor und die Suche wird keine Nachricht an das Gesprächsmodell gesendet.

```sh
harw --json uia chat --host ALIAS --instance UIA notebook list
harw --json uia chat --host ALIAS --instance UIA notebook get --id NOTE
harw --json uia chat --host ALIAS --instance UIA notebook scheduled
harw --json uia chat --host ALIAS --instance UIA notebook list --filter-stdin < suchbegriff.txt
```

`list --archived` bezieht archivierte Notizen ein. Ein Suchtext auf stdin darf höchstens 256 Byte umfassen und keine Zeilenumbrüche enthalten. Pro Seite werden höchstens 20 Einträge ausgegeben. Für Folgeseiten die bisherige Abfrage mit `--offset` aus `data.result.next_offset` und `--review` aus `data.page_review` wiederholen. Die Terminübersicht zeigt nur beobachtete Ergebnisse. Ein leerer Änderungsstand bedeutet, dass ein vergleichbares Ergebnis fehlt.

Mit `edit` kann das Gerät eigene, ungeschützte Textnotizen bearbeiten. Für neue IDs die Revision `0` und `data.create_review` aus `list` verwenden. Bestehende Notizen verlangen `data.result.note.revision` und `data.review` aus `get`. Der Text kommt als UTF-8 von stdin. Zeilenumbrüche zählen zu den höchstens 16.384 Byte. Im folgenden Beispiel wird die geprüfte Revision `4` ersetzt.

```sh
harw --json uia chat --host ALIAS --instance UIA notebook save --id NOTE --revision 4 --review REVIEW < notiz.txt
harw uia chat --host ALIAS --instance UIA notebook save --id NOTE --revision 4 --review REVIEW --confirm TOKEN < notiz.txt
```

Der erste Aufruf zeigt die Vorschau. Die Bestätigung aus `data.confirmation` gilt für exakt diesen Text und die gewählte Revision. Beim Löschen dieselben Schritte mit `delete` ohne stdin durchführen. **Löschen entfernt auch frühere Revisionen.** Nach einer unklaren Antwort oder einem Konflikt die bestehende ID erneut prüfen. Der Client führt keinen automatischen Schreibversuch aus. Die Ansicht und ihre Prüfwerte gelten höchstens 90 Sekunden und enden spätestens mit der Gerätefreigabe. Der Client speichert keine Kopie des Notizbuchs.
