# Gesprächseröffnungen der persönlichen UIA

Die Funktion ist anfangs ausgeschaltet. Eine Freigabe erlaubt dem aktuell ausgewählten Modell, zu einem einzelnen, unbedenklichen und selbst verfassten Eintrag eine kurze persönliche Frage zu erwägen. Das Modell darf schweigen. Die Freigabe erlaubt weder Recherche noch Werkzeuge, Aufträge, Überwachung oder Nachrichten an andere Personen.

## Freigabe

Voraussetzungen sind ein lokal betriebenes, aktives Gateway mit montierter Instanz, ein eigenes registriertes Owner-Gerät mit Lese- und Senderecht und ein festgelegter Modellweg. Die im aktiven Profil installierte Persona muss für diesen Modellweg und die Leserschaft des Chats freigegeben sein. Die Einstellung `initiative = "reactive"` schließt eine Gesprächseröffnung aus.

In `harw uia memory --device "$DEVICE" --instance "$INSTANCE" spaces` den gehosteten Speicher mit `select --read` auswählen. Ein selbst verfasster Fakt braucht zwei eigenständige Freigaben für genau diesen Speicher und diesen Fakt. Für beide zuerst die Vorschau lesen und dieselbe Änderung mit derselben Änderungs-ID und dem jeweiligen Bestätigungscode wiederholen. Die Freigabe für die Persona wird über `harw uia persona` verwaltet.

```sh
harw uia memory --device "$DEVICE" --instance "$INSTANCE" spaces grant \
  --mutation-id sketch-read --right read --space ideas --fact sketch
harw uia memory --device "$DEVICE" --instance "$INSTANCE" spaces grant \
  --mutation-id sketch-background --right outreach --space ideas --fact sketch \
  --allow-background --allow-canonical-readership
```

Beide Freigaben gelten bis zum Ende der aktuellen Gerätefreigabe. `--expires-at` ist optional und legt ein früheres Ende fest.

Die separate Kontaktregel wird mit derselben Geräte- und Instanzbindung angelegt. Ohne `--expires-at` gilt sie bis zum Widerruf, längstens bis die Gerätefreigabe oder die erste benötigte Quellfreigabe endet. Mit `--expires-at` lässt sich ein früheres Ende festlegen. Ein Zeitpunkt nach dieser Grenze wird abgelehnt. Für einen Kontakt ohne Enddatum müssen auch die Freigaben `read` und `outreach` des Fakts und die einzelne Persona-Freigabe für `converse` ohne `--expires-at` erteilt sein. Die dauerhafte Persona-Freigabe für alle Nachrichten ersetzt die einzelne nicht. Eine bestehende Regel mit Datum behält ihr Datum. Der Beispielname `sketch` steht für ein selbst geprüftes, unverfängliches Thema. Persönliche Informationen über Dritte, vertrauliche Arbeitsdaten und sensible Themen gehören hier nicht hinein.

```sh
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" enable \
  --space ideas --fact sketch --time-zone Europe/Berlin \
  --quiet-from 22:00 --quiet-until 08:00 \
  --low-risk --allow-canonical-readership
```

Die Vorschau enthält das Gerät, den Empfängerkreis, das Modell, die Quellrevision, den Anlass und die Gültigkeit. Erst das Wiederholen des Befehls mit `--confirm "$CONFIRMATION"` aktiviert die Regel. Mit `--not-before` kann der früheste Zeitpunkt verschoben werden. Die lokale Ruhezeit gilt auch in der doppelten Stunde bei der Zeitumstellung. Ein verpasster Anlass verfällt ohne Nachholnachricht.

## Steuerung und Zustellung

Alle folgenden Aktionen stehen nach `harw uia outreach --device "$DEVICE" --instance "$INSTANCE"`.

