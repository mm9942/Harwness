# Beta 81 auf dem Handy testen

Es geht um Version **0.4.20-beta.20 (81)**. Fang erst an, wenn dir das Paket
dafür gegeben wurde. Diese Anleitung ist eine Liste von Prüfungen. Sie sagt
nicht, dass etwas davon schon bestanden ist.

Schreib zu jedem Abschnitt **bestanden**, **Fehler** oder **nicht geprüft**
auf. Bei einem Fehler auch: Was hast du getippt, und was stand auf dem
Display? Nimm nur erfundene Inhalte. In den Bericht gehören keine Schlüssel,
Adressen, QR-Codes, Chattexte oder Bildschirmfotos.

Der Assistent heißt in der App „Persönliche UIA“ oder kurz „UIA“. Gemeint ist
immer dasselbe. Unten rechts auf der Startseite ist der Knopf **Menü**. Oben
wechselst du zwischen **Lokal**, **Cloud** und **DoD**.

Du brauchst etwa eine halbe Stunde. Mehr zum Ausprobieren steht in [Weitere
Prüfungen](PHONE-TEST-BETA-81-FEATURES-DE.md).

**Fehlt ein Knopf**, bietet dein Server die Funktion nicht an oder sie ist für
dieses Handy nicht freigegeben. Notiere dann: nicht geprüft.

## Vorher

