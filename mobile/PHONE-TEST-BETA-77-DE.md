# Beta 77 auf dem Android-Handy testen

Aktualisiere Beta 76 auf **0.4.20-beta.16 (77)** und behalte die App-Daten.
Nutze ein Testprofil und erfundene Nachrichten. Notiere je Schritt nur
**bestanden**, **Fehler** oder **nicht geprüft**. Lass Adressen, QR-Codes,
Schlüssel und Chattexte aus dem Bericht.

## Chat-Verbindung und optionaler Status-Hub

1. Prüfe unter **Menü → Einstellungen → Cloud-Verbindung** die App-Version
   und die **Gespeicherte Tor-Chat-Adresse**. Das bisherige Profil genügt
   für den Chat. Du brauchst weder eine neue Datei noch einen Status-Hub.
2. Wähle bei getrennter Verbindung **Nur Onion**, dann **Verbinden**. Bei
   Tor-Ausfall darf die App nicht auf eine direkte IP ausweichen.
3. **Optional** kannst du vor der ersten UIA-Auswahl einen Status-Hub ergänzen.
   Tippe auf **Trennen**, dann auf **Status-Hub-QR-Code scannen**. Vergleiche
   Adresse, Knoten-ID und Fingerabdruck über einen zweiten vertrauenswürdigen
   Kanal. Nur bei Übereinstimmung wähle **Angaben stimmen, speichern**.
   Prüfe beide Adressen. Die Chat-Adresse muss unverändert bleiben.
   Bei offenen Nachweisen prüfe zuerst den Nachrichtenstatus.
4. **Mit Hub** verbinde dich erneut und öffne einen berechtigten Cloud-Chat.
   Wähle **Chat-Einstellungen → Host-Status verifizieren**. Bei Erfolg steht
   unter **Cloud-Verbindung** die Meldung
   **Letzte Prüfung auf dieser Verbindung erfolgreich**.

## Persönliche UIA auswählen

Öffne **Menü → Persönliche UIA**. Der Menüpunkt kann den Namen der zuletzt
gewählten UIA tragen.

- Wähle unter **Auf diesem Gerät** eine UIA. Fehlen Einträge, prüfe
  **Einstellungen → Agentenprofile auf diesem Gerät**. Tippe im Entwurf auf
  **Modell** oder den Modellnamen. Wähle Anbieter und Modell, sende eine
  Testfrage und prüfe nach dem Wiederöffnen die **Chat-Einstellungen**.
  Auch im lokalen Chat erhält ein externer Anbieter deine Anfrage. Nutze für
  den Offline-Test ein installiertes GGUF-Modell. Ein Chat mit externem
  Modell darf offline nicht eigenständig darauf wechseln.
- Wähle unter **Auf dem Server** eine freigegebene UIA ohne Dateiimport.
  Tippe auf **Gespräch zum Schreiben öffnen**, gib eine Testfrage ein und
  wähle **Nachricht senden → Neueste Nachrichten lesen**. Wechsle mit
  **UIA wechseln** zwischen zwei UIAs. Jede muss ihren eigenen Verlauf zeigen.
  Bei leerer Liste lass Einrichtung, Mitgliedschaft und Gerätefreigabe prüfen.
  Bei einem Ladefehler prüfe die Verbindung und tippe auf **Aktualisieren**.

## Servermodell am Owner-Handy wechseln

1. Öffne **Menü → Einstellungen → Cloud-Modelle und Anbieter → Cloud → Rollen**
   und wähle die UIA-Rolle. Merke dir die bisherige Auswahl. Wähle **Provider**
   und **Modell**, dann **Änderung prüfen**. Ohne Serversteuerung, Freigaberecht
   und gesonderte Owner-Freigabe bleibt der Wechsel gesperrt.
2. **Die Wahl ändert das Serverprofil.** Ein neuer Anbieter kann den bisherigen
   Gesprächsverlauf erhalten. Vergleiche altes und neues Ziel. Tippe auf
   **Abbrechen** und prüfe, dass die Wahl gleich bleibt. Wiederhole den Test
   mit einem freigegebenen Ziel, tippe auf **Bestätigen** und authentifiziere
   dich am Gerät.
3. Achte auf **UIA-Modell gespeichert** und öffne den Katalog erneut.
   Prüfe bei Verbindungsabbruch vor einem neuen Versuch die gespeicherte Wahl.
   Sende eine Testfrage an eine UIA, die dem Profil folgt. Lass am Testserver
   prüfen, ob diese Nachricht das neue Modell erreicht. Fest gebundene UIAs
   behalten ihr Modell. Bei gesperrtem Ziel darf die betroffene UIA auch nicht
   auf das alte Modell ausweichen. Stelle danach die ursprüngliche Wahl wieder her.

## Fortsetzen und Rückfragen

- Tippe unter einer gespeicherten Serverantwort über 32 KiB mit bekanntem
  Schlusswort auf **Weiterlesen**. Prüfe **Abschnitt 2** und lies bis
  **Ende der Nachricht**. Das Schlusswort muss ohne neue Modellanfrage
  erscheinen. **Ältere Nachrichten lesen** zeigt frühere Nachrichten.
- Bleibt eine Sendung unbestätigt, öffne dieselbe Server-UIA erneut. Nutze bei
  Bedarf **Auswahl erneut prüfen**, dann **Nachrichtenstatus prüfen**. Sende
  den Text bei unklarem Status kein zweites Mal.
- Im gewöhnlichen Chat lädt **Antwort nachladen** den Verlauf neu.
  **Erneut versuchen** kann eine neue Modellanfrage auslösen. Bei **Nur lesen**
  tippe nach einem Neustart auf **Fortsetzen** und prüfe, ob du schreiben kannst.
- Lass im gewöhnlichen Chat eine **Rückfrage des Agenten** offen. Trenne die
  Verbindung und öffne nach dem Wiederverbinden denselben Chat. Tippe auf
  **Antworten** oder **Liste öffnen**. Wähle eine Antwort, tippe auf
  **Antwort senden** und bestätige am Gerät. Der Chat soll einmal weiterlaufen.
  Bei unvollständiger Liste tippe im Chat auf **Neu laden**. Ohne Berechtigung
  muss die Anfrage schreibgeschützt bleiben.