| Aktion | Wirkung |
| --- | --- |
| `mode` | Kontaktart, eigene Recherche, Abstand, Wochenlimit und dauerhafte Ruhezeiten anzeigen |
| `mode off`, `mode follow-ups` oder `mode personal` | Kein Kontakt ohne Anfrage, nur einzeln freigegebene Anlässe oder zusätzlich Anlässe, die die UIA unter den erlaubten Themen selbst wählt |
| `mode --research on` oder `off` | Erlauben oder verbieten, Ergebnisse eigener Recherche ohne Anfrage zu teilen. Passt eine geänderte Quelle zu einem erlaubten Thema, meldet die UIA sie im Chat mit Quelle, Adresse und Abrufzeit. Ohne diese Erlaubnis bleibt das Ergebnis in der Inbox |
| `mode --allow-kind suggestion,connection` oder `--stop-kind suggestion` | Einzelne Anlässe erlauben oder abschalten: `topic-question`, `follow-up`, `connection`, `suggestion` und `reflection-summary`. Am Anfang ist nur `topic-question` erlaubt |
| `mode --interval-hours 48 --weekly-limit 2` | Mindestabstand von 24 bis 720 Stunden und Wochenlimit von 1 bis 7 festlegen |
| `mode --time-zone Europe/Berlin --quiet-from 22:00 --quiet-until 08:00` | Dauerhafte Ruhezeiten festlegen. Alle drei Angaben gehören zusammen |
| `allow --space ideas --fact sketch --low-risk --allow-canonical-readership` | Ein Thema für `mode personal` erlauben. Der Befehl startet keinen Kontakt und braucht dieselben Quellfreigaben wie `enable` |
| `disallow --space ideas --fact sketch` | Diese Erlaubnis entziehen und daraus entstandene offene Anlässe zurückziehen. Eine einzelne Freigabe desselben Themens bleibt |
| `reflection`, `reflection on [--at HH:MM] [--time-zone ZONE] [--with-topics]` und `reflection off` | Täglicher Rückblick. Am Anfang aus. `on` zeigt eine Vorschau und braucht `--confirm`, `off` wirkt sofort |
| `status` | Freigabestatus, Pause, offene Anlässe und jüngste Ergebnisse ohne Nachrichtentext |
| `pause --until "$RESUME"` | Noch nicht begonnene Anlässe zurückstellen und einen laufenden Entwurf verwerfen |
| `mute --space ideas --fact sketch` | Das Thema für die Instanz sperren und offene Anlässe verwerfen |
| `unmute --space ideas --fact sketch` | Die Sperre aufheben. Verworfene Anlässe bleiben beendet |
| `withdraw --occurrence "$ID"` | Einen noch offenen Anlass zurückziehen |
| `off` | Optionale Gespräche abschalten, wartende Nachrichten zurückziehen sowie `personal` und eigene Recherche ausschalten. Ein späteres `enable` schaltet nur einzeln freigegebene Anlässe wieder ein. Bestellte Erinnerungen laufen weiter |
| `inbox --kind openings` | Die im persönlichen Chat veröffentlichten Fragen abrufen |
| `inbox --kind reminders` | Getrennt bestellte Erinnerungen auf dem berechtigten Gerät abrufen, einschließlich gespeicherter Recherche- und Einrichtungsergebnisse |
| `ack --kind openings --event "$EVENT" --read` | Den Empfang auf diesem Gerät und das Lesen für den Nutzer bestätigen |
| `why --event "$EVENT"` | Anlass und Revisionen anzeigen. Der Themenname erfordert weiter die ursprüngliche Berechtigung |

Bei `mode` gilt weniger Kontakt sofort. Mehr Kontakt zeigt zuerst eine Vorschau und gilt erst nach demselben Befehl mit `--confirm "$CONFIRMATION"`. `personal` und eigene Recherche erfordern dauerhafte Ruhezeiten. Eigene Recherche setzt außerdem eingeschalteten Kontakt voraus. `allow` zeigt immer zuerst eine Vorschau.

Im lokalen Chat zeigt `/proactive show` die Kontaktregel der Assistenz, die in diesem Profil betrieben wird. `/proactive set REVISION POLICY-JSON` ersetzt sie auf Grundlage der gezeigten Revision, `/proactive off` schaltet den Kontakt ab. Themen erscheinen nur als Prüfsumme. Neue Themen lassen sich hier nicht erlauben. Erlaubt die Änderung mehr Kontakt, wird zunächst nichts gespeichert. Die Vorschau nennt dann den Befehl mit `--confirm`.

Die Zustellung erfolgt beim Abruf. Das Gateway versendet keine Push-Nachricht. Der persönliche Chat enthält genau einen normalen Assistentenbeitrag mit stabiler ID. Berechtigte Geräte sehen denselben Beitrag. Im Terminal ist die Initiative der UIA gekennzeichnet. Die Inbox kann mit `--after "$CURSOR" --limit 8` fortgesetzt werden. Für die Inbox sind Lese- und Senderecht nötig. Bereits an das Modell übermittelte Daten lassen sich durch eine Pause oder Sperre nicht zurückholen. Bereits veröffentlichte Chatbeiträge und schon abgerufene Kopien bleiben bestehen. Erinnerungen folgen den eigenen Regeln der Werkbank und funktionieren auch bei ausgeschaltetem Kontakt.

## Fernsteuerung und Beobachtung