- Der Server hat denselben Stand wie die App. Dafür gibt es auf dem Server
  `harw update`, siehe [Aktualisieren](../docs/setup/install.md#updating).
  Einem älteren Server fehlen Funktionen.
- Das Handy ist unter **Cloud** über Onion verbunden.
- Ein Modell ist gewählt, das antworten kann. Für Abschnitt 7 brauchst du
  eines, das auch Bilder ansehen kann.

Muss vorher eingeschaltet sein:

| Funktion | Was nötig ist |
|---|---|
| Terminal | eine eigene Erlaubnis auf dem Server, siehe [Terminaldienst](../harw-terminal/README.md) |
| Dateien ändern | **Änderungen erlauben** auf deinem Eigentümergerät oder eine Erlaubnis auf dem Server, siehe [Dateien](CLOUD-FILES.md#allow-and-withdraw-writing) |
| Ziele | die Planungsfreigabe mit `--new-plans` |
| Recherchethemen | die Freigabe mit `harw uia notebook share` |
| Beobachtungen | die Freigabe für dieses Handy |
| Täglicher Rückblick | ist aus, zum Einschalten braucht das Handy die Kontaktfreigabe `manage` |
| Vorschläge aus frei formulierten Wünschen | ein Schalter unter **Limits und Modelle**, er ist am Anfang aus |

Schalte nur frei, was du gerade prüfen willst. Einzelheiten stehen in den
[weiteren Prüfungen](PHONE-TEST-BETA-81-FEATURES-DE.md#was-vorher-nötig-ist).

## 1 Aktualisieren (2 Minuten)

1. Öffne **Menü → Einstellungen → Update-Kanal** und wähle **Beta**.
   Danach siehst du: Unter „Update-Kanal“ steht „Beta“.
2. Tippe darunter auf **App-Updates**. Installiere nur, wenn dir
   0.4.20-beta.20 angeboten wird. Hast du stattdessen eine Datei bekommen,
   öffne diese. Lösche die alte App nicht.
   Danach siehst du: Die App startet wieder und fragt wie vorher nach der PIN,
   falls du eine hast.
3. Öffne **Menü → Einstellungen → Cloud-Verbindung**.
   Danach siehst du: „App-Version 0.4.20-beta.20 (81)“. Deine Chats und die
   gespeicherte Verbindung sind noch da.

## 2 Schreiben, während eine Antwort läuft (3 Minuten)

Im normalen Chat:

1. Tippe auf **Neue Session** und bitte um eine sehr lange Geschichte.
   Danach siehst du: Die Antwort beginnt.
2. Schreib sofort eine zweite Nachricht und sende sie.
   Danach siehst du: „Wartende Nachrichten (1)“ und „Wird nach der Antwort
   gesendet“.
3. Sende eine dritte Nachricht und tippe bei ihr auf **Entfernen**.
   Danach siehst du: Nur die zweite wartet noch.
4. Warte, bis die erste Antwort fertig ist.
   Danach siehst du: Die zweite Nachricht geht von selbst hinaus, genau
   einmal. Die dritte taucht nie auf.

Dateien kannst du erst senden, wenn die Antwort fertig ist und nichts mehr
wartet. Bilder vom Handy können mit einem Text dazu warten.

Beim Assistenten auf dem Server:

1. Tippe auf **Cloud**, dann **Menü**, dann auf den Namen deines Assistenten.
   Steht dort noch kein Name, tippe auf **Persönliche UIA**. Hast du noch
   keinen gewählt, mach zuerst Abschnitt 6.
   Danach siehst du: Das Gespräch öffnet sich von selbst. Du kannst gleich
   schreiben.
2. Stell eine Frage. Schreib während der Antwort eine zweite Nachricht und
   tippe auf **Als nächste Nachricht hinzufügen**.
   Danach siehst du: Sie steht unter „Nächste Nachrichten“ und wird nach der
   Antwort gesendet.

## 3 Stoppen (2 Minuten)

1. Lass im normalen Chat eine lange Antwort schreiben. Stell eine weitere
   Nachricht in die Warteschlange. Tippe über dem Sendeknopf auf das Quadrat
   (**Antwort stoppen**).
   Danach siehst du: Die Antwort hört auf. Der Text bis dahin bleibt stehen.
   Die wartende Nachricht ist „Angehalten“.
2. Tippe auf **Weiter senden**.
   Danach siehst du: Die wartende Nachricht geht hinaus. Der Chat funktioniert
   normal weiter.
3. Mach dasselbe beim Assistenten auf dem Server mit **Stoppen**.
   Danach siehst du: „Wird gestoppt…“ und dann „Antwort gestoppt.“ Wartende
   Nachrichten sind pausiert, bis du auf **Pausierte Nachrichten senden**
   tippst.

Stoppen beendet nur diese Antwort. Aufträge, die schon laufen, laufen weiter.
Ein älterer Server sagt, dass er noch nicht stoppen kann.

## 4 Fertig heißt fertig (2 Minuten)

1. Stell im normalen Chat eine kurze Frage und warte auf die ganze Antwort.
   Danach siehst du: „Antwort wird erstellt …“ oder „Antwort wird gestreamt …“
   ist verschwunden.
2. Geh aus dem Chat und wieder hinein. Wechsle dann kurz zu einer anderen App
   und zurück.
   Danach siehst du: Die Antwort steht fertig da. Sie lädt nicht noch einmal.
3. Mach dasselbe beim Assistenten auf dem Server.
   Danach siehst du: Aus „Schreibt…“ wird „Fertig.“, und die gespeicherte
   Antwort erscheint von selbst.

Ist unklar, ob eine Nachricht angekommen ist, tippe zuerst auf **Zustellung
prüfen** oder **Nachrichtenstatus prüfen**. Schick sie nicht einfach noch
einmal.

## 5 Der Assistent auf dem Handy (3 Minuten)

1. Tippe auf **Lokal**, dann **Menü**, dann auf den Namen deines Assistenten.
   Ist noch keiner gewählt, steht dort **Persönliche UIA**.
   Danach siehst du: nach einem Moment die PIN-Abfrage und dann den privaten
   Chat mit genau diesem Assistenten. Im Textfeld steht „Nachricht an“ und
   sein Name. Es darf keine Arbeits-Session sein. Fehlt ein Modell, tippe auf
   **Modell wählen**.
2. Sende eine Nachricht. Schreib während der Antwort eine zweite und sende
   sie.
   Danach siehst du: Sie steht unter „Nächste Nachrichten“.
3. Tippe während einer Antwort auf **Stoppen**.
   Danach siehst du: Die Antwort hört auf, und der Chat bleibt nutzbar.
4. Geh zurück.
   Danach siehst du: eine Seite mit dem Knopf „<Name> öffnen“. Der Chat geht
   nicht von selbst wieder auf. **Neue Arbeits-Session** ist ein eigener
   Knopf.

Wartende Nachrichten bleiben hier nur, bis dieser Chat gesperrt wird.

## 6 Den Assistenten einmal wählen (2 Minuten)

1. Öffne **Menü → Einstellungen**. Tippe im Bereich **Persönliche UIA** auf
   **Lokal** und wähle einen Assistenten.
   Danach siehst du: Er ist gewählt. Du brauchst keine Datei und keinen
   QR-Code.
2. Geh zurück, tippe im selben Bereich auf **Cloud** und wähle einen.
   Danach siehst du: „Für diesen Server gewählt“.
3. Beende die App und öffne sie neu. Sieh in beide Zeilen.
   Danach siehst du: Beide Auswahlen sind noch da. Die eine ändert die andere
   nicht.

Wenn du magst: Bei **Beim Start der App** kannst du **Auf dem Server**, **Auf
diesem Gerät** oder **Übersicht** wählen. Stell es danach wieder zurück.

## 7 Bilder (2 Minuten)

1. Tippe in einem Chat auf **Bild anhängen**. Fragt die App nach der Quelle,
   nimm **Gerätegalerie**. Wähle mehr als zehn kleine, harmlose Bilder.
   Danach siehst du: alle Bilder über dem Textfeld, dazu „Bilder gehen an“ und
   das Modell dieses Chats. Steht dort nur der Name des Modells, weiß die App
   nicht, ob es Bilder ansehen kann.
2. Frag etwas zu den Bildern und sende.
   Danach siehst du: eine Antwort, die zu den Bildern passt.
3. Wechsle zu einem Modell, das keine Bilder kann, und versuch es noch einmal.
   Danach siehst du: „Bilder können nicht angesehen werden“ und **Anderes
   Modell wählen**. Es wurde noch nichts gesendet.

Eine feste Höchstzahl gibt es hier nicht. Reicht der Speicher der App nicht
für alle Bilder, sagt sie, wie viele sie genommen hat.

## 8 Listen über Onion (1 Minute)

1. Tippe auf **Cloud** und sieh unter **Sessions und Projekte** nach.
   Danach siehst du: deine Sessions und Projekte. Du musst dafür nichts
   einschalten.
2. Tippe auf den Pfeil **Aktualisieren**.
   Danach siehst du: Die Liste wird neu geladen.

Hast du ohnehin noch einen älteren Server, steht dort: „Dieser Server ist
älter als die App und kennt diese Liste noch nicht. Führe auf dem Server harw
update aus. Die App selbst ist in Ordnung.“ Ohne Verbindung steht dort ein
anderer Text. Setz keinen Server nur für diese Prüfung auf einen alten Stand
zurück.

## 9 Terminal mit Tabs (3 Minuten)

**Shell** steht nur im Menü, wenn du über eine feste Onion-Adresse verbunden
bist.

1. Tippe auf **Cloud → Menü → Shell** und dann auf das **+** (**Neue
   Sitzung**). Fragt die App nach dem Host, wähle ihn. Prüfe die Angaben und
   tippe, wenn gefragt, auf **Auf dieser Quelle öffnen**.
   Beim Verbindungsaufbau steht **Verbinde…** am gewählten Ziel. Im Terminal
   erkennst du den aktiven Tab an der pinken Fläche. Direkt darunter stehen
   Konto und Host. Tippe einmal ins Terminal, um die Leiste einzublenden.
2. Tippe `pwd` und die Eingabetaste.
   Danach siehst du: den Ordner, in dem du bist.
3. Öffne mit **+** einen zweiten Tab und wechsle hin und her.
   Danach siehst du: Jeder Tab behält seinen Inhalt.
4. Halte den Namen eines Tabs gedrückt und tippe auf **Duplizieren**.
   Danach siehst du: einen weiteren Tab, der im selben Startordner beginnt.
5. Halte den duplizierten Tab gedrückt und wähle **Terminal beenden**.
   Wenn genug Platz ist, bringt dich auch das **×** am aktiven Tab zur
   Rückfrage. Bestätige mit **Dieses Terminal beenden**. Der Tab verschwindet,
   sobald der Server das Ende bestätigt.
6. Soll eine Sitzung weiterlaufen, halte den aktiven Tab gedrückt und tippe
   auf **Abkoppeln** oder **Tab trennen**. In diesem Menü stehen auch die
   Verbindungsdetails. Die Sitzung auf dem Server bleibt bestehen.

Mehr als vier Tabs gehen nicht. War das Netz weg, tippe auf **Terminal erneut
verbinden**. Was du vorher getippt hast, wird nicht noch einmal gesendet.
Beende am Schluss alle Testsitzungen über das Tab-Menü.

## 10 Dateien auf dem Server (3 Minuten)

1. Tippe auf **Cloud → Menü → Dateien** und wähle oben **Freigegebene
   Ordner**. Öffne einen Testordner und darin eine Datei.
   Danach siehst du: ihren Inhalt, je nach Datei auch in einer anderen App.
2. Steht im Ordner „Nur Lesen, bis du Änderungen erlaubst.“, tippe auf
   **Änderungen erlauben**. Lies, für welche Ordner das gilt, und bestätige
   mit PIN oder Fingerabdruck.
   Danach siehst du: „Änderungen sind jetzt erlaubt.“ Steht dort stattdessen
   **So wird es erlaubt**, muss der Server es zuerst erlauben.
3. Tippe auf **+ Hinzufügen**, dann **Neue Datei**. Gib als Namen
   `test-81.txt` ein und tippe auf **Erstellen**.
   Danach siehst du: die leere Datei zum Schreiben.
4. Schreib ein Wort. Tippe auf **Speichern** und dann **Jetzt speichern**.
   Danach siehst du: „Auf dem Gerät gespeichert.“ Mit „Gerät“ ist hier der
   Server gemeint.
5. Geh zurück in den Ordner. Tippe auf die drei Punkte neben der Datei, dann
   auf **Löschen**, und bestätige.
   Danach siehst du: „In den Papierkorb gelegt.“
6. Tippe oben auf die drei Punkte (**Mehr zu diesem Ordner**), dann
   **Papierkorb** und bei der Datei **Wiederherstellen**.
   Danach siehst du: Die Datei ist wieder in ihrem Ordner.

Die Erlaubnis bleibt, bis du sie auf dem Server zurücknimmst. Wie das geht,
steht unter [Schreiben erlauben und
zurücknehmen](CLOUD-FILES.md#allow-and-withdraw-writing).

## 11 Sicherheitsbereich (2 Minuten)

1. Tippe oben auf **DoD**.
   Danach siehst du: die **Sicherheitszentrale**. In der **Übersicht** steht
   in einem Satz, ob du etwas tun musst.
2. Öffne **Vorfälle** und dann **Posteingang**.
   Danach siehst du: Einträge oder einen klaren Satz, warum dort nichts steht.
3. Tippe unter **Offene Fragen** auf **DoD-Assistent öffnen** oder bei einer
   Frage auf **Antwort vorschlagen**. Bei einem externen Modell prüfst du
   vor der ersten Nachricht den Anbieter und die Angaben, die er erhält.
   Frag, was die Optionen bedeuten. Nach dem Schließen des Chats muss die
   Frage weiterhin offen sein, sofern sie niemand anders beantwortet hat.

„Es ist nicht bekannt, ob alles in Ordnung ist.“ ist eine ehrliche Antwort und
kein Fehler der App. Beantworte eine Frage nur, wenn du weißt, worum es geht.
Deine Antwort wirkt wirklich. Vor dem Senden fragt die App noch einmal nach.

## 12 Freigaben und Diagnose auf deinem Eigentümergerät (3 Minuten)

1. Erscheint in einem Testchat eine Anfrage, tippe auf **Prüfen** und lies
   sie. Wähle **Einmal erlauben** nur, wenn du sie selbst ausgelöst hast und
   sie harmlos ist. Sonst wähle **Ablehnen**. Tippe dann auf **Entscheidung
   bestätigen**. Kommt keine Anfrage, notiere: nicht geprüft.
   Danach siehst du: Die Anfrage ist weg, und der Chat geht weiter.
2. Öffne **Menü → Einstellungen → Cloud-Verbindung → Geräte und Freigaben**.
   Danach siehst du: offene Anfragen und Geräte. Ist das Handy kein
   Eigentümergerät, steht das dort, und es kann nichts entscheiden. Eine neue
   Anfrage kommt auch als Benachrichtigung. Das kann etwa eine Minute dauern,
   bei ganz geschlossener App viel länger.
3. Öffne **Menü → Einstellungen → Ferndiagnose**. Tippe auf ein Gerät in der
   Liste und dann auf **Status prüfen**. Ist die Liste leer, notiere: nicht
   geprüft.
   Danach siehst du: wann dort zuletzt etwas passiert ist. Chattexte siehst du
   nicht.
4. Sieh dir unter **Einstellungen** die Zeile **Diagnose teilen** an und tippe
   darauf.
   Danach siehst du: das Teilen-Menü von Android. Geteilt würde nur der
   Zustand von App und Verbindung, „ohne Geheimnisse oder Adressen“. Willst du
   nichts verschicken, geh zurück.

## 13 Projekt mit eigenem Gedächtnis (2 Minuten)

1. Tippe auf **Cloud**. Schalte neben „Sessions und Projekte“ mit dem
   Ordner-Zeichen auf Projekte um und tippe auf **Neues Projekt**.
   Danach siehst du: das Feld **Projektname** und die Wahl des Gedächtnisses.
2. Nenn es „Test Garten“. Wähle **Eigenes getrenntes Gedächtnis**. Lass die
   Schalter für allgemeines Wissen und andere Projekte aus. Tippe auf **Erst
   prüfen**, dann **Bestätigen**.
   Danach siehst du: Das Projekt wurde angelegt.
3. Tippe auf **Chat öffnen**. Schreib etwas Erfundenes, zum Beispiel: „Merk
   dir: Die Gießkanne im Test ist lila.“
   Danach siehst du: eine normale Antwort.
4. Frag in einem neuen Chat außerhalb des Projekts nach der Farbe.
   Danach siehst du: Der Chat dort weiß sie nicht.

Diese Wahl lässt sich später nicht ändern. Fehlt sie ganz, bietet dein Server
sie nicht an.

## 14 Neu seit Beta 80 (3 Minuten)

1. Öffne wieder **Cloud → Menü → Name deines Assistenten** und rolle über die
   Nachrichten nach oben.
   Danach siehst du: Knöpfe wie **Unterhaltungen**, **Eigener Zielentwurf**,
   **Beobachtungen**, **Recherchethemen** und **Kontaktregeln**. Notiere,
   welche fehlen.
2. Tippe auf **Unterhaltungen → Neue Unterhaltung**, gib als **Name**
   „Einkaufsliste Test“ ein und tippe auf **Erstellen**.
   Danach siehst du: die neue Unterhaltung. Ihr Name steht oben.
3. Schreib dort eine Nachricht. Geh dann über **Unterhaltungen** zurück zu
   **Hauptunterhaltung**.
   Danach siehst du: Beide Verläufe sind getrennt.
4. Schreib in der Hauptunterhaltung: „Erinnere mich morgen um 9:00 Uhr daran,
   die Einkaufsliste zu prüfen“.
   Danach siehst du: unter der Nachricht vielleicht einen Vorschlag mit
   **Prüfen und bestätigen**. Solange du nicht bestätigst, wird nichts
   angelegt. Mit **Verwerfen** verschwindet er wieder.

Ziele, Beobachtungen, Themen, den Rückblick und alles Weitere prüfst du mit
den [weiteren Prüfungen](PHONE-TEST-BETA-81-FEATURES-DE.md).

## Ergebnis notieren

| Abschnitt | bestanden / Fehler / nicht geprüft | Bemerkung |
|---|---|---|
| 1 Aktualisieren | | |
| 2 Schreiben während einer Antwort | | |
| 3 Stoppen | | |
| 4 Fertig heißt fertig | | |
| 5 Assistent auf dem Handy | | |
| 6 Assistenten wählen | | |
| 7 Bilder | | |
| 8 Listen über Onion | | |
| 9 Terminal | | |
| 10 Dateien | | |
| 11 Sicherheitsbereich | | |
| 12 Freigaben und Diagnose | | |
| 13 Projekt mit eigenem Gedächtnis | | |
| 14 Neu seit Beta 80 | | |
