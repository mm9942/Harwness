# Beta 80 auf dem Android-Handy testen

Ziel ist der Kandidat **0.4.20-beta.19 (80)**. Nutze Testprofile und erfundene
Inhalte. Notiere je Ausgangsversion und Sprache **bestanden**, **Fehler** oder
**nicht geprüft**. Fehlen Paket, Testserver oder Rechte, bleibt der jeweilige
Schritt offen. Keine Schlüssel, Adressen, Kennungen, Pfade, Dateien, QR-Codes,
Chattexte oder Bildschirmfotos in den Bericht aufnehmen.

Die Version ist für die Abnahme vorgesehen. Ein signiertes Paket und die
Veröffentlichung über OTA müssen jeweils separat bestätigt werden. Ergänze
die folgenden Schritte um die [Prüfungen für Assistenz, Aufträge und
Berechtigungen](PHONE-TEST-BETA-80-FEATURES-DE.md).

## Aktualisierung

Beginne getrennte Durchläufe mit **Stabil (61)** und **0.4.20-beta.17 (78)**.
Lass die vorhandene App installiert. Nutze für jeden Ausgangsstand ein eigenes
Testgerät oder einen wiederhergestellten Teststand.

- Für die **direkte APK** vergleiche die SHA-256-Prüfsumme der bereitgestellten
  Datei mit der beim [signierten Build](RELEASE-APK.md) für genau diesen
  Commit hinterlegten Prüfsumme.
  Nur bei Übereinstimmung die Datei auf dem Testgerät öffnen und das Update
  bestätigen. Eine direkte Installation lässt die OTA-Prüfung offen.
- Für **OTA** warte auf die Freigabe und das Angebot für 80. Wähle **Menü → Einstellungen
  → Update-Kanal → Beta**, dann **App-Updates**. Nur beim passenden Angebot
  **Jetzt installieren** antippen und in Android bestätigen.

Prüfe unter **Cloud-Verbindung** die **App-Version 0.4.20-beta.19 (80)**.
Profil, lokaler Verlauf und bestehender PIN-Zugang müssen erhalten bleiben.

## Persönliche UIA wählen und öffnen

Die Wahl ist eine feste Einstellung dieses Geräts, einmal für **Lokal** und
einmal für **Cloud**. Sie braucht weder Datei noch QR-Code noch Status-Hub.
Bereite je Quelle zwei UIAs mit demselben langen Namen und eine dritte mit
abweichendem Namensende vor. Verwende pro UIA ein eigenes Testwort.

1. Öffne offline **Einstellungen → Persönliche UIA → Lokal**. Prüfe die
   vollständigen Namen mit **Auswahl 1** und **Auswahl 2** ohne interne
   Kennungen. Wähle die zweite UIA und prüfe ihr Modell.
2. Tippe im Reiter **Lokal** auf **Menü → Persönliche UIA**. Während der lokale
   Host startet, zeigt die Seite den Fortschritt. Danach muss sich hinter der
   PIN der private Chat genau dieser UIA öffnen, keine Arbeits-Session.
   **Zurück** führt zur Seite mit dem Knopf **… öffnen**. Der Chat darf sich
   nicht von selbst erneut öffnen. Tippe in einem zweiten Durchlauf während
   des Starts auf **Abbrechen**. Dann darf sich nichts öffnen.
3. Tippe auf **Neue Arbeits-Session**. Prüfe **Lokal**, Name und Modell im
   neuen Entwurf. Gehe zurück, ohne zu senden. Gibt es schon einen Entwurf
   für eine andere UIA, fragt die App nach. Bei **Abbrechen** bleibt der alte
   Entwurf erhalten. Sende die Testwörter erst mit betriebsbereitem Modell.
4. Verbinde das registrierte Testgerät über **Nur Onion**. Prüfe die langen
   Namen und Nummern auch unter **Einstellungen → Persönliche UIA → Cloud**.
   Nur freigegebene UIAs dürfen sichtbar sein. Wähle eine und tippe im Reiter
   **Cloud** auf **Menü → Persönliche UIA**. Ihr Gespräch öffnet sich zuerst
   nur zum Lesen. Nutze **Gespräch zum Schreiben öffnen → Nachricht senden →
   Neueste Nachrichten lesen**. Bei unklarer Zustellung **Nachrichtenstatus
   prüfen**, ohne erneut zu senden.
5. Wechsle die UIA über **Einstellungen der Server-UIA** oder **Einstellungen
   der lokalen UIA** und vergleiche die Verläufe. Bei unveränderter Liste
   müssen Nummern je Quelle und Testwörter je Chat zugeordnet bleiben. Prüfe
   auch die lokalen Chats nach dem Wiederöffnen.

