# Mit einer persönlichen UIA über Onion sprechen

Auf dem Linux-Client das aktive Profil mit dem bereits eingerichteten Onion-Zugang zum Koordinator verwenden. `ALIAS` ist der gespeicherte Hostname aus diesem Profil. Die Anmeldung und der Hostschlüssel müssen zum eingerichteten Gerät passen. Die Oberfläche öffnet eine persönliche Unterhaltung. Allgemeine Sitzungen und Programmierwerkzeuge sind davon getrennt. Andere Chats, Webseiten oder Hosts erreicht die UIA nur über Werkzeuge, die du einschaltest, siehe [Werkzeuge im Gespräch](#werkzeuge-im-gespräch).

```sh
harw uia discover --host ALIAS
harw uia chat --host ALIAS
harw uia chat --host ALIAS --instance UIA select
harw --json uia chat --host ALIAS status
```

`UIA` durch die exakte Instanz-ID aus der Übersicht ersetzen. Pro Profil stehen bis zu 64 Instanzen zur Auswahl. Mehrere Instanzen können denselben Namen haben. Ohne ID verwendet der Client die zuletzt auf diesem Gerät ausgewählte und aktuell bestätigte Instanz. Fehlt sie, zeigt die interaktive Ansicht die Auswahl. Mit `--json` führt der Aufruf ohne Unterbefehl eine Statusabfrage aus.

Auf dem Server selbst öffnet `harw uia chat --local` dasselbe Gespräch, wenn es einmalig mit `harw uia local-access enable` erlaubt wurde. Einzelheiten stehen in der [Befehlsübersicht](../cli.md#open-the-conversation-directly-on-the-server).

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
| Strg+A | Lokales Dokument als Entwurf prüfen |
| Strg+B | Termine nach separater Freigabe verwalten |
| Strg+G | Operatoransicht für freigegebene Endpunkte öffnen |
| Strg+L | Lernvorschläge prüfen |
| Strg+O | Kontaktregeln und Ruhezeiten prüfen |
| Strg+P | Das freigegebene Ziel und den Plan prüfen |
| Strg+R | Persönliche Erinnerungen und deren Freigaben prüfen |
| Strg+S | Bei leerem Entwurf eine sichtbare Nachricht als Notiz vorschlagen |
| Strg+D | Bei leerem Eingabefeld separat autorisierte DoD-Hinweise für diese UIA anzeigen |
| Strg+E | Die freigegebene lokale Einrichtung abrufen |
| Strg+N | Das für dieses Gerät freigegebene Notizbuch öffnen |
| Strg+T | Freigegebene Termine und ihren letzten Stand lesen |
| Strg+Q | Schließen |

Pfeiltasten wählen eine Option aus. Bild auf und Bild ab verschieben den Text. Eingabe sendet einen vorhandenen Entwurf oder öffnet die gewählte Option. Strg+J fügt einen Zeilenumbruch ein. Änderungen mit Sicherheitsabfrage erst nach der Prüfung mit `Y` bestätigen. Escape verwirft die Abfrage. Der Chat kennzeichnet eine eigenständig begonnene Nachricht der UIA als Initiative.

Eine offene neueste Seite ohne Entwurf wird nach einer Minute neu geprüft. Andere Ansichten, Entwürfe und Bestätigungen verfallen nach fünf Minuten. Bei einer geänderten Berechtigung erneut auswählen. Nachrichten werden erst nach dem Abruf aus dem freigegebenen Verlauf angezeigt.

## Zugewiesene DoD-Hinweise

Mit F4 die Zugriffsübersicht öffnen. Dort lassen sich gesonderte Abfragen für die Einrichtung, das Notizbuch, Termine und DoD aufrufen. Das Vorhandensein der Menüpunkte bestätigt keine Berechtigung. Strg+D öffnet die DoD-Ansicht bei leerem Chatfeld direkt. Beim Bearbeiten eines Entwurfs löscht Strg+D das nächste Zeichen.

```sh
harw --json uia chat --host ALIAS --instance UIA assigned
```

Der Operator benötigt eine eigene Freigabe am gewählten Host. Die Ansicht zeigt nur Hinweise mit passender Instanz-ID, aktuellem Namen und Koordinatorepoche. Die Quellenbezeichnung A gilt ausschließlich in dieser einzelnen Ansicht. Sie verbindet keine Geräte oder Mandanten. Der Client prüft die Zuordnung zweimal, blendet abgelaufene Hinweise aus und schließt die Ansicht spätestens nach 20 Sekunden. Die Hinweise gelangen weder in den Chatverlauf noch ins Notizbuch oder an das Modell. Die Entscheidung über einen Vorfall bleibt im Operator-Postfach. Eine gesonderte Übersicht mehrerer unabhängig autorisierter Hosts liefert `harw dod assigned --host ALIAS --host ANDERER_ALIAS`.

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

Dateien und Bilder kommen mit `--attach` dazu. Die Option ist wiederholbar, eine Datei darf höchstens 8 MiB groß sein, und Verknüpfungen werden nicht verfolgt.

```sh
printf '%s' 'Was steht auf diesem Bild?' | harw uia chat --host ALIAS --instance UIA send --review TOKEN --attach bild.png
```

Ein Bild geht an das gewählte Modell. Unterstützt es keine Bilder, wird nichts gesendet und der Grund angezeigt. Auf der neuesten Seite des Verlaufs steht unter `tools`, welche Arten von Werkzeugen eine Antwort benutzt hat. `null` bedeutet, dass es unbekannt ist. Auf derselben Maschine mit `--local` gibt es keine Dateien.

Für einen Arbeitsbezug optional `--export PATH` an `send` anhängen. Eine direkte Bestätigung des Nachrichtenpaars kann die Referenz als neue private Datei im eigenen Verzeichnis speichern. Die Datei enthält eine Zuordnung zum Arbeitseingang und gehört unter Zugriffsschutz. Ein späterer Belegabruf kann diesen Export nicht nachholen.

Bei unklarer Übertragung den Beleg und den Verlauf prüfen. Der Client sendet von sich aus kein zweites Mal. `user_committed` bestätigt allein die eigene Nachricht. `unknown` und `unavailable` lassen die Zustellung offen. Der Client sperrt erneuten Versand bei einem offenen Beleg. Erst nach manueller Prüfung kann man ihn mit `acknowledge --review TOKEN` lokal entfernen. Den dafür ausgewiesenen Token aus `receipt` verwenden. Die ursprüngliche Nachricht kann weiterhin eintreffen.

Mit F8 den genehmigten Auftrag öffnen und „Auftragsstatus im Chat laufend anzeigen“ wählen. Diese Option setzt eine aktuelle Auskunft über beide Geräterechte für Verlauf und Aktivitätsstatus voraus. Die Zeile im Gespräch aktualisiert sich im Abstand von 30 Sekunden, auch während der Texteingabe. Eine Eingabe zum Senden hat Vorrang vor der Abfrage. Mit F8 lässt sich das Mitlesen wieder ausschalten. Ein Wechsel der Identität, des Auftrags oder der Freigabe beendet die Beobachtung. Sie startet keinen Auftrag und gilt nur für diese Sitzung.

```sh
harw --json uia chat --host ALIAS --instance UIA inbox
harw uia chat --host ALIAS --instance UIA mark-read --review TOKEN
```

Für `mark-read` den Wert aus `data.read_review` verwenden. Der Lesestand gilt bis zur letzten geprüften Nachricht für die eigenen Geräte. Der Client zeigt Initialen und die Zahl ungelesener Nachrichten an. Im JSON steht `has_avatar` für ein verfügbares Profilbild.

## Rechte und Bedienaktionen

Die Übersicht gibt Auskunft über freigegebene Instanzen. Für jede weitere Aktion prüft der Koordinator die konkrete Berechtigung erneut. Die JSON-Statusansicht zeigt die Rechte in `data.capabilities`, den Prüfstand in `data.permissions_verified` und die zugehörigen Methoden und Eingaben in `data.operator_routes`. Ein älterer Koordinator kann diese zusätzliche Abfrage ablehnen. In diesem Fall bleibt der Umfang optionaler Rechte ungeklärt. `check_at_use` erfordert weiterhin die erfolgreiche Aushandlung und Prüfung beim Aufruf. Am Anfang hat das Gesprächsmodell keine Werkzeuge. Welche du einschalten kannst, steht unter [Werkzeuge im Gespräch](#werkzeuge-im-gespräch).

Die folgenden Befehle zeigen jeweils die freigegebene Ansicht. Bei Änderungen den gerade geprüften Wert aus `data.review` für die jeweilige Aktion übernehmen.

```sh
harw uia chat --host ALIAS --instance UIA persona
harw uia chat --host ALIAS --instance UIA settings
harw uia chat --host ALIAS --instance UIA setup
harw uia chat --host ALIAS --instance UIA apply --index 2 --review TOKEN
harw uia chat --host ALIAS --instance UIA lifecycle
harw uia chat --host ALIAS --instance UIA pause --review TOKEN
harw uia chat --host ALIAS --instance UIA resume --review TOKEN
harw uia chat --host ALIAS --instance UIA pause-work --review TOKEN
harw uia chat --host ALIAS --instance UIA resume-work --review TOKEN
```

`pause-work` und `resume-work` verwenden den Wert aus `data.work_review` von `lifecycle`. Sie sperren oder erlauben nur neue Arbeit. Gespräch, laufende Arbeit und Konfigurationsrevision bleiben unverändert. Solange `data.work_paused` den Wert `null` hat, meldet der Host den Zustand nicht und beide Befehle sind nicht verfügbar.

Die Einrichtungsansicht ruft die zuletzt an dieses Gerät freigegebene Übergabe aus dem Notizbuch ab. Sie erfordert eine eigene Notizbuchfreigabe und das aktuelle Recht, den Verlauf zu lesen und Nachrichten zu senden. Eine fehlende Übergabe oder Prüfung bleibt ausdrücklich unbekannt. Die angezeigten lokalen Beobachtungen gelten für den angegebenen Zeitpunkt. Der Abruf prüft keine Verbindung zum Anbieter oder Gateway und speichert keine Kopie auf dem Client. Wurden die Einrichtungsschritte mit `--share-steps` geteilt, zeigt die Ansicht auch diese, siehe [Einrichtungsschritte teilen](#einrichtungsschritte-teilen).

Die Persona-Ansicht zeigt bei eigener Freigabe den Revisionszähler. Die [Freigabe beschreibender Felder für einen Prozessor](../design/personal-uia-persona-disclosure.md) bleibt eine gesonderte Entscheidung. Das Modellmenü enthält nur die vom Owner genehmigten Einträge. Jede Änderung erhöht die Konfigurationsrevision. Ältere Belege und Auftragsbezüge können damit ungültig werden. Bei unklarer Bestätigung zuerst den aktuellen Zustand lesen.

Am Koordinator kann der Owner einem Gerät mit Freigabe- und Steuerungsrecht das Pausieren und Fortsetzen erlauben. Die Grant-Vorschau enthält alle neuen Rechte und ersetzt bei Bestätigung die bisherige Freigabe. Dieses Beispiel gewährt nur Auswahl und Betriebszustand.

```sh
harw uia grant-personal --device DEVICE --instance UIA --manage-lifecycle
harw uia grant-personal --device DEVICE --instance UIA --manage-lifecycle --confirm TOKEN
```

Das Recht erfordert ein Owner-Gerät und gilt deshalb bis zum Widerruf mit `harw uia revoke-personal`. `--expires-at` wird für Owner-Geräte abgelehnt. Bittet ein Gerät selbst um Zugang, beantwortet `harw device approve` die Anfrage. Bei einer aktiven Instanz weitere gewünschte Rechte ausdrücklich in beide Aufrufe aufnehmen. Während einer Pause bleiben bisherige Leserechte wirksam. Neue Nachrichten und Aufträge sind gesperrt. Die Wiederherstellung der Betriebsfreigabe für eine pausierte Instanz kann ohne weitere Zugriffe erfolgen. Übergabe, Übernahme und Stilllegung sind lokale Owner-Aktionen.

### Einrichtungsschritte teilen

Mit `--share-steps` sieht ein Gerät zusätzlich zur Übergabe den Stand der Einrichtungsschritte. Führe die Befehle auf dem Gateway aus. Das Notizbuch muss für dieses Gerät eingeschaltet sein.

```sh
harw setup plan --step handoff --device DEVICE --instance UIA --source-receipt RECEIPT --share-steps
harw setup resume --step handoff --device DEVICE --instance UIA --source-receipt RECEIPT --share-steps --confirm PLAN
harw setup resume --step handoff --device DEVICE --instance UIA --source-receipt RECEIPT --share-steps --confirm PLAN --approve-effect STEP
```

`RECEIPT` ist die `receipt_id` des geprüften Schritts `bootstrap`. `PLAN` ist der Wert `confirm` aus der ersten Ausgabe, `STEP` der Wert `approve_effect` aus der zweiten. Wiederhole alle anderen Optionen unverändert.

- Die Option gilt nur mit `--step handoff`. Ohne sie wird nur die Übergabe geteilt.
- Nur dieses eine Gerät sieht Art, Stand und Zeit der Schritte des aktuellen Einrichtungsplans. Namen, Pfade und Adressen sind nicht dabei. Das Gerät darf damit keinen Schritt ausführen.
- Ein Plan, der sich nicht lesen lässt, erscheint als unbekannt.
- Das Teilen gilt, bis du dem Gerät den Notizbuchzugriff mit `harw uia notebook --device DEVICE --instance UIA disable` entziehst. Der Befehl zeigt zuerst eine Vorschau. Wiederhole ihn mit `--confirm` und dem Wert aus `confirmation`. Das beendet auch künftige Termine und Beobachtungen dieses Geräts. Eine spätere Übergabe ohne die Option beendet das Teilen nicht.

#### Einrichtungsvorschlag prüfen und teilen

- `harw setup proposals` zeigt auf dem Gateway den vorbereiteten Vorschlag mit Wirkung, Ende und passendem Befehl. Es genehmigt nichts.
- `harw setup help-chat` prüft den Stand, fragt nach deiner Zustimmung die Einrichtungshilfe und bereitet höchstens einen Vorschlag vor. Auch das genehmigt nichts.

Damit genau dieses Gerät den Vorschlag sieht, starte auf dem Gateway eine Übergabe. Den Befehl mit `STEP` und `REFERENCE` nennt `harw setup proposals` unter `share_command`, wenn sich der Vorschlag so teilen lässt:

```sh
harw setup plan --step handoff --instance UIA --device DEVICE \
  --source-receipt RECEIPT --offer STEP --expect-proposal REFERENCE
```

Für `select-model` und `check-provider` zusätzlich `--provider` und `--model-id` angeben. Bestätige danach wie oben mit `harw setup resume` und denselben Optionen. Die Clients zeigen den Vorschlag nur an. Es gibt dort keine Schaltfläche zum Anwenden. Einzelheiten stehen in der [geführten Einrichtung](../design/assistant-guided-setup.md#prepared-model-check-and-repair-proposals).

## Hintergrundarbeit und lokale Daten

```sh
harw uia chat --host ALIAS --instance UIA watch --kind cycle --reference PATH
harw uia chat --host ALIAS --instance UIA watch --kind work-driver --reference PATH
harw uia chat --host ALIAS --instance UIA activity
harw uia chat --host ALIAS --instance UIA activity --follow
harw uia chat --host ALIAS --instance UIA tasks [--state running|waiting|finished] [--after CURSOR]
harw uia chat --host ALIAS --instance UIA tasks --work HANDLE
harw uia chat --host ALIAS --instance UIA results list
harw uia chat --host ALIAS --instance UIA results show --peer WORK
harw uia chat --host ALIAS --instance UIA results compare --peer WORK
harw uia chat --host ALIAS --instance UIA forget --confirm
```

`watch` benötigt eine private Statusreferenz des Owners und die Aktivitätsfreigabe. Die zuletzt erfolgreich geöffnete Referenz bleibt für `activity` ausgewählt. Ein mit F10 geprüfter Leseauftrag erfordert ein gesondertes Delegationsrecht sowie eine konkrete Vorabgenehmigung. Bei unklarer Aufnahme zuerst F8 verwenden. Die Aufnahme bestätigt noch keine Ausführung oder fachliche Abnahme.

Ein Gespräch kann bis zu 64 MiB umfassen. Ältere Teile eines langen Gesprächs erreichen das Modell als Zusammenfassung. Sie liegt verschlüsselt auf dem Koordinator neben dem Gespräch. Der vollständige Verlauf bleibt lesbar.

Mit einem Satz wie „Zurück zur Idee mit dem Gartenhaus“ sucht der Koordinator die frühere Stelle in diesem Gespräch. Die Suche vergleicht Wörter und verwendet kein Modell. Passen mehrere Stellen, fragt die Assistenz nach. Findet sie nichts, sagt sie das. Andere Gespräche, Assistenzen und Projekte werden nicht durchsucht.

`tasks` zeigt, woran die Assistenz arbeitet, was wartet und was beendet ist. `--work` öffnet einen Eintrag mit dem Wert aus der Liste. Meldet der Host eine Lücke, ist die Liste ausdrücklich unvollständig. `activity --follow` liest die laufende Arbeit alle 30 Sekunden, höchstens eine Stunde lang, und gibt nur Änderungen aus. Beide Befehle lesen nur und brauchen keine Statusreferenz. Sie erfordern auf einem Owner-Gerät die Rechte `ObserveActivity`, `Discover`, `ReadConversation` und `SendMessage`.

`results list` und `results show` zeigen geprüfte Ergebnisse. `results decide` speichert nach einer Vorschau die Entscheidung `accepted`, `rejected` oder `clarification-requested`. Eine Entscheidung startet, veröffentlicht und genehmigt nichts. Die Ausgabe nennt jeweils den vollständigen nächsten Befehl.

Die Liste enthält auch Ergebnisse von Assistenzen auf anderen Servern, immer mit dem Namen des Servers. `--peer WORK` öffnet ein solches Ergebnis, `--work WORK` meint immer eine Arbeit auf diesem Server. Der Text der anderen Assistenz ist ein ungeprüfter Hinweis, kein Nachweis. Eine Entscheidung bleibt auf deinem Server und ändert auf dem anderen nichts. `results compare` zeigt mit `--work` oder `--peer` die Antworten auf dieselbe Aufgabe nebeneinander und entscheidet nicht, welche stimmt. Fehlt ein Ergebnis, nennt die Ausgabe den Grund. Ergebnisse von anderen Servern und Vergleiche gibt es nur auf einem Gerät, das entscheiden darf. Ein älterer Server zeigt nur seine eigenen Ergebnisse und die Ausgabe sagt das.

Das Gerät speichert die Auswahl, die zuletzt geladene Nachrichten-ID, einen gegebenenfalls offenen Versandbeleg und die aktuelle Statusreferenz verschlüsselt im Profil unter `personal-uia-chat`. Die Schlüssel liegen lokal im geschützten Profil. Ein vollständiger Zugriff auf Profil und Schlüssel kann diese Daten offenlegen. Nachrichten werden lokal nicht gespeichert, außer du schaltest die [Offline-Kopie](#offline-kopie-des-gesprächs) ein. `forget --confirm` entfernt die lokalen Daten für die ausgewählte Instanz, auch die Offline-Kopie. Auf dem Koordinator bleiben Verlauf und freigegebene Aufträge erhalten.

## Offline-Kopie des Gesprächs

Mit der Offline-Kopie kannst du die neuesten Nachrichten auch ohne Verbindung lesen. Sie ist am Anfang aus. Du schaltest sie für jede UIA einzeln ein.

```sh
harw uia chat --host ALIAS --instance UIA offline-copy show
harw uia chat --host ALIAS --instance UIA offline-copy on
harw uia chat --host ALIAS --instance UIA offline-copy off
```

In der Vollbildansicht findest du sie in der Zugriffsübersicht (F4) unter „Offline-Kopie“. Das Gerät braucht das Recht, das Gespräch zu lesen. Mit `--local` gibt es keine Offline-Kopie.

`on` speichert nur deine Wahl. Nachrichten werden erst gespeichert, wenn du danach die neueste Seite öffnest, mit `history` oder F5.

**Was gespeichert wird**

- Die neuesten 8 Nachrichten aus bis zu 8 Gesprächen. Kommt ein weiteres dazu, fällt das älteste weg.
- Höchstens 7 Tage ab der letzten Bestätigung und nie länger als die Freigabe des Geräts.
- Die Kopie liegt verschlüsselt im Profil neben den übrigen Chatdaten.
- Nicht gespeichert werden ältere Seiten, weitere Teile langer Nachrichten, Dateien, Angaben zu Werkzeugen, Vorschläge und laufender Text. Lange Nachrichten sind als gekürzt gekennzeichnet.

**Ohne Verbindung**

`offline-copy show`, `history` und die Vollbildansicht zeigen dann die Kopie der zuletzt ausgewählten UIA mit dem Zeitpunkt der letzten Bestätigung. Sie ist nie der aktuelle Stand. Du kannst daraus nichts senden oder ändern. Ein einzelner Befehl zeigt immer das Hauptgespräch. Benannte Gespräche siehst du in der Vollbildansicht.

Mit `--json` steht dann `offline` auf `true` und `data.status` auf `offline_copy`. Dazu kommen `data.confirmed_at` und `data.messages`, `data.review` ist `null`. Mit Verbindung meldet `offline-copy show` in `data.status` den Wert `on` oder `off`.

**Wann die Kopie gelöscht wird**

- `off` löscht sie und geht auch ohne Verbindung.
- Die Nachrichten verschwinden auch, wenn die Zeit abgelaufen ist, wenn du eine andere UIA auswählst oder wenn sich Definition, Konfiguration oder Freigabe der UIA ändern. Deine Wahl bleibt dabei eingeschaltet.
- Verliert das Gerät das Leserecht oder den Zugang, wird alles gelöscht. Das gilt auch, wenn sich die Anmeldung, der Schlüssel oder der gespeicherte Hostschlüssel ändert, und bei `forget`.
- Eine Datei, die sich nicht lesen lässt, wird gelöscht und nie angezeigt.
- Lässt sich die Kopie nicht löschen, sagt der Befehl das.

**In der App und auf der Webseite**

Die App hat einen eigenen Schalter und dieselben Grenzen. Dort bleibt die Kopie je UIA erhalten, auch wenn du eine andere UIA auswählst. Sie wird gelöscht, wenn du sie ausschaltest, ein anderes Serverprofil wählst, den Zugang verlierst oder die App zurücksetzt.

Die Webseite hat eine eigene Kopie mit denselben Grenzen. Sie liegt auf dem Rechner, auf dem die Webseite läuft, und nicht im Browser. Du siehst sie nur in einer Anmeldung, die diese UIA schon bestätigt hat, und nur solange der Server nicht erreichbar ist. Sie zeigt den Namen, den Zeitpunkt der letzten Bestätigung und die Nachrichten, nur zum Lesen. Beim Abmelden oder wenn das Recht wegfällt, wird sie gelöscht. Wird die Liste der UIAs neu geladen, verschwinden die Nachrichten, und deine Wahl bleibt.

## Vorschläge unter einer Nachricht

Nennst du in einer Nachricht eine Änderung, kann unter der Antwort ein Vorschlag erscheinen. Das geht für Notizen, Checklisten, Erinnerungen, Recherchen, spätere Überlegungen, regelmäßige Überblicke, Themenrecherchen, Beobachtungen, Pläne, Aufträge, Korrekturen im Gedächtnis, das Beenden eines Eintrags, die Persönlichkeit und Lernwünsche. Ein Vorschlag bewirkt nichts, bis du ihn bestätigst.

Auf einem anderen Server lassen sich der Server selbst (nicht erreichbar, wieder erreichbar) sowie ein Gespräch oder ein Auftrag des Assistenten beobachten. Projekt und Ziel werden dort nicht angeboten. Eine abgelehnte Beobachtung nennt ihren Grund. Solange der andere Server gefragt wird, wird dieselbe Anfrage wiederholt.

Feste Formulierungen erkennt der Server ohne Werkzeug. Für frei formulierte Wünsche muss die Werkzeugklasse für Vorschläge an sein, siehe [Werkzeuge im Gespräch](#werkzeuge-im-gespräch).

Vorschläge gibt es im Hauptgespräch und in benannten Gesprächen. Jedes Gespräch zeigt nur seine eigenen. In einem Projekt mit eigenem Gedächtnis gibt es keine. Zum Ansehen braucht das Gerät das Recht, das Gespräch zu lesen, zum Entscheiden auch das Recht zu senden. Ausgeführt wird ein Vorschlag nur, wenn das Gerät auch das Recht für die jeweilige Funktion hat. Sonst nennt der Vorschlag den Grund.

Die Befehle gelten immer für das Hauptgespräch. Vorschläge eines benannten Gesprächs siehst du in der Vollbildansicht, in der App und auf der Webseite. Alle Befehle stehen nach `harw uia chat --host ALIAS --instance UIA`:

```text
proposals list
proposals show --id ID
proposals confirm --id ID --expected REVISION --review TOKEN
proposals dismiss --id ID --expected REVISION --review TOKEN
proposals withdraw --id ID --expected REVISION --review TOKEN
proposals status --request REQUEST
```

1. `show` zeigt die genaue Wirkung und die möglichen nächsten Befehle. Mit `--json` steht `REVISION` in `data.proposal.revision` und `TOKEN` in `data.review`.
2. `confirm`, `dismiss` und `withdraw` zeigen zuerst nur eine Vorschau.
3. Zum Ausführen wiederholst du denselben Befehl mit `--confirm`, `--until` und `--request`. Alle drei Werte sind nötig. Die Textausgabe zeigt den vollständigen Befehl. Mit `--json` stehen sie in `data.confirm`, `data.until` und `data.request_id`. Die Vorschau gilt 90 Sekunden.

`withdraw` nimmt einen bestätigten Vorschlag zurück, solange er noch nicht begonnen hat. Eine Entscheidung wird nur einmal gesendet. Fehlt die Antwort, liest `status`, was daraus wurde, und sendet nichts.

Überlegungen, Überblicke und Themenrecherchen beendet ein Vorschlag nur, wenn dieses Gerät sie angelegt hat und sie gerade nicht laufen. Auf dem Gateway angelegte, laufende oder noch nicht zugestellte beendest du dort mit `harw uia notebook ... cancel`. Was eine Themenrecherche liest und wie du sie auf dem Gateway anlegst, steht in der [Befehlsübersicht](../cli.md#research-a-topic-from-several-sources).

Möchtest du einen Vorschlag ändern, schreibe es im Chat neu und verwirf den alten. Ist noch eine Frage offen, antworte mit einer neuen Nachricht. Ein offener Vorschlag verschwindet nach höchstens 30 Tagen ohne Hinweis.

## Werkzeuge im Gespräch

Werkzeuge sind in Klassen eingeteilt. Am Anfang sind alle Klassen aus. Du schaltest sie auf einem Owner-Gerät einzeln und nach einer Vorschau ein. Den Schalter findest du unter „Limits und Modelle“ in der Zugriffsübersicht (F4), in der App und auf der Webseite. Einen Befehl unter `harw uia chat` gibt es dafür nicht.

Eine Klasse bleibt an, bis du sie ausschaltest. Sie ersetzt kein Recht des Geräts. Beides wird bei jeder Nutzung neu geprüft. Die Liste zeigt nur Klassen, die Server und Client kennen.

| Klasse | Was die UIA damit kann |
|---|---|
| Eigene Arbeit | Ihre eigenen Aufträge und Termine lesen. |
| Sitzungen | Deine anderen Chats lesen, soweit die Sitzungsrechte des Geräts reichen. Eine Anweisung oder einen Stopp vorbereiten, wenn der Server das anbietet. Dafür braucht das Gerät ein eigenes Recht, und du wählst die Chats einzeln aus. Eine Freigabeanfrage beantwortet sie nie. |
| Webseiten | Eine genau genannte öffentliche HTTPS-Seite lesen und im Web suchen. Deine Netzwerkregeln, deine Liste erlaubter Webseiten und dein Tageslimit gelten. Die Suchwörter gehen an den einen Suchdienst, der auf dem Server unter `[web.search]` eingerichtet ist, siehe [Websuche](research-web.md#websearch). Ohne ihn gibt es keine Suche. |
| Hintergrundarbeit | Einen Auftrag starten, um den du in deiner Nachricht bittest. Das geht nur in Projekten, die für dieses Gerät freigegeben sind. |
| Vorschläge | Einen Vorschlag notieren, siehe [Vorschläge unter einer Nachricht](#vorschläge-unter-einer-nachricht). |
| Dateien auf Hosts | Freigegebene Dateien lesen. Änderungen und Kopien vorbereiten. |
| Befehle auf Hosts | Fest hinterlegte, freigegebene Befehle vorbereiten. Eine freie Befehlszeile gibt es nicht. |

Eine andere UIA fragen und die lesende Diagnose sind keine Klassen. Sie haben eigene Erlaubnisse: `harw uia team ... request allow` ([Befehlsübersicht](../cli.md#let-one-assistant-ask-another)) und `harw uia notebook ... diagnose requester allow` ([Diagnose](personal-uia-diagnosis.md#die-uia-selbst-nachsehen-lassen)).

**Vorbereitete Aktionen bestätigen**

Anweisungen und Stopps für andere Chats sowie jede Änderung und jeder Befehl auf einem Host werden nur vorbereitet. Der Server zeigt über der Antwort die vollständige Vorschau und einen Code. Es passiert nichts, bis du auf demselben Gerät und im selben Gespräch mit einer neuen Nachricht antwortest, die genau aus `ok` und diesem Code besteht. In einem anderen Gespräch gilt der Code nicht. Schreibst du im selben Gespräch etwas anderes, verfällt die vorbereitete Aktion. Nur die zuletzt vorbereitete Aktion zählt, auch wenn die neue aus einem anderen Gespräch kommt. Der Code gilt höchstens 10 Minuten. Ist der Ausgang einer Aktion unbekannt, wird sie nicht noch einmal gestartet.

**Was in derselben Antwort nicht mehr geht**

- Hat die UIA Sitzungen, eigene Arbeit oder Hosts gelesen, kann sie keine andere UIA fragen, keine Webseite lesen, keine Arbeit starten und keinen Vorschlag notieren.
- Hat sie eine Webseite gelesen, kann sie keine andere UIA fragen, keine Arbeit starten, keinen Vorschlag notieren und keine Aktion vorbereiten.

Schreibe dafür eine neue Nachricht. Welche Arten von Werkzeugen eine Antwort benutzt hat, zeigt der [Verlauf](#verlauf-und-versand-im-terminal).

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

## Lokale Dokumententwürfe

Strg+A öffnet im schreibbaren Gespräch die lokale Dateiauswahl. Mit den Pfeiltasten links und rechts zwischen Datei, Bild und Text wechseln. Den lokalen Pfad eingeben, mit Eingabe an den bisherigen Entwurf anhängen und anschließend den vollständigen Entwurf prüfen. Strg+U leert die Pfadeingabe. Escape schließt die Auswahl. Der Pfad bleibt in dieser Eingabe. Verknüpfungen, Geräte und während des Lesens geänderte Dateien werden abgelehnt.

Die Voreinstellung Datei übernimmt nur Größe und SHA-256-Prüfsumme. Bild prüft zusätzlich die Kennung von PNG oder JPEG. Beide Varianten sind auf 8 MiB beschränkt. Die Assistenz sieht nach dem Versand den Verweis und hat dadurch keinen Zugriff auf die Datei. Text übernimmt ausdrücklich bis zu 2.048 UTF-8-Bytes als wörtliches Zitat. Bei größeren Texten einen kürzeren Auszug wählen oder nur den Verweis senden. Der gesamte Entwurf muss in eine Nachricht passen. Mit Eingabe öffnet sich die abschließende Vorschau. Erst `Y` nach Prüfung bis zum Textende verwendet den normalen Versand mit aktuellem Verlaufsbeleg.

Die CLI erzeugt die Vorschau lokal aus einer Pipe oder der Standardeingabe einer regulären Datei. Es gibt keinen Dateipfad als Programmargument und keinen automatischen Versand.

```sh
printf '%s' 'Auszug zur Diskussion' | harw --json uia chat --host ALIAS draft --kind text
harw --json uia chat --host ALIAS draft --kind image < bild.png
harw --json uia chat --host ALIAS draft --kind file < dokument.pdf
```

`draft` zeigt die spätere Nachricht in der JSON-Ausgabe im Feld `draft`. Die Textausgabe zeigt Zeilenumbrüche und andere Steuerzeichen als sichtbare Zeichenfolgen. Nach der Prüfung den gewünschten Text auf dem üblichen Weg mit einem frischen `history`-Beleg senden. Bei der Dateiumleitung löst die Shell den Pfad auf. Im Terminal nur eine selbst ausgewählte, vertrauenswürdige Quelle verwenden.

## Aus einer Nachricht eine Notiz erstellen

Bei leerem Eingabefeld mit Strg+S eine vollständige Nachricht der angezeigten Seite wählen. Das Notizbuch benötigt die Freigabe `edit`. Die Vorschau zeigt den genauen Notiztext und die aus dieser Nachricht abgeleitete ID. Die Bestätigung prüft die Nachricht, die Gerätefreigabe und das Notizbuch erneut. Sie legt ausschließlich eine neue Notiz an. Vorhandene Notizen und frühere Fassungen werden nicht überschrieben. Eine gekürzte Nachricht oder ein einzeln geladener Teil ist ungeeignet.

```sh
harw --json uia chat --host ALIAS --instance UIA history
harw --json uia chat --host ALIAS --instance UIA suggest-note --item ID --review PICK
harw --json uia chat --host ALIAS --instance UIA suggest-note --item ID --review PICK --confirm APPROVAL
```

`ID` und `PICK` stammen aus `data.messages[].id` und `data.messages[].note_review` derselben Zeile. `APPROVAL` steht in `data.confirmation` der Vorschau. Nach einem Verbindungsverlust zuerst den Notizstand über die angezeigte ID prüfen.

## Gesonderte Freigaben für persönliche Daten und Aktionen

F4 öffnet die Zugriffsübersicht. Jede Aktion prüft die Freigabe für diese Instanz und dieses Gerät gesondert. Für Lernvorschläge, Erinnerungen, Ziele und Pläne, Termine und Kontaktregeln werden ein aktives Owner-Gerät mit Zustimmungs- und Steuerungsrecht sowie die aktuellen Rechte `Discover`, `ReadConversation` und `SendMessage` benötigt. Der Owner prüft zusätzlich am Koordinator den jeweiligen Umfang. Alle folgenden Ansichten bleiben unabhängig von den Modellrechten.

| Ansicht | Lokale Freigabe am Koordinator | Erster Abruf nach `harw --json uia chat --host ALIAS --instance UIA` |
|---|---|---|
| Lernvorschläge | `uia persona … learning configure … --learning-mode propose --allow-remote-review` | `learning list` |
| Erinnerungen | `uia memory … spaces clients share --spaces NAME [--expires-at TIME]` mit einzeln gewählten Rechten | `memory overview` |
| Ziele und Pläne | `uia notebook … planning --access read` oder `edit` mit `--goal` bzw. `--plan`. Für neue Pläne aus bestätigten Vorschlägen und für einen eigenen Zielentwurf des Geräts zusätzlich `--new-plans` zu `--plan --access edit`. Eine frühere Freigabe mit `--new-plans` galt nur für Pläne und muss dafür neu bestätigt werden | `planning inspect` |
| Terminverwaltung | `uia notebook … scheduling --access on` und Lese- oder Schreibfreigabe des Notizbuchs | `scheduling inspect` |
| Erinnerungen und Seitenprüfungen mit Zeitplan | nach `scheduling --access on` zusätzlich `uia notebook … scheduling --enrollment automation-reminders --access on` oder `--enrollment automation-research --access on` | `automation inspect` |
| Überlegungen, Überblicke und Themenrecherchen aus Vorschlägen | nach `scheduling --access on` zusätzlich `uia notebook … scheduling --enrollment automation-thinking --access on`, für eine Themenrecherche auch `--enrollment automation-research --access on` | `proposals list` |
| Kontaktregeln | `uia outreach … share --access read`, `restrict` oder `manage`, gegebenenfalls `--allow-watch` | `outreach inspect` oder `contact` |

Die Auslassung steht für `--device DEVICE --instance UIA` und gegebenenfalls die in der lokalen Hilfe benannten Felder. Nach einer Änderung der Freigabe die Ansicht neu öffnen. Prüfwerte gelten höchstens 90 Sekunden und enden spätestens mit der Freigabe. Bei unbekannter Zustellung den Stand erneut abfragen. Die Oberfläche wiederholt keine Änderung selbstständig.

### Lernvorschläge

Strg+L zeigt nur aktuell zulässige [Vorschläge und Korrekturen](../design/personal-uia-learning.md). Eine Zeile mit `learning approve --review TOKEN` übernehmen oder mit `learning reject --review TOKEN` ablehnen. Der einmalige Wert steht in `data.result.rows[].review`. Nur die jeweiligen Feld-, Geltungsbereichs- und Wertangaben werden zur Prüfung übertragen. Private Quellen, Arbeitsauswertungen und Modellaufrufe gehören nicht zu dieser Freigabe.

In der Zugriffsübersicht (F4) und in der Verwaltung der Webseite zeigt „Was die UIA gelernt hat“ das Gelernte. Nimmst du dort ein Gespräch vom Lernen aus, löscht das wartende Lernnachrichten und die gespeicherte Zusammenfassung. Die Nachrichten selbst und alles bereits Gelernte bleiben. Einen gelernten Wert korrigieren kannst du nur im Hauptgespräch, nicht in einem benannten Gespräch. „Identität und Persönlichkeit“ zeigt die Beschreibung der UIA. Ändern kannst du sie dort erst, wenn du es diesem Gerät auf dem Gateway mit `harw uia persona --device DEVICE --instance UIA remote-edit --access edit` erlaubt hast.

### Persönliche Erinnerungen

Strg+R zeigt die erlaubten Quellen und die aktuelle Auswahl. `memory search` liefert Metadaten. `--filter-stdin` liest einen Suchbegriff mit höchstens 256 UTF-8-Bytes. Bei Folgeseiten die bisherige Suche mit `--offset` und `--review` aus `data.result.next_offset` und `data.next_review` wiederholen. Die Zugriffsrechte stehen einzeln in `data.access`. Bei `data.partial = true` sind einzelne freigegebene Quellen vorübergehend nicht erreichbar. Eine leere Teilliste erlaubt dann keine Aussage über die fehlenden Quellen. Projektfakten müssen lokal einzeln mit `--project-records projekt:fakt --view` freigegeben werden und bleiben schreibgeschützt.

| Befehl nach `memory` | Prüfwert |
|---|---|
| `get --space SPACE --fact KEY` | `get_review` der passenden Zeile in `data.targets` |
| `save --space SPACE --fact KEY --revision 0` | `create_review` des aktuellen Schreibziels |
| `save` oder `forget` mit `--space SPACE --fact KEY --revision N` | `record_review` und aktuelle Inhaltsrevision |
| `select --read SPACE --write SPACE --revision N` | `data.select_review` und Auswahlrevision |
| `revoke --space SPACE --fact KEY --right read --revision N` | `read_review` und `read_revision` dieser Berechtigung |

Den jeweiligen Prüfwert mit `--review` angeben. `save` liest bis zu 3.072 UTF-8-Bytes von stdin. `select` ersetzt die gesamte Auswahl. Mehrere `--read` sind möglich. Ohne Quellen wird die Auswahl geleert. Bei `revoke` gelten für `inference` und `outreach` jeweils der zugehörige Prüfwert und die eigene Revisionsnummer. Zur Bestätigung der angezeigten Änderung exakt dieselben Eingaben mit `--confirm` aus `data.confirmation` wiederholen.

### Ziele, Pläne, Termine und Kontakte

Nach `inspect` die Aktion mit der angegebenen Revision und `--review` aus der zugehörigen Zeile in `data.targets` zur Vorschau aufrufen. Für neue Erinnerungen gilt `data.create_review`, für die gerätebezogene Anzeige, Pause und Stopp der Kontaktaufnahme `data.policy_review`. Die Bestätigung benötigt denselben Befehl, dieselben Daten einschließlich stdin und drei Werte aus der Vorschau. `--review` erhält `data.apply_review`, `--confirm` erhält `data.result.review` und `--until` erhält `data.result.review_until`. Bei mehreren Seiten die nächste mit `inspect --offset N --review TOKEN` aus `data.result.next_offset` und `data.next_review` öffnen.

* Strg+P öffnet Ziele und Pläne. `planning edit-goal` und `edit-task` lesen eine einzelne Zeile von stdin mit höchstens 512 UTF-8-Bytes. `block-goal` und `block-task` markieren einen Eintrag als blockiert. Jeweils `--id ALIAS --revision N` angeben. Für Aufgaben gilt die Planrevision. Eine Statusänderung startet oder stoppt keinen laufenden Auftrag.
* Einen eigenen Zielentwurf zeigt in der Ansicht von Strg+P der Eintrag „Eigener Zielentwurf“, auf der Webseite „Zielentwurf“ in der Verwaltung und in der CLI `planning inspect-draft`. `planning create-goal --expected N` legt ihn an, mit `N` aus `data.result.create_expected` und dem Prüfwert aus `data.create_review`. `planning edit-goal-details --id ALIAS --revision N` ändert Text, Priorität, Fälligkeit, Erfolgskriterien und Abhängigkeiten, `planning activate-goal --id ALIAS --revision N` macht ihn nach einer Vorschau beider Ziele zum aktuellen Ziel. Die Werte und der Prüfwert stehen in `data.targets`. Gibt es ein aktuelles Ziel, gehören zu `activate-goal` noch `--replaces ALIAS --replaced-revision N` aus `data.result.current`. `create-goal` und `edit-goal-details` lesen ein Formular von stdin, je Zeile ein Teil: `text:`, `priority: low|normal|high|none`, `due: ZEIT|none` und je Eintrag `criterion:` und `goal:`. `priority` und `due` sind immer Pflicht. `none` entfernt einen Wert. Ohne eine Zeile `text`, `criterion` oder `goal` bleibt dieser Teil unverändert. In der Vollbildansicht muss das Formular innerhalb der 90 Sekunden der Ansicht fertig sein. `not_offered` in `data.state` bedeutet, dass der Server eine neuere harw-Version braucht, nicht dass es keinen Entwurf gibt. Bei unbekanntem Ergebnis nichts wiederholen, sondern den Stand mit `planning inspect-draft` neu lesen. Ein Ziel, eine Fälligkeit oder eine Abhängigkeit startet, sperrt und beendet nichts. In der Android-App zeigt „Eigener Zielentwurf“ den Entwurf dieses Geräts. Er lässt sich dort anlegen, bearbeiten und in einem zweiten bestätigten Schritt zum aktuellen Ziel machen. Nichts davon startet Arbeit.
* Priorität, Fälligkeit und Abhängigkeiten eines Ziels setzt du lokal mit `/goal constraint priority low|normal|high`, `/goal constraint due ZEIT` (RFC 3339) und `/goal constraint goal ZIEL-ID`. `none` als Wert entfernt sie. Keine dieser Angaben startet, blockiert oder beendet etwas.
* Strg+B öffnet die Terminverwaltung. Zum Erstellen zuerst mit Strg+N eine eigene aktive, ungeschützte Textnotiz mit höchstens 4.096 UTF-8-Bytes wählen. In der Terminansicht die neue Termin-ID, Zeitzone, Fälligkeit und Ablauf mit Leerzeichen getrennt eingeben. Die CLI verwendet `scheduling remind --id ID --note NOTE --note-revision N --time-zone UTC --due-at TIME --expires-at TIME`. Beide Zeitangaben benötigen einen UTC-Versatz. Vor der Bestätigung den gesamten Erinnerungstext prüfen. `pause`, `cancel` und `snooze --due-at TIME` verwenden die aktuelle Termin-ID und Revision. Nur einmalige Erinnerungen lassen sich auf einen späteren Zeitpunkt vor Ablauf verschieben. In Bearbeitung befindliche Termine bleiben gesperrt.
* `automation inspect` zeigt Erinnerungen und Seitenprüfungen sowie die beiden Rechte dieses Geräts dafür. `automation remind` legt eine einmalige oder wiederkehrende Erinnerung aus einer eigenen Notiz an, `automation research` die wiederkehrende Prüfung einer öffentlichen HTTPS-Seite auf einen Suchbegriff. `automation edit` ändert nur die angegebenen Teile, `automation resume` setzt einen pausierten oder mit `--expires-at` einen abgelaufenen Termin fort. Den Zeitplan geben `--time-zone Europe/Berlin` und `--timing` an, zum Beispiel `--timing "mon,fri 08:00 x10 2027-03-01T00:00:00Z"`. Bei einer Kalenderregel braucht die Bestätigung zusätzlich `--starts-at` aus der Vorschau. Alle Formen stehen in der [Befehlsübersicht](../cli.md#use-a-personal-instance-from-an-enrolled-client).
* Strg+O zeigt Kontaktregeln und aktuelle Ruhezeiten. `outreach quiet-hours --id ID --from 21:00 --to 07:00` darf die bisherige Ruhezeit nur erweitern. `withdraw --id ID` zieht eine einzelne Kontaktmöglichkeit zurück. `pause --pause-until TIME` erlaubt bis zu 24 Stunden Pause. `stop` beendet Initiativen bis zur erneuten lokalen Einwilligung oder bis ein Gerät mit der Freigabe `manage` sie über `contact` nach Vorschau wieder einschaltet. `watch --enabled true` oder `false` steuert bei eigener Freigabe die Anzeige ungelesener Nachrichten auf diesem Gerät im Vordergrund. Die Anzeige löst keine Systembenachrichtigung aus und markiert keine Nachricht als gelesen. Alle Änderungen verwenden `--revision N` aus `data.policy_revision`.
* Themen, zu denen sich der Assistent von selbst melden darf, und den täglichen Rückblick verwaltest du in den Kontaktregeln der Vollbildansicht, der App und der Webseite oder mit `contact --topics --review TOKEN`. Einschalten darf sie nur ein Gerät mit der Freigabe `manage`. Auf dem Gateway geht es auch mit `harw uia outreach`. Einzelheiten stehen in der [Befehlsübersicht](../cli.md#look-back-once-a-day).

### Endpunktstatus

Strg+G oder `endpoints` öffnet eine gesondert authentifizierte Operatoransicht. `endpoints --review TOKEN` mit dem Wert aus `data.endpoints[].review` liest den erlaubten Status des ausgewählten Endpunkts. Die Ansicht zeigt die Zeit seit dem letzten Ereignis sowie die Anzahl laufender Aufzeichnungen und Abonnements. Sie startet keine Aufzeichnung und übermittelt keine Diagnosedaten an das Gesprächsmodell.