Die Freigabe gilt für ein einzelnes registriertes Owner-Gerät mit Freigabe- und Steuerungsrecht. Das Gerät braucht bereits die Rechte zum Finden, Lesen und Senden an der gewählten Instanz. Standardmäßig gibt es keine Fernsteuerung. Die folgenden Befehle laufen lokal auf dem Koordinator. Für jede Änderung die Vorschau prüfen und den gewählten Befehl mit `--confirm "$CONFIRMATION"` bestätigen.

```sh
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --access read
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --access restrict --allow-watch
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --access manage
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --access off
```

`read` gibt den Schalter, die Pause, die Ruhezeiten, Zeitzonen und Ablaufzeiten offener Anlässe frei. Dazu kommen Kontaktart, eigene Recherche, Mindestabstand, Limits, dauerhafte Ruhezeiten sowie Anzahl und Stummschaltung der Themen, jeweils ohne Themennamen. Die Fernansicht zeigt einen Ablauf höchstens 24 Stunden im Voraus, auch bei einer Regel ohne Enddatum. Die gespeicherte Regel bleibt davon unberührt. Jedes Gerät sieht eigene zufällig abgeleitete Kennungen. Thema, Gedächtnisquelle und Nachrichteninhalt bleiben außerhalb der Ansicht. `restrict` erlaubt zusätzlich, eine vorhandene Ruhezeit zu verlängern, einen Anlass zurückzuziehen, bis zu 24 Stunden zu pausieren, den Kontakt zu verringern oder Gespräche abzuschalten. Eine Zeitänderung während eines Entwurfs verwirft dessen Ergebnis.

`manage` umfasst `restrict` und erlaubt dem Gerät zusätzlich, die Kontaktart anzuheben, eigene Recherche einzuschalten und den Mindestabstand zu verkürzen. Jede solche Änderung braucht auf dem Gerät eine eigene Vorschau, die höchstens 90 Sekunden gilt. Die Freigabe setzt dauerhafte Ruhezeiten voraus. Neue Themen und Quellen erlaubt nur der lokale Owner. Freigaben aus der Zeit vor dieser Version zeigen keine Kontaktregeln und müssen dafür neu erteilt werden.

Mit `--allow-watch` kann das Gerät im Vordergrund die Zahl ungelesener Beiträge des ausgewählten persönlichen Chats einblenden. Die Anzeige benötigt eine aktuelle Freigabe und einen separaten berechtigten Abruf des Posteingangs derselben Instanz. Die Wahl gilt nur auf diesem Gerät und lässt sich wieder ausschalten. Sie setzt keine Lesemarkierung und startet weder einen Hintergrunddienst noch einen Modellaufruf. Eine neue Gerätefreigabe setzt die Wahl zurück.

Auf dem Client zeigt `harw uia chat --host "$HOST" --instance "$INSTANCE" outreach inspect` den Stand. Eine Änderung benötigt die aktuelle Revision, eine Vorschau und eine ausdrückliche Bestätigung innerhalb von höchstens 90 Sekunden. Nach einem Konflikt, Verbindungsabbruch oder abgelaufenen Bestätigungscode zuerst den aktuellen Stand erneut abrufen. Eine Kontaktfreigabe bis zum Widerruf übersteht einen Neustart des Gateways. Eine Freigabe mit Enddatum und eine vor dieser Version gespeicherte enden mit dem nächsten Neustart. Ein geändertes Gerät, eine andere Assistenz, eine geänderte Konfiguration oder eine neue Geräteberechtigung beenden die Freigabe immer. `share --access off` entzieht die Fernsteuerung. Der eigenständige Befehl `off` schaltet die Gespräche ab.

Die Kontaktregeln selbst zeigt und ändert `contact`. Jeder Aufruf ändert höchstens eine Einstellung. `$REVIEW` stammt aus `data.review` der letzten Anzeige.

```sh
harw --json uia chat --host "$HOST" --instance "$INSTANCE" contact
harw --json uia chat --host "$HOST" --instance "$INSTANCE" contact --contact-mode off --review "$REVIEW"
harw --json uia chat --host "$HOST" --instance "$INSTANCE" contact --research on --review "$REVIEW"
harw --json uia chat --host "$HOST" --instance "$INSTANCE" contact --interval-hours 72 --review "$REVIEW"
harw --json uia chat --host "$HOST" --instance "$INSTANCE" contact --after "$CURSOR" --review "$REVIEW"
```