Einen Server brauchen Arbeit bei geschlossener App, Nachrichten, die die UIA
von sich aus beginnt, die Nutzung auf mehreren Geräten und Teamarbeit.

Wird eine UIA auf dem Handy gelöscht, ist ihr verschlüsselter privater Chat
nicht mehr erreichbar. Prüfe das nur mit einer Test-UIA.

## Dokument im persönlichen Gespräch besprechen

1. Öffne bei leerem Entwurf **Lokales Dokument auswählen**. Wähle eine
   erfundene UTF-8-Textdatei mit Umlauten und Zeilenumbrüchen. Öffne nach
   der Rückkehr dieselbe Assistenz und die neuesten Nachrichten zum
   Schreiben. Erst **Zur Prüfung in den Entwurf übernehmen** liest den
   ausgewählten Text. Vergleiche den vollständigen Entwurf vor dem Senden.
2. Sende nach eigener Prüfung. Vergleiche die Nachricht auf dem zweiten
   autorisierten Gerät. Wiederhole mit **Bildreferenz** für JPEG und PNG
   sowie **Dateireferenz** für eine Testdatei. Prüfe Größe und SHA-256
   gegen die Ausgangsdatei. Bei einer Referenz bleiben Name, Pfad, Adresse
   und Dateiinhalt außerhalb des Chats. Ein Modell kann das Bild anhand
   der Referenz allein nicht sehen.
3. Versuche 2.049 Byte als Text, eine Datei über 8 MiB und ein Textdokument
   als Bild. Prüfe den Abbruch ohne gekürzten Inhalt. Wiederhole die
   Auswahl, wechsle vor dem Einfügen die UIA oder das Profil und lass die
   Auswahl fünf Minuten liegen. Keine dieser Aktionen darf eine Nachricht
   senden oder einen fremden Entwurf verändern. Prüfe nach einem
   Prozessneustart den Verlust der nicht übernommenen Auswahl.

## Ausstehende Nachricht beim Modellwechsel

Nutze einen Testserver mit Profilbindung und einem kontrollierten
Verbindungsabbruch nach dem Speichern der Antwort, bevor das Handy sie
bestätigen kann. Das Testwort muss eindeutig sein. Schließe die App und
starte sie erneut. Wiederhole den Versuch mit einem neuen Testwort je Fall.

- Bei unverändertem Modell die Auswahl prüfen und **Nachrichtenstatus prüfen**
  wählen. Erwartet wird genau ein Paar aus Nachricht und Antwort.
- Im zweiten Fall vor dem Neustart das Modell der Server-UIA innerhalb des
  erlaubten Profils wechseln. Der alte Beleg darf unter dem neuen Modell
  keine Bestätigung liefern. Falls die gespeicherte Auswahl blockiert ist,
  auf diesem Testgerät **Gespeicherte Auswahl und Nachrichtenstatus
  verwerfen** wählen. Dabei geht der lokale Nachweis dieser Anfrage verloren.
  Dieselbe UIA neu auswählen und **Neueste Nachrichten lesen**. Das Testwort
  darf im Verlauf nur einmal als eigene Nachricht erscheinen.

In beiden Fällen die Modellaufrufe am Testserver zählen. Die Statusprüfung
darf keinen weiteren Aufruf auslösen. Bei unklarem Status nicht erneut senden.
Ohne kontrollierten Abbruch bleibt dieser Test offen.

## Persona-Version

Wähle bei einer verfügbaren Server-UIA **UIA-Details und Jobstatus →
Persona-Version prüfen**. Mit reinen Chatrechten muss die Version verborgen
und der Chat nutzbar bleiben. Prüfe getrennt mit `ReadPersonaRevision` für
genau dieses Gerät und diese UIA. Vergleiche **Installiertes Original
(Version 0)** oder **Persona-Version** mit der bekannten Testrevision.
Die Prüfung darf keinen Persona-Text anzeigen.

Sperre das Handy während der Abfrage und separat nach der Anzeige. Nach dem
Entsperren oder Wechsel zur gleichnamigen UIA darf kein alter oder verspäteter
Wert erscheinen. Erst erneutes Antippen darf eine Prüfung auslösen.

## Grok 4.6 direkt über xAI

1. Wähle online **Einstellungen → Anbieter auf diesem Gerät → Lokal → API →
   xAI**. Trage unter **Modell-ID oder Deployment-Name** `grok-4.6` ein.
   Nutze einen Testzugang, tippe auf **Prüfen und speichern** und wähle das
   Modell. Auch bei **Lokal** erhält xAI die Anfrage samt Kontext.
