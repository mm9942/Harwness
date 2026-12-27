# TUI · Prüfbuch

Basis und Funktionspfade im [Quellgraph](source-graph.md), Grenzen und geplante Änderungen im [Entwurf](design.md), [Übergabe](handoff.md). Werte beziehen sich ausschließlich auf synthetische Fixtures. Keine produktive Telemetrie, Live-Inferenz oder Messung einer Nutzerinstallation.

## Messvertrag für die nächste instrumentierte Version

Lokale monotone Zeit je Prozess. Eine zufällige, nur im Speicher gehaltene Versuchskorrelation und ein lokaler Turn-Zähler verbinden zusammengehörige Beobachtungen. Die Auswertung erhält pro Phase nur Laufzeit, grobe Klasse, Erfolg/Abbruch/Timeout und Anzahl. Keine langlebige Kennung in UI oder Export, keine Rohzeit, Tokens, Prompts, Antworten, Browserinhalte, Schlüssel, Pfade, Profile, Endpunkte, Onion-Adressen, Fingerprints, Session- oder Request-IDs. Keine allgemeinen Debug-Spans als Messquelle. Über Prozessgrenzen nur freigegebene, lokal gebildete Intervalle vergleichen. Uhren verschiedener Rechner nicht voneinander abziehen.

| Ereignis | Messgrenze und Interpretation |
|---|---|
| Start bis erstes sichtbares Bild | Eingang main_entry bis Rückkehr des ersten erfolgreichen Terminal.draw mit Shell. Zusätzlich von außen Spawn bis zum ersten semantischen Marker am PTY messen. Weder Alternate-Screen noch Clear zählt. |
| Start bis Eingabebereitschaft | Erstes Zeichen wird im beabsichtigten Composer nach Fokus- und Dialogprüfung sichtbar. Gesondert erfassen, wann der korrekte Scope wirklich senden darf. |
| Boot-Teilzeiten | Logging-Discovery, Migration, Planungs-Config, Chat-Config/Bootstrap, Agentenauflösung, Projekt und Memory, Resolver, Backendzahl als Bucket, Montage, Root, Store-Hydrierung, Orchestrierung, Projektion, Picker, Reader, Draw. Cold und Warm nach Prozess, Profil und Verlauf getrennt kennzeichnen. |
| Remote bereit | Eintritt in den gewählten Remote-Modus bis gültige Gegenstelle und authentifizierte Nutzlast. Lokale Custody, ggf. Verzeichnis/Bootstrap, Dial inkl. Wiederanlauf, Node-Auth, Upgrade/Hello, Auswahl, Attach-ACK, Replay-Head, Grant und Sendebereitschaft separat. Lokal ohne Remote ist dieser Wert nicht anwendbar. |
| Enter bis Receipt | Eingabe akzeptiert → lokale Darstellung → Absicht dauerhaft → Request übertragen → typisiertes ACK. Separat Accepted, Queue-Eintritt/Austritt, persistierter User-Append und endgültiger Abschluss. Bei lokalem Chat nur Store-Append und kein erfundenes Netzwerk-ACK. Unklar bleibt unklar. |
| Erster Modellinhalt | Kontext, eventuelle Verdichtung, Tool-/Worker-Setup, Providerbudget, Pacing, Semaphore, Auth, Pool/Connect, erster Response-Header, erster Body-Byte, erstes nichtleeres Reasoning und erstes nichtleeres Antwortdelta getrennt markieren. Bei nicht gestreamter Antwort stattdessen Abschluss. |
| Echte Inferenz-TTFT | Nur mit autorisierter Provider-Messung von Beginn der Inferenz bis erstem generierten Token. Server-Queue und Prefill möglichst mit eigenen Provider-Spans. Das Clientintervall umfasst auch Netz und Pufferung. |
| Sichtbare Antwort | Erstes Antwortdelta am Adapter → Einreihen → Reduktion → erster Draw mit genau diesem Inhalt. Zusätzlich Enter bis zu diesem Draw. Bei vorzeitigem Abbruch kein Nullwert. |

P50 und P95 als Nächstrang bei n Erfolgen mit Rang ceil(p·n), getrennte Zähler für alle Versuche, Fehler, Abbruch, Timeout und unbekannten Ausgang. Pro Kohorte identischer Build, Terminalgröße, Richtung, Last und Fixture. A/B-Reihenfolge alternieren, Aufwärmläufe separat ausweisen. Für eine Leistungsentscheidung mindestens 100 verwertbare Vergleichsläufe je repräsentativer Kohorte, Wiederholung auf echter Zielhardware und unveränderte Sicherheitsinvarianten. Keine Regression aus einem einzelnen Wandzeitwert ableiten.

