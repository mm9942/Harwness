# Beta 80 am Gerät prüfen

Dies sind offene Prüfungen. Verwende zwei registrierte Testgeräte, synthetische
Daten und einen kompatiblen Testserver. Halte pro Schritt Version, Ergebnis und
Ausfallart fest. Lass Nachrichten, Namen, Adressen, Schlüssel, Codes und
Belegdateien aus dem Bericht. Prüfe getrennt nach Updates von Stable 61 und
Beta 78. Vergleiche PIN, Profile, Schlüssel, lokalen Verlauf und Modelle vor
und nach dem Update.

## Persönliche Assistenz

1. Wähle offline eine installierte Handy-UIA und danach über Onion eine
   freigegebene Server-UIA gleichen Namens. Für die Auswahl ist keine Datei
   nötig. Prüfe vor dem Öffnen den vollen Namen, die Quelle und bei
   Namensgleichheit die Nummer der Auswahl. Wechsle zwischen
   lokalem und Cloud-Chat. Die gewählte Assistenz muss dieselbe bleiben.
   Prüfe auch die letzte Auswahl bei 64 freigegebenen Instanzen.
2. Prüfe Name, Bild oder Initialen, ungelesene Nachrichten, Freigaben und
   Ablaufzeit. Vergleiche den neuesten Verlauf mit dem zweiten Gerät. Lade
   eine lange Antwort bis zum Ende. Prüfe, dass alle Teile den ursprünglichen
   Zeitpunkt behalten und alte Server keinen erfundenen Zeitstempel erhalten.
   Bestätige das Lesen ausdrücklich.
   Bei einer inzwischen neuen Nachricht muss der alte Lesestand abgelehnt werden.
3. Ändere das freigegebene Modell und die Denkstufe. Prüfe die nächste Antwort
   und die Wahl auf dem zweiten Gerät. Teste eine veraltete Bestätigung,
   eine fehlende Änderungsfreigabe und separat Pause und Fortsetzen.
   Der normale Handychat muss seine eigene Modellwahl behalten.
4. Aktiviere Hinweise für die Verbindung. Erzeuge erst danach eine neue,
   separat erlaubte Nachricht der Assistenz. Prüfe nach mindestens einer
   Minute den neutralen Hinweis, entsperre und vergleiche die markierte
   Nachricht. Öffnen allein darf nichts als gelesen markieren. Wiederhole
   mit stummem Kanal, Widerruf, Profilwechsel, Trennung und Prozessende.
   Kein alter Hinweis darf einen fremden Verlauf öffnen.
5. Unterbrich die Verbindung nach dem Senden und nach dem Start eines
   gesondert vorbereiteten Auftrags. Starte die App neu und prüfe jeweils
   den Nachweis. Es darf keinen zweiten Versand oder zweiten Start geben.
6. Rufe **Einrichtung** ausdrücklich auf. Vergleiche die freigegebene lokale
   Momentaufnahme mit dem Zeitpunkt der Übergabe. Prüfe getrennt eine
   fehlende Freigabe, eine Übergabe ohne Prüfergebnisse und abgelaufenen
   Zugriff. Beim Sperren muss sich die Ansicht schließen.
7. Prüfe **Notizen und Zeitpläne** mit Lese- und Bearbeitungsfreigabe.
   Suche über mehrere Seiten, öffne eine geschützte Notiz und bearbeite
   eine eigene. Ändere sie auf dem zweiten Gerät vor der Bestätigung.
   Die ältere Fassung darf den neueren Stand nicht überschreiben.
   Prüfe Ablauf, Sperren, Abbruch, Löschbestätigung und offene Rückmeldung.
   Zeitpläne in dieser Ansicht bleiben schreibgeschützt. Wähle im
   Gespräch **Als Notiz speichern** für eine vollständige Nachricht.
   Vergleiche den Wortlaut, bestätige einmal und wiederhole die Auswahl.
   Erwarte keine zweite Notiz. Ein Ausschnitt darf keinen Vorschlag liefern.
8. Öffne **Lernen und Korrekturen** mit und ohne eigene Freigabe. Vergleiche
   alte und vorgeschlagene Präferenz sowie Geltungsbereich. Prüfe Annahme,
   Ablehnung und eine bereits auf dem anderen Gerät geprüfte Korrektur.
   Prüfe in **Ziele und Pläne** die Vorschau vor Änderung oder Sperre.
   Ändere einen Plan zwischen Vorschau und Bestätigung auf Gerät B.
   Gerät A darf weder die Änderung überschreiben noch einen Auftrag starten.
