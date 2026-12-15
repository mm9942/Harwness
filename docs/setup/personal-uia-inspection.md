# Gespeicherte persönliche UIAs prüfen

Auf dem zuständigen Linux-Gateway mit Onion-Unterstützung das Home und Profil des Dienstes verwenden. Die Befehle lesen den lokalen Stand. Sie ändern weder die Modellbindung noch die Gerätefreigabe. Die folgenden IDs sind Beispiele.

```sh
harw uia list
harw uia list --device beispiel-telefon
harw uia list --device beispiel-telefon --instance beispiel-instanz
harw --json uia list --device beispiel-telefon --instance beispiel-instanz
```

Der erste Aufruf zeigt die installierten Definitionen. Der zweite ordnet sie den gespeicherten Instanzen für die aktuelle Benutzermitgliedschaft des Geräts zu. Eine Definition kann mehrere Instanzen haben. Auch eine andere als die lokale Standarddefinition kann eingerichtet sein. Für den dritten und vierten Aufruf die genaue `instance_id` aus der Übersicht verwenden.

Die Einzelansicht hat den JSON-Bereich `scope=local_personal_uia_instance` und `version=1`. Ein unbekannter oder fehlender Katalogeintrag für die gewählte ID führt zu einem Fehler.

| Feld | Bedeutung |
|---|---|
| `definition_current` | Die installierte Definition entspricht der gespeicherten ID und Prüfsumme. |
| `model_binding` | `unconfigured` bedeutet keine Modellroute, `fixed` eine feste Route und `follow_profile` eine gespeicherte Profilbindung. |
| `config_revision` | Revision des Instanzeintrags. |
| `device_grant` | `selection`, `history` und `messages` stehen für Auswahl, zusätzlich Verlauf und zusätzlich Nachrichtenversand. `missing`, `revoked`, `expired` und `stale` kennzeichnen eine fehlende, widerrufene, abgelaufene oder an eine frühere Gerätebindung gebundene Freigabe. |
| `grant.revision`, `grant.expires_at` | Revision und gespeicherter Ablaufzeitpunkt der Freigabe. Ganz ohne Eintrag oder nach einer Änderung der Gerätebindung ist `grant` gleich `null`. |
| `grant.permissions` | Gespeicherte Geräterechte, einschließlich einer etwaigen separaten Freigabe für `observe_activity`. Bei Widerruf oder Ablauf ist die Liste leer. |

Vor einer erneuten Freigabe für Nachrichten die Instanz-ID, die Modellbindung, den Zeitpunkt und die Rechte prüfen. Für den reinen Chat lauten sie `discover`, `read_conversation` und `send_message`. Eine erneute Freigabe ersetzt den bisherigen Umfang. Bei einer passenden bestehenden Freigabe ist kein neuer Schreibvorgang nötig.

Die Einzelansicht lässt Anbieter- und Modellnamen, Bindungen anderer Geräte, Gesprächs-IDs und Gesprächsinhalte aus. `runtime_verified=false` bedeutet, dass die laufende Verbindung und die Modellverfügbarkeit ungeprüft bleiben. Die Sichtbarkeit auf dem eingerichteten Client lässt sich mit `harw uia discover --host beispiel-gateway` prüfen.