`--contact-mode` nimmt `off`, `follow-ups` oder `personal`. Weniger Kontakt gilt sofort. Für mehr Kontakt liefert der erste Aufruf nur eine Vorschau. Zum Bestätigen dieselbe Änderung mit dem neuen Wert aus `data.review` wiederholen. `--after` lädt weitere Themen mit dem Wert aus `data.view.next`.

## Hinweise auf allen eigenen Geräten

Die Hinweisliste enthält bestellte Erinnerungen, Rechercheergebnisse, Ergebnisse der Einrichtungsprüfung (unter der Art für Überwachung) und veröffentlichte Gesprächseröffnungen aller Geräte des Owners, die neuesten zuerst. Sie ist anfangs ausgeschaltet und von der Kontaktfreigabe (`share --access ...` ohne `--notices`) getrennt. Keine der beiden Freigaben schließt die andere ein.

Die Freigabe erfolgt je Owner-Gerät lokal auf dem Koordinator. Jeder Befehl zeigt zuerst eine Vorschau und wirkt erst mit `--confirm "$CONFIRMATION"`. Mit `--notices` wird `restrict` abgelehnt. Die Freigabe gilt bis zum Ende der aktuellen Gerätefreigabe. Eine neue Gerätefreigabe erfordert eine neue Freigabe der Hinweise.

```sh
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --notices --access read
harw uia outreach --device "$DEVICE" --instance "$INSTANCE" share --notices --access off
```

Auf dem Client zeigt der erste Befehl die neuesten Hinweise, mit `--unread` nur ungelesene. Der zweite lädt die nächste Seite und der dritte markiert genau einen Hinweis als gelesen.

```sh
harw uia chat --host "$HOST" --instance "$INSTANCE" notices [--unread]
harw uia chat --host "$HOST" --instance "$INSTANCE" notices --after "$NEXT" --review "$REVIEW"
harw uia chat --host "$HOST" --instance "$INSTANCE" notice-ack --id "$ID" --revision "$REVISION" --review "$REVIEW"
```

Die Lesemarkierung gilt für alle Geräte des Owners und verschiebt nicht den Lesestand des Chats. Ist das Gerät oder die Gerätefreigabe, die einen Hinweis geschrieben hat, nicht mehr berechtigt, erscheint er ohne Text und Quelle. Die Zahl ungelesener Hinweise kann unbekannt sein. Das ist nicht dasselbe wie null. Die Hinweise werden nur beim Abruf geladen. Dabei gibt es weder eine Push-Nachricht noch einen Modellaufruf.

## Grenzen und Wiederanlauf

Pro Instanz darf höchstens eine unbeantwortete Gesprächseröffnung bestehen. Erst eine echte Nachricht des Nutzers beendet diese Sperre. Ein Lesezeichen oder eine Empfangsbestätigung zählt nicht als Antwort. Ein neuer Chatbeitrag während der Modellanfrage verwirft den Entwurf. Die letzten fünf Minuten nach einer Aktivität bleiben frei. Das Modell erhält nur die aktuelle freigegebene Persona und den ausgewählten Fakt als Daten. Der vorherige Chatinhalt wird für diese Anfrage nicht übertragen.

Eine Faktrevision erhält genau eine Gelegenheit. Schon der Versuch verbraucht das Zeitbudget. Der voreingestellte Abstand beträgt 24 Stunden, die Obergrenze drei Versuche pro rollender Woche. Einstellbar sind `--interval-hours` von 24 bis 168 und `--weekly-limit` von 1 bis 7. Die Warteliste nimmt höchstens acht offene Anlässe auf. Die verschlüsselten lokalen Verzeichnisse für Kontakt und Erinnerungen sind unabhängig und auf jeweils 512 Einträge begrenzt. Ist ein Verzeichnis voll, werden neue Einträge abgelehnt. Alte Belege werden dabei nicht gelöscht.

Das Gateway speichert vor dem Modellaufruf den gestarteten Versuch und vor dem Schreiben die Prüfsumme des Entwurfs. Ein abgebrochener Modellaufruf wird nicht wiederholt. Nach einer unklaren Veröffentlichung sucht das Gateway im autorisierten Chat nach genau diesem Beitrag, bevor es den Beleg nachträgt. Fehlt bei der Wiederherstellung der ursprüngliche Versandnachweis, verhindert der vorhandene Chatbeitrag weiterhin eine Wiederholung. Der Posteingang ordnet ihn keiner späteren Freigabe zu.

Erforderliche Rechte, Persona, Modell und Quellrevision werden vor der Verarbeitung und vor der Veröffentlichung erneut geprüft. Bei einer geänderten Berechtigung darf die ursprüngliche Quelle nicht durch eine andere ersetzt werden.
