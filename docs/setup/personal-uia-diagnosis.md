# Einen Diagnosebefund im persönlichen Notizbuch prüfen

Diese optionale Funktion verbindet eine einzelne Diagnose des Owners mit einer ausdrücklich ausgewählten persönlichen UIA auf dem Linux-Koordinator. Der Owner verwendet die bestehende authentifizierte Onion-Diagnose. Die UIA erhält dabei keine Verbindungsdaten und keine Berechtigung als Endpunktbetrachter.

## Voraussetzungen

Das aktive Owner-Gerät benötigt `approve`, eine aktuelle Lese- und Sendefreigabe der Instanz sowie eine eigene Notizbuchfreigabe. Die Endpunktdiagnose braucht zusätzlich eine eigene Freigabe am Ziel. Die bestätigte Diagnoseidentität muss in Mandant, Gerät, Knoten, Schlüssel und Mitgliedschaftsrevision mit dem Owner übereinstimmen. Änderungen der Route, der aktuellen Laufzeit oder der Endpunktfreigabe machen die Vorschau ungültig.

```sh
harw diagnose --host ALIAS list
harw uia notebook --device DEVICE --instance UIA enable
```

Eine neue Notizbuchfreigabe nach Prüfung mit `--confirm TOKEN` bestätigen. Die aktuelle Diagnosekennung aus der Endpunktliste als `ENDPOINT` einsetzen. Der folgende Aufruf zeigt zunächst nur die Freigabevorschau.

```sh
harw uia notebook --device DEVICE --instance UIA diagnose inspect \
  --host ALIAS --endpoint ENDPOINT --expires-at RFC3339_TIME
```

Eine nahe absolute Frist innerhalb der Restlaufzeit beider Freigaben wählen. Den Umfang der einmaligen Abfrage, die gewünschte UIA und die Weitergabe an das lokale Diagnosefach prüfen. Den Befehl für genau diese Abfrage mit `--confirm TOKEN` aus `result.confirmation` wiederholen. Die Freigabe wird vor dem Abruf verbraucht. Ein Verbindungsverlust oder ein abgebrochener Aufruf löst keine Wiederholung aus.

## Umfang festlegen

| Option | An die UIA weitergegebene Beobachtung |
|---|---|
| Grundaufruf | Grobe Zeitspanne seit dem letzten Marker, sofern bekannt |
| `--session SESSION` | Zustand der am Server genau dafür freigegebenen Sitzung und grobe Zeitspanne |
| `--progress` | Letzter zurückgegebener Status einer Seite mit höchstens 24 Ereignissen, Cursor und Hinweise auf Lücken oder Verluste |
| `--on-alert` | Nur bei einem konkreten Signal der ausgewählten Sitzungs- oder Fortschrittsabfrage eine Einordnung liefern |
| `--retain` | Den minimierten Bericht befristet im verschlüsselten Diagnosefach dieser Gerätefreigabe ablegen |
| `--allow-lessons` | Zusammen mit `--retain` eine spätere ausdrückliche Bewertung und die Berücksichtigung einer vergleichbaren Bewertung erlauben |

