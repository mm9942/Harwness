# Beta 81: weitere Prüfungen

Diese Liste gehört zur [Anleitung für Beta 81](PHONE-TEST-BETA-81-DE.md). Mach
die zuerst. Hier gibt es keine Zeitvorgabe: Such dir aus, was du brauchst.
Auch diese Liste sagt nicht, dass etwas schon bestanden ist.

Schreib wieder **bestanden**, **Fehler** oder **nicht geprüft** auf. Nimm nur
erfundene Inhalte und eigene Testordner, Testchats und Testprojekte.

„Assistentenseite“ heißt hier immer: **Cloud → Menü → Name deines
Assistenten**. Dort liegen die Knöpfe über den Nachrichten. Rolle also nach
oben.

**Fehlt ein Knopf**, bietet dein Server die Funktion nicht an oder sie ist für
dieses Handy nicht freigegeben. Notiere dann: nicht geprüft.

## Was vorher nötig ist

| Funktion | Server auf gleichem Stand nötig | Vorher einschalten |
|---|---|---|
| Normaler Chat, Stoppen, wartende Nachrichten | ja, bei **Lokal** nicht | nichts |
| Assistent auf dem Handy | nein | nichts |
| Terminal | ja | eigene Erlaubnis für das Terminal |
| Dateien | ja | Ordner freigeben, Schreiben gesondert erlauben |
| Ziele | ja | Planungsfreigabe mit `--plan --access edit --new-plans` |
| Recherchethemen | ja | `harw uia notebook share` |
| Beobachtungen | ja | Freigabe für dieses Handy |
| Kontaktregeln, Themen, täglicher Rückblick | ja | Kontaktfreigabe, zum Einschalten mit `manage`. Der Rückblick ist aus. |
| Vorschläge | ja | zum Ansehen das Recht, das Gespräch zu lesen, zum Entscheiden das Recht zu senden |
| Werkzeuge des Assistenten | ja | jede Art einzeln unter **Limits und Modelle**, am Anfang sind alle aus |
| Mehrere Unterhaltungen | ja | nichts |
| Projekte mit eigenem Gedächtnis | ja | nichts |