## Prüfmatrix für die Abnahme

| Kombination | Erwartung | Status |
|---|---|---|
| Leerer und gefüllter Chat, neue und fortgesetzte Sitzung, sehr lange Historie, schmal/breit, Theme-Wechsel | Unveränderte Endausgabe, bei erneutem Draw gleicher Zellen keine neue Blockkompilierung, keine falsche Zellzuordnung nach Clear. | Teilweise automatisiert. Große echte Sitzungen und Spitzenverbrauch offen. |
| Unicode, OSC 52, Bidi, Tabellen, Code, Resize, maximaler Verlauf | Steuerzeichen dürfen die Textausgabe nicht verlassen. Breite und Stil wie im bisherigen Pfad. Scroll-Anker, Copy/Selection, IME, tmux und reale Terminalemulatoren separat prüfen. | Offline-Fixtures und vorhandene Tests, manuelle Matrix offen. |
| Verlorenes ACK, stale head, Wechsel von Worker oder Attachment, gesperrte Steer-Rechte, Revocation | Keine zweite Mutation. Bestehende Receipt-Klärung, alter Scope liefert nach Wechsel keine Zellen oder Drafts. | Host-Doubles und Pane-Tests. Kein Live-Backend-Test. |
| Falsche UIA, falscher Peer, Caller, Ursprung, Grant, alte Policy- oder Config-Epoche | Vor jedem Effekt ablehnen, laufende Einwahl abbrechen, alte Antwort verwerfen. Ein Modellwechsel darf keine UIA-Auswahl oder Browser-Attribution ändern. | Verbindliches Integrations-Gate, keine übergreifende Freigabe aus Renderer-Tests. |
| Agenten, Jobs, WorkDriver, Freigaben, laufende Tools, Ctrl+O, verschachtelte Ansichten | Eine kanonische Zelle pro Vorgang, kein zweiter Dispatcher, keine doppelten finalen Antworten, Dialoge verdrängen Composer sicher. | Bestehende Reducer und Views erhalten. Gesamtabnahme mit freigegebenen künstlichen Jobs offen. |
| Lokaler Desktop, in-process, Unix, explizit direkt, Onion fix und managed, /assistant | Nur im echten Pfad gemessene Phasen. Frische, Autorisierung, Lieferung unabhängig. Keine stille Direktverbindung oder automatischer Wiederholungsversand. | Quellprüfung und lokale Fixtures. Remote-Matrix offen. |
| Suspend/Resume, Prozessende, Terminalverlust, WLAN/LTE- oder VPN-Wechsel, gestörter Circuit, Ausfall vor/nach ACK | Nach Pause ungeprüfte Frische. Grant erneut prüfen, Cursor und Receipt abgleichen. Nur eine Einwahl pro Bindung, weiche Rotation erhält zulässigen Stream. | Erst in isolierter autorisierter Testumgebung mit kontrolliertem Backend. Keine Geräte- oder Dienständerung. |

## Reproduzierbare lokale Prüfung

Mit Rust 1.98.1, Cargo.lock und Standardfeatures für Linux aus dem Repo-Stamm. Die Rust-Fixtures sind gezielt auswählbar. Der PTY-Test braucht Python 3 auf Linux und den lokalen Debug-Build. Er erstellt pro Einzelstart einen synthetischen Prozess, einen temporären Workspace und einen kurzlebigen Stub auf 127.0.0.1. Die Nutzerausgabe bleibt im flüchtigen Testpuffer. Die Antwortmarker sind statisch. Keine Freigabe zum Testen einer produktiven Installation.

```sh
cargo test --locked -p harw-tui --lib -- history_projection:: presentation:: markdown:: history_cell::tests::test_assistant chat_scroll:: app::live_slots::tests:: hosted::driver::tests:: hosted::personal::tests::revoked_projection durable_history_hydrates resume_hydration hydrated_tool_result scrolled_up_history switching_attachments_replaces wrong_recipient_and_turn a_revoked_live_view root_uia_selection uia_selection_from_config workbench_focus_keys stale_overlay_fetch hosted::personal::tests:: hosted::personal::pane_tests::
cargo test --locked -p harw-tui --lib -- --ignored --nocapture --test-threads=1 local_echo_samples viewport_samples
cargo build --locked -p harw-cli --bin harw
python3 docs/planning/tui-presentation-latency/pty_fixture.py target/debug/harw -n 20
python3 docs/planning/tui-presentation-latency/pty_fixture.py target/debug/harw --paired -n 10
```

