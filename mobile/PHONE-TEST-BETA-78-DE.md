# Beta 78 auf dem Android-Handy testen

Ziel ist **0.4.20-beta.17 (78)**. Verwende erfundene Inhalte und für die
Servertests ein registriertes Testgerät mit Testprofil. Halte pro Schritt
**bestanden**, **Fehler** oder **nicht geprüft** fest. Lass Texte, Adressen,
Kennungen, QR-Codes, Belegdateien und Bildschirmfotos aus dem Bericht. Diese
Anleitung beschreibt die Prüfung am Gerät. Ergebnisse stehen noch aus.

## Von Beta 77 aktualisieren

1. Prüfe auf **0.4.20-beta.16 (77)** einen gespeicherten lokalen Chat und
   das vorhandene Serverprofil. Behalte App und Daten auf dem Gerät.
2. Öffne **Menü → Einstellungen → Update-Kanal → Beta**, dann **App-Updates**.
   Prüfe die angebotene Version. Wähle **Jetzt installieren** und bestätige
   die Aktualisierung in Android. Falls das passende Angebot fehlt, brich
   diesen Schritt ab und markiere ihn als **nicht geprüft**.
3. Öffne Harw erneut. Prüfe unter **Einstellungen → Cloud-Verbindung** die
   **App-Version 0.4.20-beta.17 (78)** und das bisherige Profil. Prüfe den
   lokalen Verlauf und den Zugang mit der bisherigen PIN, falls eingerichtet.

## Beide Tor-Adressen und den Status-Hub prüfen

1. Vergleiche unter **Cloud-Verbindung** die **Gespeicherte Tor-Chat-Adresse**
   direkt auf dem Display. Wähle bei getrennter Verbindung **Nur Onion → Verbinden**.
   Der Chat muss auch ohne Hub funktionieren. Bei Tor-Ausfall darf keine
   direkte IP-Verbindung entstehen.
2. Für den optionalen Hub nutze ein Profil mit Chat-Adresse ohne Hub, am
   besten vor der ersten UIA-Auswahl. Ist bereits ein Hub hinterlegt, gehe
   zu Schritt 4. Bei gespeicherter UIA oder offenem Nachweis muss das Hinzufügen
   gesperrt bleiben. Kläre offene Nachrichten und Jobs vor jedem Profilwechsel.
3. Tippe auf **Trennen → Status-Hub-QR-Code scannen**. Ein Chat-QR muss
   abgewiesen werden. Scanne den separaten Hub-Code und brich die Prüfung
   einmal ab. Das Profil muss unverändert bleiben. Scanne erneut. Gleiche
   Hub-Adresse, Knoten-ID und Schlüsselfingerabdruck über einen unabhängigen
   vertrauenswürdigen Kanal ab. Nur bei Übereinstimmung tippe auf
   **Angaben stimmen, speichern**.
4. Prüfe die unveränderte Chat-Adresse und die **Gespeicherte Tor-Status-Hub-Adresse**.
   Beide sollen vollständig lesbar sein, ohne Kopieraktion. Verbinde dich
   über **Nur Onion**. Öffne in einem berechtigten Cloud-Chat
   **Chat-Einstellungen → Host-Status verifizieren**. Erst nach Erfolg darf
   unter **Cloud-Verbindung** die Meldung **Letzte Prüfung auf dieser Verbindung
   erfolgreich** stehen. Nach Trennen und Wiederverbinden prüfe erneut.

## Zu einer stockenden Antwort zurückkehren

1. Starte im gewöhnlichen Chat eine lange Testantwort mit bekanntem Schlusswort.
   Wechsle zur Chatliste und öffne denselben Chat wieder. Wiederhole den Test
   lokal und in der Cloud. Bei Verbindungsverlust verbinde dich zuerst wieder.
2. Solange die Antwort läuft, warte auf weitere Ausgabe. Sobald der Chat
   verbunden ist und weder ein laufender Auftrag noch eine Freigabe den
   Verlauf sperrt, tippe auf **Antwort nachladen**. Bereits angezeigter Text
   soll beim Laden sichtbar bleiben. Prüfe bei vollständig gespeicherter
   Antwort das Schlusswort und genau eine Nutzernachricht.
3. Teste das Quadrat **Antwort stoppen** separat bei einer laufenden
   Antwort mit aktivem Stoppknopf. Nach dem Wiederöffnen darf die gestoppte
   Anfrage nicht von selbst neu starten.
   **Antwort nachladen** liest den gespeicherten Stand. **Erneut versuchen**
   kann eine neue Modellanfrage auslösen. Bei **Nur lesen** nach einem
   Neustart prüfe **Fortsetzen**, falls angeboten.

## Persönliche UIA auf dem Handy mit dem eigenen Modell

Für diesen Chat brauchst du weder ein Harw-Serverprofil noch eine Datei.
**Lokal** bedeutet, dass Harw den Chat auf dem Handy führt. Bei einem
API-Modell wie Grok sendet Harw die Anfrage samt Kontext an den Anbieter.
Sind UIA und Modell schon eingerichtet, beginne mit Schritt 3.