Steht bei den Zielen „Dieses Gerät darf noch keine Ziele anlegen. Bestätige
die Planungsfreigabe auf dem Server erneut mit --new-plans.“, dann stammt
deine Freigabe von früher und galt nur für Pläne. Die genauen Befehle stehen
unter [Gesonderte
Freigaben](../docs/setup/personal-uia-chat.md#gesonderte-freigaben-für-persönliche-daten-und-aktionen).

Schalte nur frei, was du gerade prüfst.

## 1 Ziele

1. Tippe auf der Assistentenseite auf **Eigener Zielentwurf**.
   Danach siehst du: „Du hast noch keinen Zielentwurf.“ oder deinen Entwurf.
2. Tippe auf **Zielentwurf anlegen**. Gib bei **Ziel** „Garten planen Test“
   ein, wähle eine Priorität und eine Frist und füge unter
   **Erfolgskriterien** eines hinzu.
   Danach siehst du: deine Angaben im Formular.
3. Tippe auf **Vorschau anfordern** und lies sie. Tippe auf **Änderung
   prüfen** und dann auf **Änderung bestätigen**.
   Danach siehst du: „Änderung bestätigt“ und eine Versionsnummer.
4. Tippe auf **Neu laden** und dann auf **Zum aktuellen Ziel machen**.
   Danach siehst du: eine zweite Vorschau. Sie nennt auch das Ziel, das
   ersetzt würde. Hast du ein echtes Ziel, das bleiben soll, brich hier ab.
5. Tippe auf **Änderung prüfen** und dann auf **Änderung bestätigen**.
   Danach siehst du: „Der Entwurf ist jetzt das aktuelle Ziel · Version …“.

Ein Ziel, eine Frist oder eine Abhängigkeit startet nichts. Beginnt danach von
selbst eine Arbeit, ist das ein Fehler.

## 2 Beobachtungen

1. Tippe auf der Assistentenseite auf **Beobachtungen**.
   Danach siehst du: deine Liste oder „Beobachtungen sind für dieses Gerät
   nicht freigegeben.“ Dann notiere: nicht geprüft.
2. Tippe auf **Neue Beobachtung**. Wähle bei **Was soll beobachtet werden?**
   eine **Sitzung** und dann deinen Testchat. Wähle etwas bei **Was soll
   gemeldet werden?** und bei **Spätestens beenden nach** einen Tag.
   Danach siehst du: den Knopf **Prüfen**.
3. Tippe auf **Prüfen** und dann **Bestätigen**.
   Danach siehst du: „Die Beobachtung wurde angelegt.“
4. Löse im Testchat das gewählte Ereignis aus.
   Danach siehst du: nach einer Weile eine Meldung deines Assistenten.
5. Geh zur Liste, tippe auf **Diese Beobachtung beenden** und bestätige.
   Danach siehst du: „Die Beobachtung wurde beendet.“
6. Tippe auf **Zur Liste**. Sieh darunter nach, ob Entscheidungen nach einem
   Ereignis „Ausgeschaltet“ sind. Einschalten ist freiwillig. Tippe dafür auf
   **Entscheidungen einschalten**. Leg fest, wie viele es am Tag höchstens
   sein dürfen und wann Ruhezeit ist. Tippe auf **Diese Grenzen prüfen**.
   Danach siehst du: das Modell und die Grenzen. Noch ist nichts
   eingeschaltet. Das passiert erst mit **Mit diesen Grenzen einschalten**.
   Ausschalten geht an derselben Stelle mit **Entscheidungen ausschalten** und
   dann **Jetzt ausschalten**.

Anderer Weg: Tippe oben rechts auf das Zeichen für **Zeigen, was gerade
läuft** und bei einem Chat auf **Beobachtung prüfen**. Dafür musst du vorher
einen Assistenten dieses Servers geöffnet haben. Etwas auf einem anderen
Server zu beobachten geht nur, wenn beide Server eine geschützte Verbindung
miteinander haben.

## 3 Recherchethemen

1. Tippe auf der Assistentenseite auf **Recherchethemen** und dann **Neues
   Thema**.
   Danach siehst du: Felder für **Titel**, **Ziel** und **Fragen**.
2. Füll sie mit etwas Erfundenem. Tippe auf **Änderung prüfen** und dann
   **Änderung speichern**.
   Danach siehst du: „Gespeichert.“
3. Tippe auf **Zur Liste**, beim Thema auf **Thema öffnen** und dann auf
   **Thema pausieren**. Bestätige mit **Änderung speichern**.
   Danach siehst du: „Gespeichert.“ In der Liste steht „Zustand: pausiert“.
4. Probiere genauso **Thema fortsetzen**, **Thema schließen** und **Thema
   wieder öffnen**. Bestätige jedes Mal mit **Änderung speichern**. Ein
   geschlossenes Thema findest du in der Liste erst, wenn du **Auch
   geschlossene Themen zeigen** ankreuzt.
   Danach siehst du: in der Liste jedes Mal den neuen Zustand.

Ein Thema startet nichts und erlaubt keinen Zugriff aufs Internet.

## 4 Täglicher Rückblick

1. Tippe auf der Assistentenseite auf **Kontaktregeln**. Das ist ein anderer
   Knopf als **Kontakt und Ruhezeiten**. Tippe im Fenster auf **Themen und
   täglicher Rückblick**.
   Danach siehst du: „Täglicher Rückblick: aus“.
2. Lies, welches Modell bei „Modell für den Rückblick“ steht. Es bekommt deine
   neuen Nachrichten aus dem Hauptgespräch und den benannten Gesprächen.
   Danach siehst du: darunter einen Knopf „Täglich ab … zurückblicken“ mit
   einer Uhrzeit früh am Morgen. Es gilt die Zeitzone des Handys.
3. Tippe darauf und lies den Text unter „Mehr Kontakt erlauben?“. Tippe nur,
   wenn du das willst, auf **Erlauben**. Sonst tippe auf **Verwerfen**.
   Danach siehst du: „Die Kontaktregeln wurden geändert.“
4. Tippe auf **Aktualisieren** und wieder auf **Themen und täglicher
   Rückblick**.
   Danach siehst du: „Täglicher Rückblick: ab“ mit Uhrzeit und Zeitzone.
5. Sieh am nächsten Tag nach.
   Danach siehst du: vielleicht eine Zusammenfassung. Gab es nichts Neues,
   kann sie fehlen.
6. Zum Ausschalten öffne wieder **Kontaktregeln → Themen und täglicher
   Rückblick**. Tippe auf **Täglichen Rückblick ausschalten** und dann auf
   **Übernehmen**.
   Danach siehst du: „Die Kontaktregeln wurden geändert.“ Was der Rückblick
   für sich notiert hat, wird dabei gelöscht.
7. Tippe auf **Aktualisieren** und wieder auf **Themen und täglicher
   Rückblick**.
   Danach siehst du: „Täglicher Rückblick: aus“.

Hat ein anderes Gerät den Rückblick eingeschaltet, steht das dort.

## 5 Vorschläge

Feste Formulierungen erkennt der Server ohne weiteren Schalter. Für frei
formulierte Wünsche schaltest du unter **Limits und Modelle** zuerst
„Werkzeug: Vorschläge machen“ ein.

1. Schreib in der Hauptunterhaltung: „Erinnere mich morgen um 9:00 Uhr daran,
   die Einkaufsliste zu prüfen“.
   Danach siehst du: unter der Nachricht einen Vorschlag. Sieh in den
   Erinnerungen nach: Es ist noch nichts angelegt.
2. Tippe auf **Prüfen und bestätigen**.
   Danach siehst du: ein Fenster, das genau sagt, was passieren wird. Fehlt
   dem Handy das Recht für Erinnerungen, steht dort der Grund.
3. Tippe einmal auf **Diesen Vorschlag jetzt bestätigen**.
   Danach siehst du: „Die Änderung ist eingetragen.“ In den Erinnerungen steht
   genau ein Eintrag.
4. Löse einen weiteren Vorschlag aus und tippe auf **Verwerfen**. Probiere bei
   einem anderen **Ändern**.
   Danach siehst du: Ein verworfener Vorschlag ändert nichts. Bei **Ändern**
   schreibst du deinen Wunsch als neue Nachricht.
5. Bestätigst du etwas und es hat noch nicht begonnen, geht auch
   **Zurückziehen**.
   Danach siehst du: „Zurückgezogen, bevor es begonnen hat.“
6. Schreib denselben Satz in einem Projekt mit eigenem Gedächtnis.
   Danach siehst du: keinen Vorschlag. Das ist richtig so.

Ist das Ergebnis unklar, tippe auf **Stand prüfen**. Bestätige nicht noch
einmal. Mehr dazu:
[Vorschläge](../docs/setup/personal-uia-chat.md#vorschläge-unter-einer-nachricht).

## 6 Mehrere Unterhaltungen

1. Tippe auf der Assistentenseite auf **Unterhaltungen** und lege mit **Neue
   Unterhaltung** zwei an.
   Danach siehst du: oben den Namen des Assistenten und den der Unterhaltung.
2. Schreib in jede etwas anderes und wechsle hin und her.
   Danach siehst du: Die Verläufe bleiben getrennt.
3. Tippe bei einer auf **Umbenennen**, dann bei ihr auf **Archivieren** und
   bestätige.
   Danach siehst du: Sie ist aus der Liste verschwunden. Gelöscht wird nichts.
4. Schalte **Archivierte Unterhaltungen anzeigen** ein und tippe auf
   **Zurückholen**.
   Danach siehst du: Sie ist wieder da.
5. Geh zurück zu **Hauptunterhaltung**.
   Danach siehst du: dein bisheriges Gespräch.

Benannte Unterhaltungen nehmen noch keine Dateien an und nutzen noch keine
Werkzeuge. Höchstens 64 sind möglich, archivierte zählen mit.

## 7 Erinnerungen, Notizen und Gemerktes

1. Lege unter **Notizen und Zeitpläne** auf der Assistentenseite eine kurze
   Testnotiz an.
   Danach siehst du: die Notiz in der Liste.
2. Öffne sie und tippe auf **Verknüpfung hinzufügen**.
   Danach siehst du: eine Auswahl dessen, womit du sie verbinden kannst.
3. Tippe auf **Erinnerungen und Termine verwalten** und dort auf **Anlegen,
   ändern oder fortsetzen**. Lege aus der Notiz eine Erinnerung an.
   Danach siehst du: den nächsten Termin.
4. Tippe bei ihr auf **Jetzt ausführen** und bestätige.
   Danach siehst du: eine zusätzliche Ausführung. Der reguläre Termin bleibt.
5. Tippe in der Hauptunterhaltung unter einer Nachricht auf **Merken** und
   speichere.
   Danach siehst du: den Eintrag unter **Gemerkte Nachrichten**.
6. Tippe dort auf **Rückgängig machen** und bestätige.
   Danach siehst du: Der Eintrag ist wieder aus dem Gedächtnis entfernt.
7. Öffne **Was deine UIA gelernt hat**.
   Danach siehst du: was gelernt wurde und woher es stammt, oder dass nichts
   gelernt wurde.

## 8 Werkzeuge des Assistenten

1. Tippe auf der Assistentenseite auf **Limits und Modelle**.
   Danach siehst du: mehrere Zeilen, die mit „Werkzeug:“ beginnen. Am Anfang
   sind alle aus.
2. Schalte nur eine ein, zum Beispiel „Werkzeug: eigene Arbeit ansehen“, und
   tippe auf **Änderung speichern**.
   Danach siehst du: Sie ist an.
3. Frag in der Hauptunterhaltung: „Welche Aufträge laufen gerade bei dir?“
   Danach siehst du: eine Antwort aus dem echten Stand.
4. Schalte das Werkzeug wieder aus und speichere.
   Danach siehst du: Es ist aus.

Bereitet der Assistent eine Aktion vor, etwa in einem anderen Chat oder an
einer Datei, zeigt der Server eine Vorschau und einen Code. Es passiert erst
etwas, wenn du mit einer neuen Nachricht antwortest, die nur aus `ok` und
diesem Code besteht. Mach das nur bei Testinhalten. Mehr dazu:
[Werkzeuge](../docs/setup/personal-uia-chat.md#werkzeuge-im-gespräch).

## 9 Projekte des Assistenten auf dem Server

1. Tippe auf der Assistentenseite oben auf **Projekte** und dann **Neues
   Projekt**. Nenn es „Test Balkon“, wähle **Eigenes getrenntes Gedächtnis**,
   tippe auf **Erst prüfen** und **Bestätigen**.
   Danach siehst du: Das Projekt wurde angelegt.
2. Öffne es über **Projekte** und schreib etwas Erfundenes hinein.
   Danach siehst du: Das Gespräch gehört zu diesem Projekt.
3. Tippe auf **Gedächtnis einstellen**.
   Danach siehst du: was dieses Projekt lesen darf. Ändern musst du nichts.
4. Tippe auf **Projekt verlassen** und frag nach dem erfundenen Inhalt.
   Danach siehst du: Außerhalb des Projekts ist er nicht bekannt.
5. Nur mit diesem Testprojekt: Öffne **Gedächtnis einstellen** und tippe auf
   **Dieses Gedächtnis löschen**. Gib den genauen Projektnamen ein. Lass „Auch
   die Chats dieses Projekts löschen“ aus. Tippe auf **Erst prüfen** und
   **Bestätigen**.
   Danach siehst du: Das Gedächtnis ist gelöscht. Der Chat bleibt lesbar.
6. Tippe unter **Projekte** auf **Mit leerem Gedächtnis beginnen**.
   Danach siehst du: Du kannst wieder schreiben. Der Assistent kennt den alten
   Inhalt nicht mehr.

Auch für Projekte auf der Startseite gibt es diese Seite. Tippe dort beim
Projekt auf das Zahnrad (**Gedächtnis von <Projekt>**). Nach dem Löschen sagt
dir die App, wie es für dieses Projekt weitergeht. Das ist nicht überall
gleich.

## 10 Anhänge beim Assistenten

1. Tippe in der Hauptunterhaltung auf **Anhängen** und wähle **Fotos**.
   Danach siehst du: das Bild an der Nachricht und wohin es beim Senden geht.
2. Schreib einen kurzen Text dazu und sende.
   Danach siehst du: eine Antwort zum Bild.
3. Mach dasselbe mit **Dateien** und einer kleinen Textdatei.
   Danach siehst du: eine Antwort zum Inhalt.
4. Wähle **Aus der privaten Library**.
   Danach siehst du: einen Hinweis, dass du die Library selbst öffnest und
   dort das Teilen wählst. Dieser Chat kann sie nicht lesen.

Hier gelten Grenzen des Servers für Größe und Anzahl. Wird etwas abgelehnt,
muss der Grund dastehen.

## 11 Bilder und Dateien im normalen Chat

1. Wähle ein Modell, das keine Bilder kann, und sende ein Bild.
   Danach siehst du: die Warnung mit **Anderes Modell wählen** und **Trotzdem
   senden**.
2. Tippe auf **Trotzdem senden**. Lehnt der Anbieter ab, tippe auf **Nachricht
   mit Bildern zurückholen**.
   Danach siehst du: Text und Bilder sind wieder im Entwurf.
3. Häng sehr viele große Bilder an.
   Danach siehst du: entweder alle oder einen Hinweis, wie viele der Speicher
   der App zugelassen hat. Schon angehängte Bilder bleiben.
4. Häng gewöhnliche Dateien an.
   Danach siehst du: Bei 16 je Nachricht ist Schluss. Das gilt nur für
   Dateien, nicht für Bilder.

## 12 Dateien auf dem Server, mehr

Nimm dafür einen Testordner, in dem du ändern darfst.

1. Tippe auf **+ Hinzufügen** und dann **Dateien hochladen** oder **Ordner
   hochladen**.
   Danach siehst du: Der Fortschritt steht unter **Übertragungen**.
2. Leg die App während einer größeren Übertragung in den Hintergrund.
   Danach siehst du: Sie läuft weiter, oder die App sagt, worauf sie wartet.
3. Schalte unter **Übertragungen** den Schalter **Nur über WLAN** ein und das
   WLAN aus.
   Danach siehst du: „Wartet auf WLAN“. Mit WLAN geht es weiter.
4. Tippe bei einer Testdatei auf die drei Punkte und probiere **Umbenennen**,
   **Verschieben** und **Speichern unter…**.
   Danach siehst du: jedes Mal das Ergebnis. Vorhandenes wird nicht
   überschrieben.
5. Hast du zwei Server mit Schreiberlaubnis, probiere **Auf ein anderes Gerät
   kopieren**.
   Danach siehst du: die Datei an beiden Orten.
6. Tippe im Ordner oben auf die Lupe (**Suchen**).
   Danach siehst du: Treffer oder „Nichts gefunden.“
7. Tippe oben auf das Terminal-Zeichen (**Terminal hier öffnen**).
   Danach siehst du: ein Terminal, das in diesem Ordner beginnt. Fehlt die
   Erlaubnis, steht das dort.

## 13 Terminal, mehr

1. Öffne über **+** eine neue Sitzung. Sind mehrere Hosts oder Profile
   verfügbar, tippe auf den zweiten Eintrag. Bei langsamer Verbindung steht
   **Verbinde…** mit dem Namen direkt in dieser Zeile. Tippe erneut darauf und
   prüfe, dass nur ein Tab entsteht. Probiere das auch über **Quellen** mit
   einem Terminalprofil nach der Bestätigung.
2. Öffne insgesamt vier Tabs mit langen Namen. Wische auf dem Telefon zum
   letzten Tab und halte ihn gedrückt. Das Menü muss diesen Tab nennen.
   **Quellen** und **+** bleiben auf dem Bildschirm. Im sehr schmalen
   geteilten Fenster kannst du die gesamte Leiste verschieben. Versuche
   dann, einen fünften Tab zu öffnen. Harw meldet „Vier Terminal-Tabs sind
   offen.“ und lässt die vier Sitzungen unverändert.
3. Schalte kurz den Flugmodus ein und wieder aus. Tippe dann auf **Terminal
   erneut verbinden**.
   Danach siehst du: denselben Stand wie vorher. Getipptes geht nicht doppelt
   hinaus.
4. Halte einen inaktiven Tab gedrückt. Das Menü nennt genau diesen Tab.
   Schließe das Menü wieder. Der vorher aktive Tab ist weiterhin ausgewählt.
5. Halte zum Schluss jeden Testtab gedrückt. Wähle **Terminal beenden** und
   bestätige mit **Dieses Terminal beenden**. Prüfe, dass die Tabs verschwinden.

Steht dort „Das Ende ist nicht bestätigt. Die Sitzung läuft möglicherweise
noch.“, dann schließt **Nur Ansicht schließen** nur den Tab. Sieh später nach,
ob die Sitzung noch läuft.

## 14 Sicherheit

1. Öffne **Menü → Einstellungen** und tippe im Bereich **Schutz des Servers**
   auf **Assistent zuweisen**.
   Danach siehst du: welcher Assistent die Meldungen begleitet, oder dass das
   nicht freigegeben ist. Er erklärt und empfiehlt, aber er erlaubt nichts.
2. Öffne **DoD → Posteingang** und lies eine offene Frage. Gibt es keine,
   notiere: nicht geprüft.
   Danach siehst du: die Antworten **Diesen Fall erlauben**, **Als niedrig
   behandeln** und **Normal prüfen**. Vor dem Senden fragt die App nach.
3. Antworte nur, wenn du den Fall kennst. Bist du unsicher, antworte gar
   nicht.
   Danach siehst du: Die Frage ist beantwortet.

Ist unklar, ob deine Antwort angekommen ist, tippe auf **Nachsehen, was
passiert ist**. Die App sendet sie nicht noch einmal.

## 15 Freigaben, mehr

1. Tippe auf der Assistentenseite auf **Offene Freigaben**.
   Danach siehst du: „Nichts wartet auf deine Antwort.“ oder die offenen
   Fragen seiner Aufträge.
2. Wartet dort ein Testauftrag, lies die Frage und tippe auf **Freigeben…**
   oder **Ablehnen…**. Beides wirkt wirklich. Ablehnen beendet den Auftrag.
   Danach siehst du: noch eine Rückfrage und dann das Ergebnis.
3. Hast du zwei Eigentümergeräte, öffne dieselbe Testanfrage auf beiden und
   entscheide auf beiden.
   Danach siehst du: Nur eine Entscheidung zählt. Das andere Gerät sagt, dass
   schon entschieden ist.
4. Zweites Handy anmelden: Tippe auf dem Eigentümergerät unter **Einstellungen
   → Cloud-Verbindung → Geräte und Freigaben** auf **Gerät hinzufügen**. Tippe
   auf dem neuen Handy auf der Verbindungsseite auf **Mit einem
   Eigentümergerät verbinden**.
   Danach siehst du: auf beiden denselben Prüfcode. Ist er verschieden, brich
   ab.

Entscheide keine fremde Anfrage, nur um hier weiterzukommen.

## 16 Diagnose, mehr

Alles hier liegt unter **Menü → Einstellungen → Ferndiagnose**.

1. Öffne den Server in der Liste und wähle bei **Sitzung auf diesem Server
   prüfen** einen Testchat.
   Danach siehst du: seinen Zustand und worauf er vielleicht wartet, aber
   keinen Text aus dem Chat.
2. Tippe auf **Liveansicht starten** und schreib auf einem anderen Gerät in
   den Testchat.
   Danach siehst du: neue Schritte. Beende die Ansicht wieder.
3. Tippe in der Geräteliste auf **Telefon und Server vergleichen**. Dafür muss
   ein Handy seine Diagnose freigegeben haben.
   Danach siehst du: ob es am Handy, an der Verbindung oder am Server hängt,
   oder dass es dafür noch zu wenig weiß.
4. Tippe auf **Diagnosedatei vorbereiten**.
   Danach siehst du: die ganze Datei. Gespeichert wird erst, wenn du einen Ort
   wählst.
5. Hast du ein zweites eigenes Gerät, wähle es bei „Dauerhafter Zugriff für
   meine Geräte“ aus und tippe auf **Erlauben, bis ich es beende**.
   Danach siehst du: mit welchem Gerät du die Diagnose teilst.
6. Beende das wieder mit **Zugriff beenden**, eine kurze Freigabe mit
   **Freigabe beenden**.
   Danach siehst du: Das andere Gerät kann nichts mehr lesen.

**Runde stoppen** ändert wirklich etwas: Es bricht die laufende Antwort ab.
Tippe nur bei einem Testchat darauf.

## 17 Störungen

Mach das mit einem Testchat, einmal normal und einmal beim Assistenten.

1. Schalte während einer Antwort den Flugmodus ein und nach einer Minute aus.
2. Sperre das Handy während einer Antwort und entsperre es wieder.
3. Schließ die App, während eine Nachricht wartet, und öffne sie neu.
4. Öffne die App, während der Server nicht erreichbar ist. Nimm dafür den
   Flugmodus. Halte keinen Server an, den andere brauchen.
5. Entziehe einem Testhandy auf dem Server eine einzelne Freigabe und öffne
   die Funktion noch einmal.

Danach siehst du bei jedem Schritt: einen klaren Text, was los ist. Keine
Nachricht kommt doppelt an. Es öffnet sich kein anderer Assistent als Ersatz.
Beim Assistenten auf dem Handy sind wartende Nachrichten nach dem Sperren weg.
Das ist so gewollt.

## 18 Weiteres

1. Tippe auf der Startseite auf **Menü → Temporärer Chat** und schreib etwas.
   Danach siehst du: eine Antwort. Nach dem Beenden steht der Chat in keiner
   Liste. Er nutzt keine Erinnerungen, außer du fügst selbst eine hinzu.
2. Öffne **Menü → Einstellungen → Wissen & Planung**.
   Danach siehst du: **Gedächtnis auf diesem Handy**. Dort kannst du eine
   Erinnerung anlegen, ändern und löschen.
3. Öffne **Menü → Einstellungen → Systemeinrichtung** und tippe auf **Mit
   meiner UIA einrichten**. Hast du einen Assistenten auf dem Handy und einen
   auf dem Server, gibt es dafür zwei Knöpfe.
   Danach siehst du: den Chat deines Assistenten mit einer fertigen Frage im
   Textfeld. Sie wird nicht von selbst gesendet.
4. Schalte auf der Assistentenseite **Ohne Verbindung lesen** ein. Das ist am
   Anfang aus. Öffne die Seite danach im Flugmodus.
   Danach siehst du: die neuesten Nachrichten, als gespeicherte Kopie
   markiert. Du kannst nur lesen.
5. Tippe dort auf **Ausschalten und Kopie löschen**.
   Danach siehst du: Die Kopie ist weg.

## 19 Modellwahl und Gedächtnis der persönlichen UIA

Benutze ein Testprofil mit erfundenen Nachrichten. Ein externer Anbieter
kann die freigegebenen Auszüge sehen. In Arbeitschats auf dem Server kann
Harw nur die Person feststellen, die den Chat eröffnet hat. Andere Personen
können dort ebenfalls geschrieben haben.

1. Wähle im privaten Chat der UIA ein Modell. Schließe den Chat, öffne ihn
   wieder und prüfe den Modellnamen. Ein gespeichertes API-Modell kann
   noch auf deine Freigabe für diesen Raum warten. Prüfe das angezeigte
   Ziel. Du solltest den Modellnamen dazu kein zweites Mal eingeben müssen.
2. Schreib im lokalen Testchat „Ich bevorzuge grünen Tee. Ich mag Schach.“ und auf dem
   Server „Ich spreche Spanisch.“ Verwende in einem Projekt und in einem
   Chat ohne Gedächtnis jeweils eine andere Vorliebe.
3. Öffne unter **Lokal** bei der entsperrten UIA **Gedächtnis → Gedächtnis
   anreichern**. Prüfe Modell und Auszüge. Nur freigegebene lokale Chats
   kommen infrage, auch aus dem Archiv. Wähle einen Auszug ab und brich
   vor dem Senden ab. Die gespeicherten Einträge müssen gleich bleiben.
4. Starte die Prüfung erneut. Bestätige das Ziel nur, wenn du die
   markierten Auszüge dorthin schicken möchtest. Nach der Prüfung wählst
   du selbst aus, welche Vorschläge du mit **Auswahl speichern** übernimmst.
5. Öffne unter **Cloud** bei der UIA **Gedächtnis und Quellen**. Wähle
   **Gedächtnis anreichern**. Prüfe Server, privaten Speicherbereich,
   Anbieter und Modell. Nach deiner Bestätigung zeigt **Fortschritt
   abrufen** den Stand desselben Laufs. Mit **Vorschläge prüfen** entscheidest
   du über die Einträge. Auch bei automatischem Lernen wartet diese Auswahl
   auf deine Entscheidung.
6. Lass einen Cloud-Vorschlag offen und schließe seinen ursprünglichen Chat
   vom Lernen aus. Lade die Liste neu. Der Vorschlag darf nicht mehr
   erscheinen. Auch aus einer zuvor geöffneten Ansicht darfst du ihn
   jetzt nicht mehr speichern, selbst wenn du seinen Wortlaut änderst.
   Ein anderer Chat mit demselben Satz ändert daran nichts.
7. Öffne die Vorschläge bei langsamer Verbindung. Wechsle während des Ladens
   in eine andere Unterhaltung und wieder zurück. Die verspätete Antwort
   darf die aktuelle Liste nicht ersetzen.
8. Füge einem normalen lokalen Chat ein Testbild hinzu. Wechsle das Modell
   in einem zweiten Fenster. Der neue Modellname und das Ziel für das Bild
   müssen zusammenpassen. Ändert sich das Modell während der Prüfung beim
   Senden, muss das Bild im Entwurf bleiben.
9. Öffne den allgemeinen Cloud-Assistenten mit demselben Profil in zwei
   Fenstern. Wähle im zweiten Fenster ein anderes Modell. Das erste Fenster
   soll die neue Auswahl anzeigen und einen noch offenen Auswahldialog
   schließen. Wechsle im zweiten Fenster wieder zum Standardmodell.
   Prüfe beide Fenster und öffne den Chat erneut. Ein anderes Serverprofil
   muss seine eigene Auswahl behalten.
10. Lass in beiden Fenstern dieselbe leere Warteschlange anzeigen. Stelle
    in einem Fenster eine Testnachricht an, während der Assistent noch
    antwortet. Versuche im zweiten Fenster, eine andere Nachricht anzustellen.
    Der zweite Text muss im Eingabefeld bleiben. Tippe auf **Wartende
    Nachrichten neu laden**. Prüfe, dass die erste Nachricht erhalten ist
    und das zweite Fenster nichts von selbst sendet.
11. Bietet das Test-Gateway bei zwei Anbietern ein Modell mit derselben ID
    an, wähle im allgemeinen Cloud-Assistenten etwa `A/m`. Öffne den Chat
    erneut. Auch wenn `B/m` jetzt zuerst erscheint, muss `A/m` ausgewählt
    bleiben. Fehlt `A/m` in der Freigabeliste des Gateways, darfst du erst
    nach einer neuen Auswahl wieder senden.
12. Öffne den allgemeinen Cloud-Assistenten mit zwei wiederhergestellten,
    pausierten Nachrichten. Wähle `A/m` und einen früheren Austausch.
    Sende die pausierten Nachrichten. Wechsle während der ersten Antwort
    auf `B/m` und ändere die Auswahl. Die zweite Nachricht muss weiterhin
    `A/m` und die ursprüngliche Auswahl zeigen. Fehlt der Austausch vor
    dem Versand, muss die Nachricht auf deine Entscheidung warten.
    Beim Gateway-Standard legt der Server das Modell erst beim Versand fest.
13. Öffne in zwei Fenstern dieselbe Liste mit einer Nachricht, deren
    Zustellung unklar ist. Entferne sie im ersten Fenster. Tippe im zweiten
    auf **Als neue Nachricht verwenden**. Das Eingabefeld muss leer bleiben.
    Lade die Liste neu und prüfe, dass die Nachricht verschwunden ist.
14. Lass eine Nachricht im Cloud-Assistenten warten. Entziehe mit einem
    Testprofil den Zugriff und aktualisiere den Status im anderen Fenster.
    Die wartende Nachricht darf auch nach einer erneuten Freigabe nicht
    zurückkehren. Die Warteliste eines anderen Chats muss erhalten bleiben.
    Kann das Handy die Löschung nicht bestätigen, bietet es die Löschung
    erneut an, ohne den privaten Text anzuzeigen.
15. Öffne den allgemeinen oder geteilten Cloud-Assistenten, während der
    Server nicht erreichbar ist. Bis zur Bestätigung des Zugriffs erklärt
    ein kurzer Hinweis, warum die Texte gerade ausgeblendet sind. Er darf
    weder den Inhalt noch die Anzahl der Nachrichten verraten. Stelle die
    Verbindung wieder her und aktualisiere den Status.
16. Falls **Als neue Nachricht verwenden** scheitert und sich der Text
    auch nicht zurück in die Warteliste schreiben lässt, bleib im Chat.
    Wähle **Nachricht kopieren** und sichere den Text an einem privaten Ort.
    Das Neuladen der Liste muss die Kopie erhalten, bis der ursprüngliche
    Text dort wieder erscheint oder du **Kopie verwerfen** wählst. Die
    Kopie geht beim Verlassen des Chats oder beim Verlust des Zugriffs verloren.

17. Markiere einen lokalen Vorschlag und ändere das Gedächtnis desselben
    Assistenten in einem zweiten Fenster. Speichere die erste Auswahl.
    Bei einem Konflikt bleiben die Markierungen sichtbar. Geh zurück und
    prüfe die Einträge. Harw darf den Schreibversuch nicht wiederholen.
18. Öffne die Cloud-Vorschau zweimal für denselben Assistenten und dasselbe
    Gerät. Nur die jüngste Bestätigung darf das Modell starten. Ändere
    danach das Modellziel. Die alte Vorschau darf keinen Auftrag mehr
    auslösen. Bei deaktivierter Gedächtniserfassung muss bereits die
    Vorschau abgelehnt werden.
19. Öffne im privaten Chat einer lokalen UIA die Bestätigung für ein
    Anbietermodell. Lass sie offen und wähle für dieselbe UIA im zweiten
    Fenster ein anderes Modell. Der alte Dialog muss verschwinden. Prüfe
    beide Fenster nach erneutem Öffnen. Wiederhole den Versuch mit der
    Modellauswahl in den Assistenteneinstellungen als erstem Fenster.

**Vor einem Serverupdate** sollte die Person, die den Server betreibt, eine
Sicherung anlegen. Neue Cloud-Vorschläge enthalten im verschlüsselten
Speicher einen Verweis auf ihre Quelle. Solange solche Vorschläge dort
liegen, kann eine ältere Serverversion den Speicher nicht öffnen.

**Vor dem Wechsel zurück** mit der neuen Version noch einmal sichern.
Die erste Sicherung enthält keine späteren Einträge oder Änderungen.
Die frische Sicherung zuerst in einem getrennten, privaten Verzeichnis
wiederherstellen und dort mit der vorgesehenen Serverversion prüfen.
Offene Vorschläge, Freigaben und abgeleitete Einträge werden beim Sichern
entfernt. Freigaben musst du nach der Wiederherstellung neu erteilen.

Frühere Testversionen haben bei der manuellen Prüfung keinen Verweis
auf die Quelle gespeichert. Ihre offenen Vorschläge laufen beim Update ab.
Für neue Vorschläge kannst du die Prüfung erneut starten. Schon gespeicherte
Erinnerungen bleiben beim Update erhalten.

Bei der Schnellprüfung erhält das Modell bis zu 24 vorab ausgewählte Auszüge. Es
kann auch keine passenden Angaben finden. Ältere UIA-Beiträge auf dem
Server ohne nachweisbare Lernfreigabe bleiben außen vor. Prüfe in beiden
Ansichten, dass weder Projekttexte noch ausgeschlossene Nachrichten oder
Texte von der jeweils anderen Seite in den Vorschlägen auftauchen.

## 20 Erweiterte Gedächtnisprüfung

Für diese Prüfung brauchst du den Android-Folgestand zu #184. In der Cloud
muss auch der ausgewählte Server die erweiterte Prüfung anbieten. Ein
älterer Server mit Schnellprüfung soll diese weiterhin anbieten.

1. Öffne bei der persönlichen UIA **Gedächtnis anreichern**. Wähle lokal
   **Weitere Formulierungen prüfen** oder in der Cloud **Breitere
   Chat-Prüfung**. Kontrolliere den Raum, das Modell und gegebenenfalls
   den Server und die Anbieteradresse. Brich vor der Bestätigung ab. Dabei
   darf keine Anfrage an das Modell gehen.
2. Wähle lokal einen externen Anbieter. Zu Beginn ist kein Auszug markiert.
   Markiere einige erfundene Aussagen, prüfe die Zahl der Anfragen und
   wähle **Auswahl aufheben**. Der Sendeknopf muss wieder gesperrt sein.
   Auf dem Gerät sind verfügbare Auszüge anfangs markiert. Du kannst sie
   einzeln abwählen. In der Cloud entscheidet der Server nach deinen
   Freigaben, welche Auszüge an das bestätigte Ziel gehen.
3. Bestätige einen Durchlauf mit mehreren Abschnitten. Das Modell erhält
   höchstens vier Anfragen mit jeweils bis zu 24 wörtlichen Auszügen und
   insgesamt höchstens 8 KiB Eingabetext je Anfrage, einschließlich der
   Anweisungen. Es kann nur aus diesen Auszügen auswählen. Prüfe bis zu
   24 Vorschläge und speichere nur die gewünschten Einträge.
4. Starte mit anderen Testdaten neu. Brich lokal während der Prüfung ab
   oder wähle in der Cloud **Breitere Prüfung stoppen** und bestätige.
   Bereits gesendete Auszüge lassen sich nicht zurückrufen. Wenn der
   Server den Abbruch bestätigt, darf aus diesem Lauf kein Vorschlag
   veröffentlicht werden. War das Speichern der Vorschläge schon fertig,
   muss die App stattdessen das Ergebnis anzeigen.
5. Prüfe in der Cloud die Restzeit. **Fortschritt abrufen** fragt
   denselben Lauf erneut ab. Die Berechtigung im Dialog gilt nach jeder
   Antwort für höchstens 90 Sekunden. Nach Ablauf oder Schließen des
   Dialogs kann der Server weiterarbeiten. Er darf nach fünf Minuten
   keine weiteren Modellanfragen oder Vorschläge für diesen Lauf mehr
   freigeben. Öffne später **Vorschläge prüfen**, ohne neu zu starten.

## 21 Prüfen auf einem schmalen Bildschirm

Verwende 320 dp Breite und 150 % Schriftgröße. Drehe das Gerät danach ins
Querformat und prüfe die wichtigsten Schritte auch dort.

1. Öffne eine persönliche UIA und ihre gespeicherte Unterhaltung, auch
   offline. Deine Beiträge stehen rechts. Öffne **Chat-Werkzeuge** und
   prüfe, ob das aktive Projekt, das Modell und ausstehende Bestätigungen
   beim Einklappen erkennbar bleiben.
2. Halte in einem Arbeitschat eine Nachricht gedrückt. Die verfügbaren
   Aktionen müssen sich auf genau diese Version der Nachricht beziehen.
   Öffne im allgemeinen und im geteilten Assistenten das Plusmenü.
   Prüfe auch formatierten Antworttext, Warteliste und Modellwahl.
3. Filtere die DoD-Fragenliste. Prüfe vor dem Senden an ein externes Modell
   die angezeigten Fragen. Bis zu acht offene Fragen dürfen mit Titel,
   Bedeutung und Schweregrad erscheinen. Weitere Fragen müssen in der
   Gesamtzahl erkennbar sein. Ändere die Liste vor der Bestätigung.
   Der alte Auftrag darf anschließend nicht mehr starten.
4. Blende die Gestenleiste in den Einstellungen aus. Öffne den
   DoD-Dialog und einen Chat-Dialog. Zeige die Tastatur an und schließe
   sie wieder. Bei Tastennavigation oder aktivierter Touch-Erkundung
   müssen die Bedienelemente des Systems erreichbar bleiben.

## Ältere Prüfungen

Die Listen für Beta 80 bleiben als Aufzeichnung in
[PHONE-TEST-BETA-80-DE.md](PHONE-TEST-BETA-80-DE.md) und
[PHONE-TEST-BETA-80-FEATURES-DE.md](PHONE-TEST-BETA-80-FEATURES-DE.md). Die
Prüfungen für Signatur, Paket und Update stehen im
[Android-Rundgang](../docs/planning/pr180-persistent-uia/android-walkthrough.md)
(Englisch).