Der lokale Testlauf verwendete zusätzlich CARGO_PROFILE_DEV_DEBUG=0, CARGO_PROFILE_TEST_DEBUG=0 und fünf Build-Jobs. Die fehlenden D-Bus-Entwicklungsdateien wurden separat im Werkzeugordner bereitgestellt. Kein D-Bus-Dienst wurde gestartet.

## Resultate

Die ersten isolierten Messungen liefen in einem gemeinsam genutzten Cloud-Buildsystem, während der CLI-Build aktiv war. Es handelt sich um Debug-Ausführung, keine Release- oder Gerätemessung. Getrennte Samples, keine Addition von Quantilen.

| Echotest, 20 neue temporäre Homes in einem Prozess | p50 ms | p95 ms |
|---|---:|---:|
| RuntimeAssembly mit UIA und Echo-Backend | 666,826 | 1762,814 |
| Root, InMemoryStateStore, Orchestrierung und Projektion | 8,453 | 20,369 |
| Erster vollständiger Core-Echo-Turn | 26,476 | 67,405 |
| Zweiter vollständiger Core-Echo-Turn | 19,236 | 107,596 |

Die Montage kann bereits ohne Netz erhebliche Zeit beanspruchen. Das Experiment lässt CLI-Initialisierung, Terminal, reale Persistenz und alle Netzwerkpfade aus. Echo liefert eine fertige Antwort. Diese Zahlen sind keine TTFT.

| TestBackend 100×30, jeweils 100 weitere Textdeltas nach einem separaten ersten Draw | p50 ms | p95 ms |
|---|---:|---:|
| Leerer Verlauf, ohne Wiederverwendung | 3,733 | 19,703 |
| Leerer Verlauf, mit Wiederverwendung | 3,262 | 37,822 |
| 32 Frage-/Antwortpaare, ohne Wiederverwendung | 6,827 | 18,812 |
| 32 Frage-/Antwortpaare, mit Wiederverwendung | 5,681 | 7,625 |

Der Vergleich schaltet nur die Wiederverwendung im gleichen Testbinary aus. Beim leeren Verlauf gibt es überhaupt keine wiederverwendbaren Zellen. Die stark schwankende p95 dort zeigt, warum sich aus diesem einzelnen Lauf keine verlässliche Beschleunigung ableiten lässt. Deterministisch geprüft wird die Zahl der Layoutaufrufe bei 128 schrittweise angehängten Testzellen mit einem Fenster von 64, danach je ein zusätzlicher Aufruf bei Breiten- und Themewechsel.

Ein erweiterter Lauf fand einen Fehlschlag in a_revoked_live_view_removes_its_text. Der generische Fehlerpfad speicherte den Ablaufhinweis als Zeile. Das belegt keine Offenlegung privaten Textes. Live- und Aktivitätswiderruf entfernen nun auch ruhende Entwürfe der Auswahl und halten die Meldung außerhalb des Transcripts. Die Prüfung kontrolliert die entwerteten Rechte, geschlossenen Updates und erneute Auswahl desselben Namens. Gewöhnliche Fehler und kurzzeitiger Verbindungsverlust bleiben getrennt.

### Prüfung am echten Einstieg

Für den Rust-Stand aac5d504dbf34066dbd06b3c671853e9f92f7c4b bestanden im letzten gezielten Lauf 136 Tests, 0 Fehler, 1 regulär ignorierter Messfall, 2008 herausgefilterte Tests. Die beiden expliziten Zeitmessungen oben wurden zuvor am Renderer-Stand b5683b33f07a978b974919c500a6208d2f797c04 separat ausgeführt. Die letzte Änderung am Rust-Code betraf nur die persönliche Ansicht. Der erneute Offline-Build des echten CLI-Binary mit Cargo.lock gelang. Warnungen in unveränderten Modulen zu AsyncFd, Importen, mut und ungenutzten Methoden bleiben bestehen. rustfmt --check für die geänderten Rust-Dateien war erfolgreich.

