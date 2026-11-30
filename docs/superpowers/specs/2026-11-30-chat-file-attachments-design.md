# Dateien in lokalen und Cloud-Chats

Im normalen Android-Chat lassen sich eine oder mehrere Dateien vom Gerät auswählen, zusammen mit Text und Bildern oder als eigene Nachricht senden. Die Dateiauswahl verwendet Androids Dokumentenauswahl mit allen MIME-Typen. TXT, PDF, ZIP, APK und unbekannte Formate behalten ihre Originalbytes. Der Bild-Button bleibt verfügbar.

Der Entwurf zeigt den Anzeigenamen und die Größe jeder ausgewählten Datei und erlaubt das Entfernen vor dem Senden. Bei einem neuen Chat wartet die Übertragung auf die endgültige Sitzung. Ein Profilwechsel darf ausgewählte Daten nicht an ein anderes Ziel übertragen. Die lokale Sitzung speichert die Daten auf dem Handy, die Cloud-Sitzung über die authentifizierte bestehende Verbindung beim zuständigen Sitzungshost. Tor und Tailscale verwenden denselben Sitzungspfad.

Der Empfänger bestätigt Größe und Inhaltsprüfsumme vor der Zuordnung zur Nachricht. Der Transport arbeitet in begrenzten Blöcken unterhalb des Wire-Frame-Limits. Jeder Zugriff richtet sich nach derselben Autorisierung wie die zugehörige Sitzung. Unterbrochene Übertragungen müssen wiederholbar sein. Alte Hosts zeigen ihre fehlende Datei-Fähigkeit an. Der Chatverlauf bewahrt den Bezug zwischen Nachricht und Datei auch nach erneutem Öffnen und ermöglicht das Abrufen der Originalbytes. Binärdateien bleiben inaktiv. Eine automatische Inhaltsanalyse von PDF, APK oder Archiven ist ein eigenes Vorhaben.

Die Abnahme prüft lokale und entfernte Sitzungen, Erstnachrichten, Nachrichten ohne Text, gemischte Anhänge, abgebrochene Übertragungen und unveränderte Prüfsummen beim erneuten Abruf. Nach erfolgreicher Abnahme wird die signierte Android-Version über den bestehenden OTA-Weg bereitgestellt.

Für TXT hat der Nutzer zusätzlich die Modellnutzung gewählt. Der Host stellt gültigen UTF-8-Text als begrenzten, als Dateidaten gekennzeichneten Benutzereingang bereit. Bei Kürzung erscheint ein Hinweis. Die gespeicherte Originaldatei bleibt vollständig.
