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
| `grant.revision` | Revision der Freigabe. Ganz ohne Eintrag oder nach einer Änderung der Gerätebindung ist `grant` gleich `null`. |
| `grant.until_revoked`, `grant.expires_at` | Bei einer Freigabe bis zum Widerruf steht `until_revoked` auf `true` und `expires_at` auf `null`. Bei einer befristeten Freigabe zeigt `expires_at` den Ablaufzeitpunkt. |
| `grant.permissions` | Geräterechte für die aktuelle Bindung, einschließlich der getrennten Rechte `observe_activity` und gegebenenfalls `delegate_tasks`. Bei Widerruf oder Ablauf ist die Liste leer. Die gespeicherte Gültigkeitsdauer bleibt auch nach dem Widerruf sichtbar. Für den aktuellen Zugriff zählen `device_grant` und `grant.permissions`. |

Vor einer erneuten Freigabe für Nachrichten die Instanz-ID, die Modellbindung, die Gültigkeitsdauer und die Rechte prüfen. Für den reinen Chat lauten sie `discover`, `read_conversation` und `send_message`. Eine erneute Freigabe ersetzt den bisherigen Umfang. Bei einer passenden bestehenden Freigabe ist kein neuer Schreibvorgang nötig.

## Dauerhafter Chat auf einem Owner-Gerät

Mit `--expires-at` gilt eine Freigabe höchstens 24 Stunden. Nur für den reinen Chat auf einem registrierten Owner-Gerät lässt sich der Zugriff ausdrücklich [bis zum Widerruf freigeben](../cli.md#manage-personal-instances-on-the-gateway). Dazu `harw uia grant-personal --device A --instance I --until-revoked --read-conversation --send-messages` mit der Geräte-ID und der genauen Instanz-ID aufrufen. Die Vorschau prüfen und denselben Befehl mit `--confirm TOKEN` wiederholen. Zum Widerruf `harw uia revoke-personal --device A --instance I` mit denselben IDs prüfen und mit dem neuen Token bestätigen.

Die CLI prüft die Owner-Rolle in der Vorschau und erneut beim Speichern. Ein späterer Rollenwechsel kann die verfügbaren Aktionen einschränken. Der gespeicherte Eintrag bleibt bestehen. Für einen vollständigen Entzug zuerst die Gerätefreigabe der Instanz widerrufen und die leere Rechte-Liste kontrollieren. Die Einstellung für allgemeine Rückfragen und Freigaben ist davon unabhängig.

Nach dem Ersetzen einer Freigabe auf Android die Serverauswahl aktualisieren und das Gespräch erneut zum Schreiben öffnen. Bei unklarem Sendestatus zuerst den vorhandenen Beleg prüfen.

## Aufgabenfreigabe erkennen

`device_grant=messages` allein belegt nur Auswahl, Verlauf und Versand. Das gespeicherte Recht zum Start eines vorbereiteten Lesezyklus steht in `grant.permissions`. Die Einzelansicht zeigt `delegate_tasks` nur bei vollständiger, aktiver Freigabe und eindeutiger aktueller Owner-Gerätebindung mit `approve`. Bei Entzug dieser Rolle oder des Opt-ins kann der Eintrag trotz unveränderter Freigaberevision verschwinden.

| Gewählter Umfang von `grant-personal` | Erwartete Rechte |
|---|---|
| Keine zusätzlichen Rechteflags | Nur `discover` |
| `--read-conversation --send-messages` | Dazu `read_conversation` und `send_message` |
| Zusätzlich `--observe-activity` | Dazu `observe_activity` für Statusabfragen |
| Alle drei Flags zusammen mit `--delegate-tasks` | Dazu `delegate_tasks` für einen vom lokalen Owner vorab genehmigten Lesezyklus |

Für die Aufgabenfreigabe ist `--expires-at` erforderlich. Bei der Vorschau von `grant-personal --delegate-tasks` den eingeschränkten Umfang in `delegation_scope` prüfen. Eine Bestätigung für die bisherigen Rechte gilt nur für diese Rechte. Jede erneute Freigabe ändert die Revision. Eine für die bisherige Revision vorbereitete Aufgabe lässt sich damit nicht starten.

Der lokale Owner prüft die exportierte Quittung und den konkreten Auftrag mit `harw uia cycle-personal … prepare-for-device`. Erst die separate Bestätigung auf dem ursprünglichen Telefon kann diesen Auftrag einreichen. Nach einem Neustart dient die gespeicherte Jobreferenz der Statusabfrage. Den vollständigen Ablauf mit den jeweils nötigen Parametern beschreibt die [V0-Anleitung](../planning/pr180-persistent-uia/v0-walkthrough.md#admit-one-detached-read-only-occurrence).

## Grenzen der lokalen Ansicht

Die Einzelansicht lässt Anbieter- und Modellnamen, Bindungen anderer Geräte, Gesprächs-IDs und Gesprächsinhalte aus. `runtime_verified=false` bedeutet, dass die laufende Verbindung und die Modellverfügbarkeit ungeprüft bleiben. Die Sichtbarkeit auf dem eingerichteten Client lässt sich mit `harw uia discover --host beispiel-gateway` prüfen.