1. Öffne **Menü → Einstellungen → Agentenprofile auf diesem Gerät**.
   Prüfe, ob deine UIA vorhanden ist. Falls sie fehlt, gib unter **Neuen
   UI-Agenten anlegen** einen Namen ein. Tippe auf **Vorschau anzeigen**
   und dann auf **Vorschau bestätigen und UI-Agent erstellen**.
2. Öffne **Einstellungen → Anbieter auf diesem Gerät → Lokal → API**.
   Tippe beim gespeicherten Anbieter auf **Prüfen**. Für einen neuen
   Anbieter wähle etwa **xAI**, gib den Testschlüssel ein und tippe auf
   **Prüfen und speichern**. Tippe in der Ergebnisliste auf das gewünschte
   Modell, etwa Grok. Für das bereits angezeigte Standardmodell genügt
   **Aktivieren** beim Anbieter. Prüfe die Anzeige **Aktiv** oder
   **Im Profil aktiv** mit dem gewählten Modell. Für ein GGUF-Modell auf
   dem Handy wähle unter **Einstellungen → Lokale Modelle** die Aktion
   **Verwenden**.
3. Gehe zurück zur Chatliste. Wähle **Menü → Persönliche UIA** und tippe
   unter **Auf diesem Gerät** auf den Namen deiner UIA. Der Menüpunkt kann
   den Namen einer Server-UIA tragen. **Assistent** öffnet den privaten Chat.
   Zeigt Harw beim Start die Verbindungsseite, nutze dort **Persönliche UIA**,
   falls angeboten.
4. Bei einem neuen Entwurf sollen **Lokal**, der gewählte UIA-Name und das
   aktive Modell erscheinen. Willst du einen vorhandenen Entwurf übernehmen,
   tippe bei der Rückfrage auf **Entwurf prüfen** und kontrolliere vor dem
   Senden Text, Anhänge und Modell. Eine eigene Modellwahl
   im Entwurf bleibt erhalten. Tippe auf das Modell und dann auf
   **Profil-Standardmodell verwenden**, um zur Wahl aus Schritt 2 zurückzukehren.
5. Tippe bei Bedarf auf **Auf diesem Gerät starten**. Erst beim Senden der
   ersten Testfrage soll der Chat entstehen. Prüfe die Antwort und öffne
   den Chat erneut unter **Lokal**. Kontrolliere die UIA und das Modell in
   den **Chat-Einstellungen**.

## Persönliche UIA auf dem Server mit normalen Chatrechten

1. Lass für eine Test-UIA nur **Discover**, **ReadConversation** und
   **SendMessage** freigeben. Wähle **Menü → Persönliche UIA → Auf dem Server**
   und die vorgesehene UIA. Der Menüpunkt kann ihren Namen tragen.
2. Tippe auf **Gespräch zum Schreiben öffnen**, gib eine Testfrage ein und
   wähle **Nachricht senden**. Nutze bei unklarer Zustellung
   **Nachrichtenstatus prüfen**, ohne erneut zu senden. Prüfe unter
   **Neueste Nachrichten lesen** die Antwort. Wenn **Weiterlesen** angeboten
   wird, folge den Abschnitten bis **Ende der Nachricht**.
3. Wechsle bei aktivem App-Schutz zum Android-Startbildschirm und zurück.
   Entsperre Harw und öffne bei Bedarf erneut **Menü → Persönliche UIA**.
   Tippe bei unklarer Zustellung zuerst auf **Nachrichtenstatus prüfen**.
   Wähle dieselbe Server-UIA oder öffne **Gespeicherte Auswahlen verwalten**.
   Nach der Sperre kann dort etwa **Gespeicherten Assistenten 1 prüfen**
   stehen. Öffne den Verlauf erneut und kontrolliere, dass die Frage nur
   einmal erscheint.
4. Öffne **Jobstatus und Arbeitsreferenzen**. Falls **Vorschau für einen
   Lesezyklus** angeboten wird, tippe darauf. Ohne zusätzliche Rechte darf
   weder eine bestätigbare Vorschau noch ein Jobstatus zugänglich sein.
   Es darf kein Auftrag entstehen. Prüfe die Lesesperre separat über
   **Job-Referenz importieren** mit einer gültigen Testreferenz derselben UIA.
   Auch nach dem Entsperren darf Harw keinen Jobstatus anzeigen.

### Wozu dienen die optionalen Dokumente?

Für die UIA-Auswahl und das Schreiben brauchst du keine Datei.
**Job-Referenz importieren** fragt den Status eines bestehenden Auftrags
ab. Die passende Datei erhältst du vom Betreiber. **Arbeitsreferenz
exportieren** speichert einen vertraulichen JSON-Beleg für ein bestätigtes
Nachrichtenpaar. Er enthält Kennungen und eine Prüfsumme. Der Nachrichtentext
bleibt außerhalb der Datei. Beide Aktionen starten keinen Auftrag.