`--session` und `--progress` schließen sich aus. `--on-alert` prüft einmalig das abgerufene Fenster. Diese Option überwacht nichts im Hintergrund. Dafür gibt es eine eigene Freigabe, siehe [unten](#bei-stillstand-bescheid-bekommen). Eine Wartezeit allein belegt keine Störung. Bei lückenhafter Abdeckung haben die fehlenden Beobachtungen Vorrang vor einer Ursachenvermutung. Der Client übernimmt keine Sitzungs-ID, Rohereignisse, Texte, Inhalte oder Zeitreihen in den Bericht. Er beginnt keine Erfassung, ruft kein Modell auf und kann weder eine Freigabe erteilen noch eine Sitzung ändern.

## Bericht prüfen, bewerten und entfernen

Für `show` und `lesson` dieselbe Quelle und dieselbe Auswahl wie bei der ursprünglichen Diagnose verwenden. Das Beispiel setzt eine Prüfung mit `--progress --retain --allow-lessons` voraus. `RECEIPT` ist der ausgegebene Beleg. Nach einem Abbruch kann die zuletzt bestätigte Prüfsumme zur Abfrage des reservierten Belegs dienen.

```sh
harw uia notebook --device DEVICE --instance UIA diagnose show \
  --host ALIAS --endpoint ENDPOINT --progress --receipt RECEIPT
harw uia notebook --device DEVICE --instance UIA diagnose lesson \
  --host ALIAS --endpoint ENDPOINT --progress --receipt RECEIPT --outcome inconclusive
harw uia notebook --device DEVICE --instance UIA diagnose forget --receipt RECEIPT
```

Für die Bewertung und das Entfernen nach der Vorschau jeweils den eigenen Bestätigungscode mit `--confirm TOKEN` hinzufügen. Eine Bewertung ist eine Aussage des Owners zur Hilfestellung. `helpful`, `inconclusive` oder `needs-independent-check` bestätigen keine erfolgreiche Reparatur. Die letzte passende Bewertung darf nur in einer neuen, eigens dafür genehmigten Prüfung derselben UIA, derselben Quelle, derselben Beobachtungsart und desselben Geräts erscheinen.

Das Diagnosefach fasst höchstens 16 befristete Belege. Ohne `--retain` enthält es nur den Vorgangsstatus und die zur Prüfung nötigen Bindungen. Mit Ablauf endet die Lesbarkeit. Beim nächsten Speichern werden abgelaufene Einträge entfernt. Der Entzug der Notizbuchfreigabe löscht die zugehörigen Diagnosebelege. Der Befehl `forget` benötigt keine Verbindung zum Diagnoseziel. Das Löschen verändert weder den ursprünglichen Diagnosering noch frühere Sicherungen.

## Die UIA selbst nachsehen lassen

Eine eigene, zusätzliche Erlaubnis lässt die UIA im Gespräch selbst nachsehen, warum eine Sitzung hängt. Sie ist am Anfang aus und gilt nach der Freigabe, bis du sie entziehst.

```sh
harw uia notebook --device DEVICE --instance UIA diagnose requester allow --source ALIAS=ENDPOINT
harw uia notebook --device DEVICE --instance UIA diagnose requester approve-capture --seconds 10
harw uia notebook --device DEVICE --instance UIA diagnose requester show
harw uia notebook --device DEVICE --instance UIA diagnose requester withdraw
```

- Die Freigabe nennt genau die erlaubten Quellen. Ohne andere Angabe sind 20 Abfragen in 24 Stunden erlaubt.
- Die Ergebnisse gehen in gekürzter Form an den Modellanbieter der UIA.
- Jede Aufzeichnung braucht eine eigene Freigabe mit `approve-capture`. Sie gilt einmal.
- Nicht erreichbare und ablehnende Quellen erscheinen als Befund. Eine Ursache bleibt eine Vermutung.
- Der Rechner der UIA muss selbst ein eingetragenes Owner-Gerät mit Onion-Alias sein. Am Server muss `harw diagnose allow` für die Sitzung laufen, und ein Handy braucht eine dauerhafte Diagnosefreigabe.

## Bei Stillstand Bescheid bekommen

Mit einer weiteren Freigabe achtet die UIA auf genau die eine Sitzung aus `requester allow --session`. Sie ist am Anfang aus und gilt, bis du sie entziehst.

```sh
harw uia notebook --device DEVICE --instance UIA diagnose requester alerts --after-minutes 10
harw uia notebook --device DEVICE --instance UIA diagnose requester alerts-off
```

- Gemeldet werden ein Stillstand, eine fehlgeschlagene Runde und wiederholte Verbindungsabbrüche. Derselbe Stillstand ergibt eine Meldung.
- Vor der Meldung sieht die UIA höchstens einmal nach. Das zählt zu den erlaubten Abfragen. Ein Modell wird dafür nicht aufgerufen.
- Die Meldung nennt zuerst, was bekannt ist, und kennzeichnet Vermutungen.
- Wartet hinter einer laufenden Runde schon eine weitere Eingabe, zeigt der gespeicherte Zustand nicht, ob die Runde auf deine Freigabe wartet. Bei einer Sitzung, die auf einem anderen Gerät gestartet wurde, kann deshalb auch dann eine Meldung über fehlenden Fortschritt kommen.
- Ein Vorschlag wird nie von selbst ausgeführt. Aufträge beendest, pausierst oder setzt du nur in der Auftragssteuerung nach einer Vorschau fort.
- Fehlgeschlagene Runden und Verbindungsabbrüche erkennt die UIA nur bei Sitzungen, die mit dem freigebenden Gerät gestartet wurden.
- `requester show` zeigt die Meldungen und ob es danach weiterging.
