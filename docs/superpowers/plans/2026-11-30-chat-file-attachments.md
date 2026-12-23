# Datei-Anhänge für Android-Sitzungen

Ziel ist der im zugehörigen Entwurf beschriebene lokale und entfernte Nachrichtenfluss einschließlich TXT-Modellinhalt.

- [ ] Wire und Host. Eine ausgehandelte Fähigkeit session_files_v1 verbindet begrenzte, idempotente Uploadteile, Downloadteile und die Referenzen beim Submit. Der Host prüft Sitzungsbesitz, Schreibrecht, Quoten, Vollständigkeit und Digest. Dateinamen sind Metadaten. Auf dem Datenträger verwendet der Host nur eigene IDs. Der Host speichert die Referenzen in der Nachricht. Tests prüfen Datenintegrität, Wiederholung, falsche Sitzung, alte Clients und TXT-Modellinhalt.
- [ ] Mobiler Rust-Client. Gemeinsame native Methoden für lokale und entfernte Ports streamen private Stagingdateien, reichen beim Submit die Referenzen weiter und liefern sie bei der Verlaufsprojektion wieder aus. Jede Operation ist an Sitzung und Verbindungsgeneration gebunden.
- [ ] Android. Neuer und bestehender normaler Chat verwenden die Dokumentenauswahl für mehrere Dateien. Die App zeigt den Entwurf und Fehler an, übermittelt erst nach Sitzungsanlage und speichert abgerufene Dateien über die Dokumentenerstellung. Der bisherige Bildpfad bleibt erhalten.
- [ ] Integration und Auslieferung. Host- und Mobile-Builds, Roundtrips auf beiden Pfaden, TXT-Projektion, Android-Test und Signatur prüfen. Den Host vor dem kompatiblen APK-Update installieren. Push und tatsächlich überprüfte Geräteabnahme getrennt dokumentieren.

Für alle Cargo-Aufrufe gilt die globale Nutzerregel. Auf das Ende des Prozesses warten.