Wähle die Datei oder den Speicherort in Android. Entsperre Harw bei Bedarf.
Bei unveränderter Verbindung und Auswahl soll Harw zu **Jobstatus und
Arbeitsreferenzen** zurückkehren und die Aktion einmal ausführen. Prüfe
separat, dass Harw bei Abbruch der Dateiauswahl keine Datei verarbeitet.

## Einen vorbereiteten Lesezyklus bestätigen

Nutze für diesen getrennten Test ein bereits autorisiertes Owner-Gerät mit
aktivierter Freigabe (`approve`). Der Betreiber muss für genau dieses Gerät
und diese UIA neben den drei Chatrechten ausdrücklich **ObserveActivity**
und **DelegateTasks** freigeben. Fehlen diese Voraussetzungen, markiere
den Test als **nicht geprüft**.

1. Öffne auf diesem Gerät die freigegebene Server-UIA zum Schreiben. Sende
   genau eine mit dem Betreiber abgestimmte Leseaufgabe. Warte auf
   **Nachricht bestätigt**. Öffne **Jobstatus und Arbeitsreferenzen →
   Arbeitsreferenz exportieren**. Warte auf **Arbeitsreferenz gespeichert**.
   Übergib nur diesen Beleg vertraulich an den Betreiber. Beende Harw nicht.
2. Der Betreiber prüft den Originalbeleg, das wortgleiche Ziel, die erlaubten
   Leseziele, Prüfungen, Modellroute, Grenzen und Fristen. Er bestätigt für
   diesen einen Vorgang die Vorschau von `uia cycle-personal` mit dem
   Unterbefehl `prepare-for-device`. Bei `prepared_for_device` darf
   noch kein Job gestartet sein.
3. Tippe nach dem Export auf **UIA wechseln** und wähle dieselbe Server-UIA
   erneut. Nutze bei Bedarf **Gespeicherte Auswahlen verwalten**.
   Tippe auf **Gespräch zum Schreiben öffnen**. Prüfe, dass deine unveränderte
   Anfrage und die zugehörige Antwort das letzte Nachrichtenpaar bilden.
   Sende nichts nach. Bei einem anderen Paar, verlorenem Originalbeleg,
   neuem Geräteschlüssel oder neuer
   Koordinator-Epoche muss der Start aus diesem Beleg gesperrt bleiben.
4. Öffne **Jobstatus und Arbeitsreferenzen → Vorschau für einen Lesezyklus**.
   Vergleiche die ursprüngliche Nachricht, die Anzahl der Leseziele und
   Prüfungen, das Tokenlimit, die Fälligkeit und beide Fristen mit der Freigabe.
   Tippe auf **Abbrechen**. Es darf kein Job entstehen.
5. Fordere eine neue Vorschau an. Prüfe sie erneut und tippe vor Ablauf
   genau einmal auf **Lesezyklus starten**. Prüfe unter **Jobstatus prüfen**
   den Fortschritt. Die Annahme allein belegt keinen Abschluss. Bei einem
   Speicherfehler darf die App keinen Start anfordern.

## Fehlende Startbestätigung und erzwungener App-Stopp

1. Wiederhole die Vorbereitung mit einer neuen Testaufgabe. Tippe einmal
   auf **Lesezyklus starten**. Lass den Testserver die Bestätigung erst nach
   Annahme gezielt unterdrücken. Bei unklarem Ergebnis **nicht erneut
   starten oder senden**. Nutze nur **Jobstatus prüfen**. Falls sich der
   Ausfall nicht gezielt auslösen lässt, markiere ihn als **nicht geprüft**.
2. Beende bei laufendem Job in der Android-App-Info Harw mit **Stopp erzwingen**.
   Lösche keine Daten und wechsle weder Profil noch UIA. Öffne Harw erneut,
   verbinde dich über **Nur Onion** und wähle **Persönliche UIA → Auswahl
   erneut prüfen**. Nach einem bestätigten Koordinator-Neustart nutze bei
   Bedarf **Gespeicherten Assistenten nach Neustart autorisieren**.
3. Öffne **Jobstatus und Arbeitsreferenzen → Jobstatus prüfen**. Lass den
   Betreiber denselben Vorgang und genau einen Start bestätigen. Der
   App-Stopp darf den Serverjob weder abbrechen noch erneut auslösen.
   Prüfe den gemeldeten Endzustand getrennt. **Auf diesem Gerät als gelesen
   markieren** ersetzt keine ausstehende Bestätigung des Eigentümers.
4. Prüfe mit einer späteren unbestätigten Testnachricht bei aktiver
   Verbindung **Nachrichtenstatus verwerfen**. Nach einem weiteren App-Stopp
   muss der zuvor gespeicherte Jobstatus noch abrufbar sein.
5. Trenne zum Abschluss die Testverbindung. Lass vorübergehende
   Testfreigaben vom Betreiber zurücknehmen.