2. Fordere im lokalen UIA-Chat eine lange nummerierte Antwort mit Schlusswort
   an. Prüfe Modell und Ende nach Wiederöffnen. Wiederhole mit einer direkt an
   xAI gebundenen Server-UIA. Folge bei Bedarf **Weiterlesen** bis **Ende der
   Nachricht**. Ein kurzer Text allein belegt kein Limit.
3. Prüfe [im Testbuild](PHONE-TEST.md#choose-a-model-on-the-phone-and-check-direct-xai),
   dass für normale Antworten auf beiden direkten Wegen `max_tokens`,
   `max_completion_tokens` und `max_output_tokens` fehlen. Ohne diese
   Beobachtung bleibt die Feldprüfung offen. Anbietergrenzen gelten weiterhin.

## Rückfragen und Freigaben

Teste harmlose Anfragen in gewöhnlichen Chats unter **Lokal** und **Cloud**.
Lass einen zweiten Chat offen. Öffne den ersten erneut, in der Cloud auch nach
Trennen und Wiederverbinden. Wähle bei **Rückfrage des Agenten** die Aktion
**Antworten → Antwort senden**. Der Chat soll genau einmal weiterlaufen.

Öffne zwei Freigabeanfragen über **Prüfen** oder **Liste öffnen**. Wähle für
die erste **Einmal erlauben**, für die zweite **Ablehnen**. Bestätige am
Gerät. Nur die erlaubte Aktion darf einmal laufen. Der zweite Chat bleibt
nutzbar. Ohne Freigaberecht oder bei unvollständiger Liste muss die
Entscheidung gesperrt bleiben. Prüfe bei Bedarf **Neu laden**.

## Optionaler Status-Hub

Nutze ein bereits registriertes Testprofil mit Tor-Chat-Adresse, ohne Hub,
gespeicherte UIA oder offene Nachweise. Prüfe den Chat zuerst ohne Hub. Öffne
**Einstellungen → Verbindung & Profile → Cloud-Verbindung**. Prüfe die
Chat-Adresse, tippe bei bestehender Verbindung auf **Trennen** und warte auf
**Offline**. Das Profil muss erhalten bleiben.

Wähle **Nur Onion** und **Status-Hub aus Datei hinzufügen**. Die private
Hub-JSON muss dafür auf dem Handy liegen. Alternativ **Status-Hub-QR-Code
scannen** wählen und den separat angezeigten Hub-Code verwenden. Brich einmal
ab und prüfe, ob das Profil unverändert ist. Vergleiche beim zweiten Versuch
im Dialog **Status-Hub prüfen** die Chat-Adresse sowie über einen zweiten
vertrauenswürdigen Kanal Hub-Adresse, Knoten-ID und Fingerabdruck. Wähle erst
danach **Angaben stimmen, speichern**.

Beide Tor-Adressen müssen lesbar sein, die Chat-Adresse unverändert. Tippe auf
**Verbinden** und im berechtigten Cloud-Chat auf **Chat-Einstellungen →
Host-Status verifizieren**. Prüfe nach Erfolg und erneutem Verbinden, dass
die Bestätigung erloschen ist. Bei Hub-Ausfall bleibt der Chat über Onion
nutzbar. Ein Wechsel zu direkter IP darf nicht stattfinden.

## Shell, Dateien und Bedienbarkeit

- Öffne neben dem Chat **Shell** mit einem freigegebenen Testterminal.
  Prüfe nummerierte Zeilen, Scrollen und Drehen. Nutze bei Bedarf **Terminal
  erneut verbinden**. Unbestätigte Eingaben dürfen sich nicht wiederholen.
- Öffne **Dateien → Freigegebene Ordner**. Wähle eine Testdatei und brich
  **Speichern unter…** ab. Nach Entzug der Freigabe und **Neu laden** darf
  kein neuer Download dieser Datei möglich sein.
- Wähle unter **Einstellungen → Darstellung → App-Sprache** jeweils
  **Deutsch**, **English**, **Français** und **Español**, dann **Übernehmen**.
  Prüfe UIA-Auswahl, Persona-Meldungen und Freigaben mit TalkBack, großer
  Schrift und schmalem Display. Quelle, Nummer, Name und Aktion müssen
  unterscheidbar und erreichbar sein. Melde abgeschnittene oder unübersetzte
  Bedienelemente je Sprache. Chattexte müssen unverändert bleiben.