9. Prüfe in **Gedächtnis und Quellen** die Lesereihenfolge und das Schreibziel.
   Vergleiche reine Metadaten, Einzelansicht, Ersetzen verborgenen Textes,
   Vergessen und getrennten Rechteentzug. Eine erneuerte Freigabe darf die
   alte Prüfung nicht entziehen. Projekteinträge bleiben schreibgeschützt.
   Trenne eine freigegebene Quelle. Übersicht und Suche müssen das
   unvollständige Ergebnis kennzeichnen, auch bei null Treffern.
10. Prüfe **Kontakt und Ruhezeiten** über Mitternacht. Versuche die Ruhezeit
    zu verkürzen und eine laufende Pause zu verkürzen. Der Hinweis auf
    ungelesene Nachrichten gilt nur in der geöffneten Ansicht.
11. Lege in **Erinnerungen und Termine verwalten** eine Erinnerung aus
    einer freigegebenen eigenen Notiz an. Prüfe genauen Text, Zeitzone,
    Ablauf und alte Notizversion. Teste eine doppelte Ortszeit, Verschieben,
    Pause, Absage und eine schon laufende Ausführung. Sperre das Gerät
    während der Bestätigung. Kein Schreibvorgang darf automatisch erneut laufen.

## Verbindungen, Modell und Freigaben

1. Vergleiche beide gespeicherten Onion-Adressen. Prüfe Chat und Status-Hub
   getrennt, entziehe dann die Hub-Freigabe. Unterbrich bei einer erneuten
   Prüfung die VPN-Bindung. Veraltete Antworten verwerfen, keinen Wechsel
   auf direkte IP zulassen. Wiederhole mit signiertem Adresswechsel und
   einer frisch registrierten späteren Startgeneration. Prüfe nach einem
   signierten Abbruch die höhere reservierte Generation unabhängig von
   der aktiven Startgeneration.
2. Prüfe Grok 4.6 über einen eigenen direkten xAI-Routennamen mit Chat
   Completions und Responses, jeweils mit und ohne Streaming. Vergleiche
   das Schlusswort nach Wiederöffnen. Im kontrollierten Testaufbau dürfen
   gewöhnliche Vordergrundanfragen keine der Angaben `max_tokens`,
   `max_completion_tokens` und `max_output_tokens` enthalten. Prüfe
   interne Budgets getrennt. Wechsle das Modell während eines Downloads
   für lokale Bildanalyse. Der Abschluss darf die Auswahl nicht ändern.
   Ab Android 10 darf der VPN-Hinweis nur bei
   tatsächlich gesperrtem Internet und unerreichbarem direktem xAI erscheinen.
3. Öffne eine Freigabe über einen Hinweis bei parallel laufendem zweitem
   Chat. Wechsle vor der Bestätigung das Profil oder lasse die Anfrage
   ablaufen. Prüfe, dass keine Entscheidung ausgelöst wurde.
4. Vergleiche unter **Kontext und Token** die verbrauchten Einheiten,
   geschätzten Token und den gemessenen Eingang der letzten Modellrunde.
   Prüfe getrennte Cache-Zählung und fehlende Messwerte. Die Kurzkennungen
   dürfen keine Namen, Anweisungen oder Pfade preisgeben.
5. Sende eine Textdatei und eine Binärdatei. Prüfe nach dem Wiederöffnen
   die Originale über **Speichern**. Wechsle während der Zielauswahl
   das Profil. Der alte Anhang darf nicht übertragen werden. Prüfe mit
   `/export` die Anzahl ausgelassener Dateien und jede Hintergrundmeldung
   genau einmal. Dateikennungen und Modellkontext bleiben privat.
6. Öffne bei zwei Profilen mit gleich benannten Projekten und Chats je
   einen Job und einen laufenden Agenten. Wechsle das Profil oder stelle
   dieselbe Verbindung neu her, während die Bestätigung geöffnet ist.
   Die alte Auswahl darf keine Aktion auslösen. Prüfe getrennte Anzeigenamen
   und verworfene Vorschläge. Alte Cloud-Namen ohne eindeutiges Profil
   werden nicht übernommen. Lokale Projektnamen sollen erhalten bleiben.

## DoD und getrennte Zugriffe