Der Linux-Test startet `harw --home <temporär> chat` in einem PTY mit 140 Spalten und 36 Zeilen, vorgewählter synthetischer UIA und leerem Projekt. Keine echten Anmeldedaten. Update-Prüfung und Titelgenerierung sind im Test ausgeschaltet. Pro Start prüft der Treiber die Begrüßung und je Turn einen sichtbaren Eingabemarker vor dem Enter, einen POST auf dem Loopback-Stub, einen eindeutigen Antwortmarker und zum Schluss die Rückkehr aus dem Alternate Screen und den Exitcode. Der Stub liest den begrenzten Request und antwortet sofort mit einem statischen SSE-Textdelta. Die zweite Eingabe folgt eine halbe Sekunde nach dem ersten Marker. Die Pause geht nicht in Enter-Messungen ein. Zum Beenden dient zweimal Ctrl+D. Bei der Entwicklung erwies sich /quit während des Antwortabschlusses bzw. mit Befehlsauswahl als unzuverlässiger Testabschluss. Vorversuche sind aus der Messreihe ausgeschlossen.

| 20 frische Prozesse und Profile, 40 bestätigte Stub-Aufrufe, keine Fehler | p50 ms | p95 ms |
|---|---:|---:|
| Spawn bis Begrüßung | 6057,613 | 8263,768 |
| Spawn bis sichtbare erste Eingabe | 6069,957 | 8282,130 |
| Enter 1 bis zum vollständig gelesenen Request | 79,221 | 130,111 |
| Request 1 bis Antwortmarker | 10,957 | 25,016 |
| Enter 1 bis Antwortmarker | 93,882 | 142,820 |
| Enter 2 bis zum vollständig gelesenen Request | 59,778 | 130,375 |
| Request 2 bis Antwortmarker | 11,353 | 22,260 |
| Enter 2 bis Antwortmarker | 70,882 | 150,217 |

Die Messung erfasst den Empfang der Ausgabe am PTY und enthält Scheduling sowie das Erkennen der Marker. Das tatsächliche Zeichnen des Terminalemulators ist unbekannt. Stub-Eingang ist kein dauerhaftes Receipt. Netzwerk außerhalb des Rechners, echte Authentifizierung, Warteschlange eines Dienstes, Kosten, Provider-Prefill und Inferenz fehlen vollständig. Im Standardbuild lässt sich in dieser Umgebung ein langer lokaler Start reproduzieren. Eine zweite lange Pause bei der ersten Anfrage ist damit für eine konkrete Installation weder belegt noch ausgeschlossen.

### Zusätzliche Startpaare

Eine zweite Serie ergänzt am selben Binary den Zeitpunkt der Alternate-Screen-Sequenz aus harw-tui/src/app/terminal/mod.rs, TerminalGuard::enter. Je Paar erst ein frisches Profil, dann ein neuer Prozess mit gleichem Home, Profil und Projekt, jeweils ein neuer Chat. Damit wird kein bestehender Transcript fortgesetzt. Die Reihenfolge ist fest. 20 Starts, 40 bestätigte Requests, keine Fehler. Mit zehn Paaren ist p95 jeweils das Maximum.

| Phase | frisch p50 / p95 ms | wiederverwendet p50 / p95 ms |
|---|---:|---:|
| Spawn bis Alternate Screen | 5747,220 / 7967,285 | 5168,740 / 9487,498 |
| Alternate Screen bis Begrüßung | 15,760 / 64,451 | 22,144 / 40,414 |
| Spawn bis Begrüßung | 5761,698 / 7994,056 | 5201,237 / 9511,022 |
| Spawn bis Eingabe sichtbar | 5769,673 / 8002,897 | 5224,227 / 9518,982 |
| Enter 1 bis Antwortmarker | 73,273 / 134,569 | 84,988 / 298,797 |
| Enter 2 bis Antwortmarker | 54,537 / 249,352 | 60,620 / 129,491 |

**Folgerung.** Im simulierten lokalen Start entsteht der größte Teil der Wartezeit bereits vor der Terminalübernahme. Die Wiederverwendung des Profils beseitigt das hier nicht. Die aktuelle Renderer-Änderung adressiert spätere Neuzeichnungen. Für den nächsten Versuch die Boot-Teilzeiten aus dem Messvertrag vor TerminalGuard::enter einzeln instrumentieren, insbesondere die drei Config-Durchläufe, persistente Stores und die Runtime-Montage. Die Echo-Fixture mit anderem Store und anderer Last lässt sich nicht von der PTY-Messung abziehen. Einzige hier untersuchte Binärvariante ist der lokale Debug-Build. Über Release, Installation, aktive Route und echte Antwortlatenz der Nutzerin bleibt die Aussage offen.
