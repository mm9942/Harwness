# Beta 78 auf dem Android-Handy testen

Ziel ist **0.4.20-beta.17 (78)**. Verwende ein registriertes Testgerät,
ein Testprofil und erfundene Inhalte. Halte pro Schritt **bestanden**,
**Fehler** oder **nicht geprüft** fest. Lass Texte, Adressen, Kennungen,
QR-Codes, Belegdateien und Bildschirmfotos aus dem Bericht. Diese Anleitung
beschreibt die Prüfung am Gerät. Ergebnisse stehen noch aus.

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

## Persönliche UIA mit normalen Chatrechten

1. Lass für eine Test-UIA nur **Discover**, **ReadConversation** und
   **SendMessage** freigeben. Wähle **Menü → Persönliche UIA → Auf dem Server**
   und die vorgesehene UIA. Der Menüpunkt kann ihren Namen tragen.
2. Tippe auf **Gespräch zum Schreiben öffnen**, gib eine Testfrage ein und
   wähle **Nachricht senden**. Nutze bei unklarer Zustellung
   **Nachrichtenstatus prüfen**, ohne erneut zu senden. Prüfe unter
   **Neueste Nachrichten lesen** die Antwort. Bei langen Texten führt
   **Weiterlesen** bis **Ende der Nachricht**.
3. Öffne **Jobstatus und Arbeitsreferenzen**. Falls **Vorschau für einen
   Lesezyklus** angeboten wird, tippe darauf. Ohne zusätzliche Rechte darf
   weder eine bestätigbare Vorschau noch ein Jobstatus zugänglich sein.
   Es darf kein Auftrag entstehen. Prüfe die Lesesperre separat über
   **Job-Referenz importieren** mit einer gültigen Testreferenz derselben UIA.

## Einen vorbereiteten Lesezyklus bestätigen

Nutze für diesen getrennten Test ein bereits autorisiertes Owner-Gerät mit
aktivierter Freigabe (`approve`). Der Betreiber muss für genau dieses Gerät
und diese UIA neben den drei Chatrechten ausdrücklich **ObserveActivity**
und **DelegateTasks** freigeben. Fehlen diese Voraussetzungen, markiere
den Test als **nicht geprüft**.

1. Öffne auf diesem Gerät die freigegebene Server-UIA zum Schreiben. Sende
   genau eine mit dem Betreiber abgestimmte Leseaufgabe. Warte auf
   **Nachricht bestätigt**. Öffne **Jobstatus und Arbeitsreferenzen →
   Arbeitsreferenz exportieren**. Übergib nur diesen Beleg vertraulich an
   den Betreiber. Beende Harw nicht.
2. Der Betreiber prüft den Originalbeleg, das wortgleiche Ziel, die erlaubten
   Leseziele, Prüfungen, Modellroute, Grenzen und Fristen. Er bestätigt für
   diesen einen Vorgang die Vorschau von `uia cycle-personal` mit dem
   Unterbefehl `prepare-for-device`. Bei `prepared_for_device` darf
   noch kein Job gestartet sein.
3. Wähle nach dem Export dieselbe Server-UIA erneut. Nutze bei Bedarf
   **Gespeicherte Auswahlen verwalten**. Tippe auf **Gespräch zum Schreiben
   öffnen**. Das letzte Nachrichtenpaar muss deine unveränderte Anfrage
   und die zugehörige Antwort sein. Sende nichts nach. Bei anderem Paar,
   verlorenem Originalbeleg, neuem Geräteschlüssel oder neuer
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