1. Prüfe unter **Benachrichtigungen für diesen Knoten** jede Kategorie und
   **Testen**. Die erste Abfrage soll keine alten Befunde melden. Prüfe
   echte Rückfrage, neuen Befund und Schutzmaßnahme einzeln. Prüfe die
   genaue Zielansicht nach Entsperren und den Posteingang bei Stummschaltung.
2. Vergleiche Sensorbestand, fehlende Sensoren und den Weg vom Vorfall zu
   Befund und Entscheidung. Prüfe angeforderte Sperre, Kernelzustand,
   Netzwerk und geplante Freigabe getrennt. Bei veralteten oder fehlenden
   Daten darf kein aktueller Schutz behauptet werden.
3. Fordere in **Ferndiagnose** einen Einmalcode an. Prüfe auf dem anderen
   Gerät Empfänger, Mandant und Bereich vor der Freigabe. Teste die
   Liveansicht ohne Aufnahmerecht. Erlaube danach separat eine Aufzeichnung.
   Unterbrich die Bestätigung und prüfe den Status derselben Aufnahme.
   Beende die Freigabe, sperre das Telefon und prüfe den Zugriff erneut.
4. Registriere für **Entfernter Arbeitsbereich** nur den öffentlichen
   Schlüssel des gesonderten Leseagenten. Prüfe Ziel und Sitzung aus der
   genehmigten TOML-Datei. Teste Lesen und Auflisten, einen unzulässigen
   Pfad und Widerruf. Lokale Dateien dürfen nie als Ersatz dienen.
5. Öffne eine zugewiesene Rückfrage aus der Übersicht. Vergleiche den
   Befund und die ursprüngliche Rückfrage. Prüfe eine Änderung der
   Zuweisung und ein abgelaufenes Ticket zwischen beiden Ansichten.
   Ohne eigenes Antwortrecht muss die Rückfrage schreibgeschützt bleiben.
6. Öffne **DoD-Knoten vergleichen** mit drei getrennt registrierten,
   verwalteten Onion-Profilen. Die aktive Chatverbindung prüft die
   Freigabe der weiteren Knoten. Teste auch eine Auswahl ohne Abfrage
   des aktiven Knotens und eine fehlende Registrierung des Zielknotens.
   Prüfe aktuelle, unerreichbare und abgelehnte Quelle gleichzeitig.
   Vergleiche mit **Nur Zuweisungen**. Prüfe getrennt einen anderen
   Aussteller, Mandanten oder Eigentümer, doppelte Schlüssel, Ablauf,
   Netzwechsel und Widerruf eines einzelnen Knotens. Die Übersicht
   bietet keine Antwort an. Einzelchat und Warnungen bleiben beim
   ursprünglichen Profil.
7. **M6 · Hintergrundhinweise** nur mit lokalen Attrappen für Firebase
   und Relay prüfen. Kein echter Versand. Ohne Einwilligung bleiben
   nur direkte Hinweise aktiv. Prüfe bei einer aktiven, verwalteten
   Onion-Verbindung den separaten Schalter unter **Benachrichtigungen
   für diesen Knoten**. Prüfe Abbruch, fehlende Play-Dienste, gesperrte
   Benachrichtigungen, Netzwechsel, Tokenwechsel, einen Neustart des
   Gateways ohne neue Frage, die stille Erneuerung nach mehr als 24 Stunden
   und das Ende bei Entzug der Besitzerrolle. Eine 24-Stunden-Zustimmung aus
   einer älteren Version braucht genau eine neue Bestätigung. Simuliere doppelte, zu schnelle und fehlerhafte Hinweise
   sowie Doze und erzwungenes Beenden. Auf dem Sperrbildschirm darf nur
   ein allgemeiner Hinweis stehen. Ein Tipp darf keine Verbindung starten.
   Erst nach Entsperren und erneuter Prüfung derselben Freigabe darf der
   aktuelle Posteingang erscheinen. Schalte offline aus und prüfe auch
   manuelles Trennen, Profilwechsel, Pinwechsel, Löschen und Widerruf.
   Der Update-Kanal bleibt unverändert. Ohne Hinweis bleibt der
   Posteingang bei der nächsten autorisierten Verbindung verfügbar.

Wiederhole kritische Bestätigungen mit TalkBack, großer Schrift und schmalem
Fenster auf Deutsch, Englisch, Französisch und Spanisch.
