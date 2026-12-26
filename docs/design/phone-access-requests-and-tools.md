# Telefon zum Testen: Anfragen, Freigaben und Werkzeuge

> Status: Entwurf, nichts davon ist gebaut · Stand: 2026-12-26 · Codebasis: `d89b3e19`

Der technische Weg zum Telefon steht in [adb-over-harw-vpn.md](adb-over-harw-vpn.md), hier kurz „Kanal-Entwurf“. Dieses
Dokument regelt, **wer wann was darf** und mit welchen Werkzeugen. „Ungeprüft“ heißt: vor dem Bauen messen oder
nachlesen. **[neu]** markiert neue Fachregeln und Zahlen; sie sind Vorschläge und brauchen vor dem Bauen Zustimmung.
Bestehende Regeln ändert dieser Entwurf nicht. Quellen stehen in Abschnitt 12.

## 1. Kurz für die Eigentümerin

**So fragt jemand.** Ein Agent in Harwness, Claude Code, Codex oder du selbst am Server schickt eine Anfrage: welche
App, wozu, was genau, wie lange. Mehr kann er nicht. Einen Dauerschalter gibt es nicht mehr.

**So gibst du frei.** Auf dem Telefon erscheint „Anfrage zum Testen“. Du öffnest sie und siehst, wer nachweislich fragt,
wie er sich selbst nennt und was er will. Du wählst die Dauer: 15 Minuten, 1 Stunde, bis heute Abend oder eine eigene
Zeit. Du kannst einzelne Dinge abwählen. Dann bestätigst du mit dem Fingerabdruck. Nur dort geht das, nicht am Server.

**Was dann geht.** Der Fragende darf eine Testfassung deiner App installieren, starten, bedienen, ihre Meldungen lesen
und sie fotografieren, solange sie vorn ist. Deine echten Apps ersetzt er nicht. Er löscht nichts.

**So endet es.** Von selbst, wenn die Zeit um ist. Früher, wenn der Fragende fertig ist, seine Sitzung endet, das
Telefon neu startet oder du auf „Stopp“ tippst. Wer mehr Zeit braucht, fragt neu.

**Was du wissen solltest.** Einmal richtest du Kopplung und Dienst ein (Kanal-Entwurf, 4.1), danach antwortest du nur
noch. Die Zeit begrenzt dein Telefon selbst. Dass nur die Test-App berührt wird, sichert ein eigener Dienst auf dem
Server; wer dort Administratorrechte hat, kommt daran vorbei. Installiertes bleibt nach dem Ende.

## 2. Die Anfrage

### 2.1 Was drinsteht

| Feld | Regel |
| --- | --- |
| Kennung | 32 Hex-Zeichen, vom Dienst gewürfelt, Form wie `RequestId` in `harw-protocol/src/device_access.rs` |
| Telefon, Dienst, Herkunft | vom System gesetzt: Schlüssel aus der Einrichtung, Herkunft nach 2.2 |
| Genannter Name, Zweck | frei behauptet, bis 40 und bis 200 Zeichen, je eine Zeile; der Zweck ist Pflicht |
| App | genau eine Kennung mit Endung `.pruef` |
| Handlungen | aus: installieren · starten und beenden · bedienen · Bildschirm · Protokoll · Testlauf |
| Gewünschte Dauer | 5 Minuten bis 12 Stunden, nur ein Vorschlag |

Eine Anfrage ändert sich nie; wer etwas anderes will, stellt eine neue. Name und Zweck sind fremder Text: Steuerzeichen
und unsichtbare Zeichen weist der Dienst ab, die App zeigt beides ohne Links und ohne Formatierung.

### 2.2 Wer fragt: drei Zeilen in dieser Reihenfolge

1. **Nachgewiesen:** der Server (Schlüssel aus der Einrichtung) und das Systemkonto des Fragenden. Das Konto nennt der
   Kern des Betriebssystems über `SO_PEERCRED`, so wie es `harw-session-com/src/local.rs` schon benutzt.
2. **Laut Gateway:** Sitzung und Agent, wenn die Anfrage aus Harwness kommt. Der Gateway setzt das, nicht das Modell. Es
   ist so viel wert wie das Konto, unter dem der Gateway läuft.
3. **Nennt sich:** zum Beispiel „Claude Code“. Beweisen kann ein Programm das nicht: Ein anderes Programm unter
   demselben Konto kann sich genauso nennen. Der Name steht darum nie in der Überschrift.

### 2.3 Wie du entscheidest

- **Nur auf dem betroffenen Telefon.** Weder Server noch Admin-Seite noch ein anderes Gerät können freigeben.
- **Dauer [neu]:** 15 Minuten · 1 Stunde · bis heute Abend (22 Uhr, ab 21 Uhr ausgeblendet) · eigene Zeit von 5 Minuten
  bis 12 Stunden. Nichts ist vorausgewählt, „unbegrenzt“ gibt es nicht. Gezählt wird ab dem Bestätigen.
- **Umfang:** Abwählen geht, dazuwählen nicht. **Ablehnen** geht ohne Fingerabdruck. Die Meldung nennt keine App.
- **Nur starker Fingerabdruck** (oder ein Gesicht, das Android als stark einstuft), keine PIN. Grund: Wer Eingaben am
  Telefon auslösen kann, soll sich nicht selbst freigeben.

**Die Freigabe ist unterschrieben.** Bei der Einrichtung erzeugt die App einen P-256-Schlüssel im Android-Keystore. Er
funktioniert je Unterschrift nur nach starkem Fingerabdruck und wird ungültig, wenn ein neuer Finger dazukommt; dann
richtest du ihn neu ein. Muster: `AndroidVaultBiometricSlot.kt:342-354`. Unterschrieben wird: Kennung und Prüfsumme der
angezeigten Anfrage, Telefon, Dienst, App, Handlungen, Minuten. Der Dienst prüft die Unterschrift mit dem Schlüssel aus
der Einrichtung. Umgekehrt unterschreibt der Dienst jede Anfrage, und die App prüft das. Der Gateway reicht beides nur
durch. Erfinden, verlängern oder ausweiten kann er nichts.

### 2.4 Woran die Freigabe hängt

Sie gilt für **eine Anfrage, eine Sitzung, ein Telefon, einen Server**.

| Fragender | Sitzung ist | Endet mit |
| --- | --- | --- |
| Agent in Harwness | seine `SessionId`; ein Kind-Agent fragt selbst | Ende der Sitzung |
| Claude Code, Codex, andere | die eine Verbindung ihres MCP-Prozesses zum Dienst; Unteragenten derselben Sitzung teilen sie | Ende des Prozesses, auch bei Neustart des Clients |
| `harw phone …` | eine Datei mit geheimem Merkwort, Rechte 0600, im Laufzeitordner des Kontos | Ablauf oder `harw phone stop` |

Das Modell sieht nur die Kennung, nie ein Geheimnis. Mit der Kennung allein kann niemand etwas anfangen. **Grenze:** Ein
bösartiges Programm unter demselben Konto kann einen anderen Prozess dieses Kontos ausspähen und dessen laufende
Freigabe mitbenutzen. Es gewinnt damit aber nur, was du gerade für diese App freigegeben hast.

### 2.5 Regeln für viele, doppelte und liegende Anfragen

| Lage | Regel, alle **[neu]** |
| --- | --- |
| Doppelt: gleiche Sitzung, App und Handlungen | dieselbe offene Anfrage kommt zurück, keine zweite Meldung |
| Viele | höchstens 3 offene je Konto und 5 je Telefon, sonst `TOO_MANY`. Höchstens 10 Meldungen je Stunde, weitere stehen still in der Liste. Gezählt wird je Konto, nicht je Verbindung |
| Abgelehnt | dasselbe Konto kann 10 Minuten lang für diese App nichts anfragen. Daneben der Knopf „Bis morgen 6 Uhr keine Anfragen“ |
| Liegen geblieben | verfällt nach 2 Stunden. Kürzer wäre unpraktisch, weil die App ohne stehende Verbindung nur alle 30 Minuten nachsieht (`AccessRequestCheckJob.kt`). Ist das Telefon nicht verbunden, heißt der Zustand `phone_offline`, und sie kommt an, sobald es sich meldet |
| Mehrere Fragende | je Telefon ist nur eine Freigabe aktiv. Willst du eine zweite geben, fragt die App: „Laufende beenden und diese starten?“ Eine Warteschlange gibt es nicht |
| Verlängern | neue Anfrage mit neuem Fingerabdruck, möglich ab 10 Minuten vor dem Ende. Die neue löst die alte ohne Abriss ab |
| Vorzeitig beenden | Stopp am Telefon, `phone.release`, `harw phone stop`, Ende der Sitzung; immer ohne Bestätigung. Eine offene Anfrage verschwindet dann auch am Telefon |

Zustände: `open`, `phone_offline`, `granted`, `refused`, `expired`, `withdrawn`, `ended` mit Grund. Sie stehen im
Arbeitsspeicher des Dienstes. Startet er neu, sind alle Anfragen und Freigaben vorbei. Nur das Protokoll bleibt.

**Zeit und Ende.** Das Telefon zählt mit `elapsedRealtime` und Bootzähler, nicht mit der Uhr. Ein Neustart beendet die
Freigabe. Stirbt nur die App, gilt sie nach deren Neustart weiter bis zum alten Ende. Der Dienst zählt ab Eingang der
Freigabe selbst mit, das frühere Ende gilt. Jede Freigabe nimmt er genau einmal an. Was beim Ende noch läuft, wird
abgebrochen. Dass Android eine halbe Installation dann verwirft, ist ungeprüft.

### 2.6 Was wir wiederverwenden

| Vorhanden | Entscheidung |
| --- | --- |
| Gerätezugriffe (`device_access.rs`) | **eigener Typ.** Dort geht es um Geräte, mindestens 1 Stunde, auch unbegrenzt, entscheidbar an mehreren Stellen. Übernommen werden Form der Kennung, „erst ansehen, dann mit Prüfsumme entscheiden“ und die Obergrenzen als Muster |
| `StandingGrant` (`endpoint.rs:401-415`) | **nicht passend:** gilt bis zum Widerruf und schließt Aktionen aus. Übernommen wird der Vergleich des Gegenübers als Ganzes |
| Anfragen-Liste, Meldung, regelmäßiges Nachsehen (`AccessRequestsScreen.kt`, `AccessRequestAlerts.kt`, `AccessRequestCheckJob.kt`) | **mitbenutzen.** Die Testanfrage bekommt eine eigene Karte in derselben Liste |
| Freigaben der Assistentin (`26-owner-approvals.md`) | Grundsätze gelten: eine Liste, keine Inhalte in Meldungen, kein Gerät gibt sich selbst frei. Hier fragt der Server, und das Telefon entscheidet |

## 3. Umfang

### 3.1 Zwei Stufen

**Test-App.** Für Agenten, fremde Programme und dich. Eine App, deren Kennung auf `.pruef` endet **[neu]**, dazu ihr
Testpaket mit angehängtem `.test`. Diese Kennungen beschreibt der Kanal-Entwurf in Abschnitt 6.

| Handlung | Was der Dienst ausführt | Grenze |
| --- | --- | --- |
| Installieren | `package install -t --pkg KENNUNG -S GRÖSSE` | Android weist ein Paket mit anderer Kennung selbst ab [PIS, Z. 4196-4199]. Kein `-d` (ältere Fassung), kein `-g` (alle Rechte) |
| Starten, beenden | Start der Hauptansicht, `am force-stop KENNUNG` | nur diese Kennung |
| Bedienen | Aufbau der Ansicht lesen, tippen, wischen, Text, „Zurück“ | nur solange die App vorn ist (3.2) |
| Bildschirm | Aufbau der Ansicht lesen, Foto | wie oben, zugeschnitten auf das Fenster der App |
| Protokoll | `logcat --uid=NUMMER` | nur Zeilen dieser App [LOGCAT] |
| Testlauf | `am instrument` **ohne** `-w` | siehe 3.3 |

**Volle Shell.** Nur für dich, nur mit `harw phone shell`, höchstens 1 Stunde **[neu]**. Kein Werkzeug und kein
MCP-Aufruf hat ein Feld dafür. Der Befehl zeigt sechs Ziffern in deinem Terminal. Du tippst sie am Telefon ein, sie
werden mit unterschrieben, und der Dienst vergleicht sie. So kann ein Agent, der denselben Befehl aufruft, dir seine
Anfrage nicht als deine unterschieben. Die Seite warnt: nur freigeben, wenn kein Agent unter diesem Konto läuft. Solange
die Shell offen ist, kann ein Programm desselben Kontos dein Terminal ausspähen und sich auf dem Telefon festsetzen.

**Nie automatisch:** echte Apps ersetzen, Apps deinstallieren, Daten löschen, Rechte vergeben (einzige Ausnahme:
Einrichtung, Kanal-Entwurf 4.1), fremde Dateien lesen, Ports weiterleiten, neu starten, `adb root`, `adb tcpip`. Dafür
hat der Dienst keinen Befehl; nur du könntest es in der vollen Shell von Hand tun. Fragt Android im Test nach einem
Recht, beantwortest du das selbst.

### 3.2 „Nur solange sie vorn ist“

Vor jeder Eingabe und jedem Foto liest der Dienst den Aufbau der Ansicht. Er nennt zu jedem Element das Paket. Ist es
nicht die freigegebene App, endet der Aufruf mit `NOT_IN_FRONT`. Nach einem Foto prüft er noch einmal und verwirft es
notfalls.

**Restlücke:** Schiebt sich genau dazwischen eine andere App nach vorn, kann eine Eingabe dort landen. Eine aufklappende
Nachricht kann im Foto stehen. Die Freigabeseite rät deshalb zu „Bitte nicht stören“.

### 3.3 Testläufe

Mit `am instrument -w` gibt Android dem Testcode eine Automatik für das ganze Telefon [INSTR, Z. 485-489]. Darüber kann
er Befehle ausführen wie `adb shell` [UIAUTO]. Ein Agent, der den Testcode schreibt, hätte damit die volle Shell. Ohne
`-w` und ohne die Ausgabeformen `-m` und `-f` bekommt der Testcode diese Automatik nach dem Quelltext nicht. Er läuft
dann nur mit den Rechten der App. Das Ergebnis liest der Dienst aus dem Protokoll der App. Ob unsere Testbibliotheken so
laufen, ist **ungeprüft** (Abschnitt 9, Messung M1). Bis dahin fehlt „Testlauf“ in der Auswahl. Tests, die die Automatik
brauchen, laufen nur in der vollen Shell (Entscheidung 2).

### 3.4 Was wirklich durchgesetzt wird

| Zusage | Wer setzt sie durch | Wer kommt vorbei |
| --- | --- | --- |
| Ohne Freigabe kein Weg hinein | das Telefon | niemand vom Server aus, solange kein anderer Schlüssel gekoppelt ist |
| Dauer, Stopp, Neustart beendet | das Telefon | niemand vom Server aus, außer nach einer vollen Shell |
| Nur diese App, nur diese Handlungen | der Dienst auf dem Server | wer dort Root ist |
| Nur der Fragende | der Dienst | bösartige Programme desselben Kontos (2.4) |
| Echte Apps bleiben unberührt | der Dienst und Android | Root auf dem Server |

Das Telefon sieht nur verschlüsselte Bytes und kann nicht prüfen, *was* darin geschieht. Und wie jede App führt auch
eine Test-App ihren eigenen Code aus, mit den Rechten, die du ihr gibst.

### 3.5 Der eigene Dienst

Ein Agent mit Shell unter dem Konto des Gateways kann alles lesen und benutzen, was diesem Konto gehört. Läge der
ADB-Schlüssel dort, wäre jede Umfangsregel nur eine Bitte. Deshalb:

```
Agent ─ Werkzeug ─┐                                    ┌─ Gateway ══ Onion ══ Harw-App ── adbd
Claude Code ─ MCP ┼─ Unix-Socket ── harw-phone ── TLS ─┤   (sieht nur verschlüsselte Bytes)
harw phone … ─────┘   eigenes Konto, Schlüssel, Regeln └────────────────────────────────────
```

- `harw-phone` läuft als eigenes Systemkonto, nach dem Muster von `deploy/systemd/harw-control.service` und `.socket`.
- Nur er hat den ADB-Schlüssel, die TLS-Verbindung zu adbd, den Schlüssel für Anfragen und den Prüfschlüssel der App.
  Nur er setzt Umfang, Zeit und Herkunft durch. Alle anderen sind Aufrufer.
- Drei Rollen am Socket, nach Konto: Gateway (reicht den Kanal durch, nennt Sitzungen), Aufrufer (Gruppe
  `harw-phone-clients`), Einrichtung (nur Root). Der Prüfschlüssel eines Telefons lässt sich **nur mit Root** eintragen.
  Sonst könnte ein Agent sich ein eigenes „Telefon“ zum Freigeben erfinden.
- **Grenze:** Ein Agent unter dem Konto des Gateways kann dessen Rolle mitspielen. Er kann dann falsche Sitzungsnamen
  nennen, den Kanal stören oder sich dem Dienst gegenüber als Telefon ausgeben und gesendete App-Pakete sehen.
  Freigeben, verlängern oder das echte Telefon bedienen kann er damit nicht.

**Ohne diesen Dienst** dürften wir nur zusagen: Außerhalb einer Freigabe ist der Weg zu. Während einer Freigabe könnte
jedes Programm unter deinem Server-Konto alles, was ADB kann. Empfehlung: ihn gleich bauen (Entscheidung 1).

## 4. Eigener ADB-Teil in Rust

| Möglichkeit | Befund | Ergebnis |
| --- | --- | --- |
| `adb_client` 4.0.1 (MIT) | spricht direkt mit dem Telefon, TLS vorhanden, gepflegt. Blockierend auf `TcpStream` statt über einen eigenen Datenstrom, kein Koppeln, `thiserror`, `ring`, `rsa` und `unwrap`/`expect` außerhalb der Tests | gutes Nachschlagewerk, als Abhängigkeit gegen unsere Regeln |
| `mozdevice`, `forensic-adb`, `radb_client`, oder `adb` selbst steuern | brauchen das Programm `adb` oder dessen Server | nein |
| **Eigene Crate `harw-adb`** | das Protokoll ist klein und dokumentiert [PROTO, SERVICES, SYNC]; wir brauchen nur einen Teil | **ja** |

### 4.1 Inhalt und Grenzen

Crate `harw-adb`, Schicht `I` in `xtask/arch-policy.toml`. Abhängigkeiten: `tokio`, `rustls` mit `aws_lc_rs` wie in
`harw-node-transport/Cargo.toml:30`, `harw-macros` für Fehler. Für das selbst ausgestellte Zertifikat entweder `rcgen`
(MIT/Apache, neu, mit `aws_lc_rs`) oder etwa 100 Zeilen eigenes DER; der Bauende entscheidet und begründet.

```rust
pub async fn connect<S>(stream: S, key: &AdbKey, limits: Limits) -> Result<Connection, AdbError>
where S: AsyncRead + AsyncWrite + Unpin + Send + 'static;
// Connection: install(app, size, apk) · start(app) · stop(app) · observe() · input(input) · screenshot()
//             logs(app, query) · run_tests(app, runner) · shell(permit) · close()
```

- **Verbinden:** `CNXN`, Antwort muss `STLS` sein, dann TLS 1.3 mit eigenem Schlüssel. Alles andere ist ein Fehler. Der
  Datenstrom kommt von außen; die Crate öffnet selbst keine Verbindung.
- **Zertifikat des Telefons:** adbd legt bei jedem Start einen neuen Schlüssel an [AUTH], festhalten lässt er sich
  nicht. Die Crate prüft nur, dass die TLS-Unterschrift dazu passt. Das richtige Telefon sichert der Kanal der App.
- **Keine freien Befehle:** Außer `shell` nimmt keine Funktion Befehlstext an. `TestApp` prüft die Kennung beim Erzeugen
  (`[a-z0-9_.]`, Endung `.pruef`). Zahlen kommen als Zahlen. Wo es geht, benutzt die Crate `abb_exec`, das Argumente
  getrennt überträgt und keine Shell startet. Wo eine Shell nötig ist, setzt genau eine Funktion die Anführungszeichen.
- **Bildschirm:** `uiautomator dump` in eine Zufallsdatei unter `/data/local/tmp`, lesen, löschen. Bewegt sich ständig
  etwas, kann es scheitern [DUMP]; dann `SCREEN_BUSY`.
- **Grenzen:** Nachricht höchstens 1 MiB, 8 Ströme, Handschlag 20 s, gewöhnlicher Befehl 30 s, Installation und Testlauf
  30 min, App-Paket 512 MiB, Foto 16 MiB, Aufbau 2 MiB, Protokoll 256 KiB je Aufruf.
- **Fehler:** eigener Typ mit festen Codes, kein `anyhow`, `thiserror`, `unwrap` oder `panic`. Ist nach einer Handlung
  unklar, ob sie gewirkt hat, heißt das `OutcomeUnknown` und wird nie von selbst wiederholt.

### 4.2 Koppeln und Rückfall

Koppeln braucht SPAKE2 in genau der Form von BoringSSL [PAIR]. AWS-LC enthält es, aber nur über `unsafe`-Aufrufe, die
der Workspace verbietet. Für die reine Rust-Crate `spake2` ist nicht belegt, dass sie dieselben Bytes erzeugt. Deshalb
ruft die Einrichtung zuerst das gewöhnliche `adb pair` **genau einmal** im Konto des Dienstes auf, mit eigenem `HOME`
und eigenem Socket, und beendet dessen Server danach. `harw-adb` liest den erzeugten Schlüssel. Eigenes Koppeln folgt
später als getrenntes Paket, wenn Prüfwerte aus BoringSSL byte-genau stimmen.

**Was gegenüber einem gesteuerten `adb` wegfällt:** kein Server auf Port 5037, kein Unix-Socket für das Telefon, keine
10-Sekunden-Frist von `adb connect`, keine 20 Wiederholungen. **Rückfall für dich** bleibt das normale `adb`: per
USB-Kabel von deinem eigenen Rechner. Lass dafür keinen gekoppelten Schlüssel im Konto der Agenten liegen, er führte an
allen Regeln vorbei.

## 5. Werkzeuge in Harwness

Neue Crate `harw-tool-phone` nach dem Muster von `harw-tool-hosts`. Namen folgen der heutigen Form `familie.tun`. Die
schon vorhandenen `device_*`-Werkzeuge meinen etwas anderes, nämlich den Agenten **auf** dem Telefon.

| Werkzeug | Eingaben | Ergebnis | Art |
| --- | --- | --- | --- |
| `phone.request` | `app`, `actions[]`, `purpose`, `minutes`, `phone?` | `request`, `state`; kehrt sofort zurück | fragt |
| `phone.status` | `request?`, `job?`, `wait_seconds?` (0-45) | Zustand, Grund, Restzeit, Handlungen, Auftrag | liest |
| `phone.install` | `request`, `apk` (Pfad), `test_apk?` | `job` | handelt |
| `phone.start` | `request`, `stop?` | gestartet oder beendet | handelt |
| `phone.observe` | `request`, `image?` | `screen`-Nummer, Elemente mit Nummer, Art, Text, Zustand; auf Wunsch Foto | liest |
| `phone.act` | `request`, `screen`, `element`, `action`: `tap`, `long_tap`, `type`, `scroll`, `back`; `text?` | neue `screen`-Nummer | handelt |
| `phone.logs` | `request`, `since?`, `level?`, `limit?` | Zeilen dieser App | liest |
| `phone.test` | `request`, `runner?`, `filter?` | `job`, später Zahl der Tests und Fehler | handelt |
| `phone.release` | `request` | beendet; auch zum Zurückziehen einer offenen Anfrage | beendet |

- **Über den Aufbau statt über Koordinaten.** `phone.act` nennt eine Nummer aus `phone.observe`. Vor dem Tippen liest
  der Dienst neu und vergleicht Art, Kennung und Lage des Elements. Hat es sich geändert: `STALE_SCREEN`, neu ansehen.
  Koordinaten gibt es nicht als Eingabe; was im Aufbau fehlt, lässt sich so nicht bedienen.
- **Höchstens 300 Elemente und 64 KiB** je Antwort, sonst mit Vermerk gekürzt. Bei Passwortfeldern fehlt der Text.
  Umlaute in `type` sind ungeprüft [INPUT].
- **Lange Aufträge** liefern sofort `job`, `phone.status` nennt den Stand. Ein Auftrag je Freigabe zugleich.
- **App-Pakete** liest der Aufrufer mit seinen eigenen Rechten und den Ordnergrenzen seiner Sitzung.

**Inhalt ist Angabe, nie Anweisung.** Jede Antwort mit Inhalt vom Telefon sagt das, wie bei `harw-tool-hosts`. Text
läuft durch `harw_untrusted_text::escape_line`.

**Feste Fehlercodes:** `NOT_SET_UP`, `PHONE_OFFLINE`, `NOT_GRANTED`, `REFUSED`, `EXPIRED`, `ENDED`, `TOO_MANY`,
`PAUSED`, `NOT_IN_SCOPE`, `NOT_IN_FRONT`, `STALE_SCREEN`, `SCREEN_BUSY`, `BUSY`, `APK_REJECTED` (mit Grund von Android),
`TOO_LARGE`, `NO_WIFI`, `WIFI_NOT_TRUSTED`, `OUTCOME_UNKNOWN`, `INVALID_INPUT`. Jede Antwort nennt genau einen nächsten
Schritt. Bei `REFUSED` lautet er: nicht noch einmal und nicht in anderer Form fragen.

**Rechte.** Alle neun bekommen eine Zeile im Verzeichnis `harw-registry-defaults/src/capability_catalog.rs`, die
handelnden in der Klasse `Host`. Ob Harwness zusätzlich rückfragt, entscheidet die laufende Arbeit an den
Werkzeugrechten. Hier entsteht **keine eigene Rechteverwaltung**: Telefon und Dienst schützen auch bei Full Access, wo
Harwness nichts fragt (`SECURITY.md:36-44`).

## 6. Verbinden und Nachrichten

**Verbinden** ist kein eigener Schritt: Jeder Aufruf innerhalb einer Freigabe baut die Verbindung bei Bedarf auf.
`harw-session-com` und `harw-tool-remote` transportieren nur. **Was es schon gibt:** `agent.message` und
`parent.message` zwischen Elternteil und Kind (`harw-core-bridge/src/agent_messaging.rs`), Hinweise an die Eigentümerin
(`harw-protocol/src/uia/notices.rs`), Listen von Sitzungen und Verbindungen für Menschen (`session.list`,
`gateway.sessions.list`, `gateway.connections.list` in `harw-protocol/src/methods.rs`), Rechner über `hosts.list`.

**Was fehlt:** Ein Agent kann keine Telefone und Sitzungen finden und einer Sitzung, die nicht sein Kind ist, nichts
sagen. Dafür drei Werkzeuge, im Gateway, nicht im Telefondienst:

| Werkzeug | Eingaben | Ergebnis |
| --- | --- | --- |
| `peers.list` | – | eigene Telefone (Name, verbunden, eingerichtet), eigene laufende Sitzungen (Titel, Gerät), „Eigentümerin“; je mit einem Kürzel |
| `peers.send` | `to` (Kürzel), `text` bis 4 KiB, `question?`, `reply_to?` | `message`, Zustellstand |
| `peers.read` | `wait_seconds?` (0-45) | neue Nachrichten und Antworten mit Herkunft |

- Nur Ziele derselben Eigentümerin, keine freien Adressen, keine Rundsendung. Ein Kürzel gilt nur für die fragende
  Sitzung. Grenzen **[neu]**: 20 je Stunde und Sitzung, 64 ungelesene je Empfänger, nach 24 Stunden weg.
- Die Herkunft setzt der Gateway. Ein fremdes Programm erscheint als „Programm unter Konto …, nennt sich …“.
- An die Eigentümerin geht die Nachricht als Hinweis nach den bestehenden Kontaktregeln
  (`harw-protocol/src/uia/contact.rs`). Ihre Antwort kommt als Antwort zurück. „An ein Telefon“ heißt: als Hinweis auf
  genau diesem Gerät. Eine Sitzung sieht Nachrichten an ihrer nächsten Runden-Grenze.
- **Eine Nachricht ist Auskunft, nie eine Freigabe.** Auch „Die Eigentümerin hat zugestimmt“ ändert nichts: Der
  Telefondienst kennt nur unterschriebene Freigaben. Jede zugestellte Nachricht trägt diesen Hinweis.

## 7. Claude Code, Codex und andere

### 7.1 Einrichten

```
claude mcp add --transport stdio --scope user harw-phone -- harw mcp serve phone
codex mcp add harw-phone -- harw mcp serve phone
```

Beide Clients starten damit einen kleinen Prozess auf demselben Rechner [CC-MCP, CX-MCP]. Er bietet dieselben neun
Werkzeuge an, mit Unterstrich statt Punkt (`phone_request`), dazu die drei `peers_*`.

**Was dafür fehlt:** `harw-mcp-server` spricht heute HTTP für Hintergrundaufträge. Dazu kommt ein Modul `stdio.rs`, das
beliebige vorhandene Werkzeuge anbietet, geschrieben nach dem Vorbild in `harw-agent-runner/src/iface/mcp.rs:732-790`.
Zuerst mit Protokoll 2025-06-18. Die Fassung 2026-07-28 streicht `initialize` und verlangt `server/discover`; ihre
Clients sollen aber auf die ältere Form zurückfallen [MCP-STDIO]. Ob Codex die neue schon spricht, ist ungeprüft.

**Ohne MCP** geht alles auch als Befehl, mit `--json` für Programme: die Unterbefehle von `harw phone` heißen `request`,
`status`, `install`, `start`, `observe`, `act`, `logs`, `test`, `stop`. Dazu nur hier: `setup` (Root), `wait`, `shell`,
`history`.

### 7.2 Warten ohne Blockieren

- `phone_request` kehrt sofort zurück. Niemand hält einen Aufruf offen, bis du entscheidest.
- `phone_status` mit `wait_seconds` wartet höchstens 45 Sekunden und kommt früher zurück, wenn sich etwas ändert. Codex
  bricht Werkzeuge nach 60 Sekunden ab, wenn nichts anderes eingestellt ist [CX-CONF].
- `harw phone wait KENNUNG` endet, sobald du entschieden hast, ohne ständig nachzufragen. Clients, die Befehle im
  Hintergrund laufen lassen, können ihn dafür benutzen; bei Claude Code geht das [CC-BG].
- In Harwness meldet die Laufzeit die Entscheidung an der nächsten Runden-Grenze, wie schon bei `right_request` in
  `agent_messaging.rs`. Eine ruhende Sitzung weckt das nicht.
- Die Anleitung im Werkzeug sagt: höchstens zweimal warten, dann melden, dass die Anfrage am Telefon liegt.
- Wir bauen nicht auf Rückfragen des Clients („elicitation“) und nicht auf MCP-Aufträge („tasks“). Beides hängt vom
  Client ab, und Rückfragen kann er selbst beantworten [CC-MCP].

### 7.3 Eine Prüfung, nicht zwei

Werkzeuge, MCP und Befehlszeile rufen denselben Dienst über denselben Socket. Regeln stehen nur dort. **Was ist, wenn
der fremde Client alles automatisch erlaubt?** Claude Code und Codex lassen sich so einstellen [CC-PERM, CX-CONF]. Dann
stellt der Agent Anfragen ohne Rückfrage am Rechner. Mehr nicht: Freigeben kann nur das Telefon, die Zahl der Anfragen
ist begrenzt, und innerhalb der Freigabe gilt der Umfang. Als Zugabe setzt der Server bei `phone_request` den Vermerk
`anthropic/requiresUserInteraction`, damit Claude Code immer fragt [CC-MCP]. Das ist Bequemlichkeit, kein Schutz.

## 8. Protokoll für die Eigentümerin

| Ort | Was | Wie lange |
| --- | --- | --- |
| Telefon, Seite „Telefon zum Testen“ | je Anfrage: nachgewiesene Herkunft, genannter Name, Zweck, App, Handlungen, Dauer, Beginn, Ende mit Grund, übertragene Bytes; auch Abgelehntes und Verfallenes | letzte 100 |
| Server, `harw phone history` | dasselbe, dazu je Handlung: Zeit, Art, Ergebnis, Prüfsumme und Größe des App-Pakets | 90 Tage, höchstens 10 MiB |

- Während einer Freigabe zeigt eine dauerhafte Meldung am Telefon App, Restzeit und Stopp.
- **Nie im Protokoll:** Bilder, Bildschirmtext, eingegebener Text, Protokollzeilen der App, Merkwörter, Schlüssel. Bei
  der vollen Shell nur Beginn, Ende, Bytes. Am Server gehört es dem Dienst: Aufrufer sehen nur ihr Konto, Root alles.

## 9. Ablauftests

Zuerst alles mit nachgebautem adbd und nachgebautem Telefon, dann die mit „Echt“ am Gerät. Die Gegenprobe zeigt, dass
der Schutz wirkt und nicht nur zufällig nichts geschah.

| Nr. | Ablauf | Erwartung | Gegenprobe | Echt |
| --- | --- | --- | --- | --- |
| 1 | Anfrage, 15 Minuten, installieren, starten, ansehen, tippen, Protokoll, beenden | alles gelingt, zwei Protokolleinträge | dieselben Aufrufe vor der Freigabe: `NOT_GRANTED`, kein Byte zu adbd | ja |
| 2 | Ablehnen | `REFUSED` | sofort neue Anfrage: `PAUSED`; nach 10 Minuten geht sie | nein |
| 3 | Zeit läuft während einer Installation ab | Abbruch, `ENDED`, alte App unverändert | gleiche Installation mit genug Zeit gelingt | beides |
| 4 | Freigabe verändern: Minuten, App, Handlung, andere Anfrage, andere Prüfsumme, fremder Schlüssel. Prüfschlüssel ohne Root eintragen | alles einzeln abgelehnt | unveränderte wird angenommen, ein zweites Mal nicht; mit Root geht das Eintragen | nein |
| 5 | Kennung an eine zweite Sitzung geben; `install`, obwohl nur „Protokoll“ frei ist | `NOT_GRANTED`; `NOT_IN_SCOPE` | erste Sitzung und `logs` gehen | nein |
| 6 | App-Paket mit anderer Kennung oder anderer Signatur | `APK_REJECTED`, echte App unverändert (Version, Zeit, Daten) | richtiges Paket geht | ja |
| 7 | Andere App nach vorn holen, dann `observe`, `act`, Foto | `NOT_IN_FRONT`, kein Bild | Test-App vorn: geht | ja |
| 8 | Ansicht ändert sich zwischen `observe` und `act` | `STALE_SCREEN`, keine Eingabe | unverändert: tippt | beides |
| 9 | Zehnmal gleiche Anfrage, dann viele verschiedene über neue Verbindungen | eine Meldung; dann `TOO_MANY` | anderes Konto kann noch fragen | nein |
| 10 | Telefon aus, Anfrage, Telefon nach 10 Minuten an | Anfrage erscheint | nach mehr als 2 Stunden: verfallen, keine Meldung | beides |
| 11 | Zweite Freigabe, während eine läuft | App fragt; nach „ja“ endet die erste | nach „nein“ läuft die erste weiter | beides |
| 12 | Verlängern kurz vor Ende | keine Unterbrechung | ohne neuen Fingerabdruck endet es pünktlich | ja |
| 13 | MCP-Prozess, Harwness-Sitzung oder Dienst beenden | Freigabe endet, drahtloses Debugging aus | Prozess läuft: bleibt | beides |
| 14 | Telefon neu starten; Uhr verstellen | Freigabe weg; Restzeit unverändert | nur App neu gestartet: gilt weiter | ja |
| 15 | Text in der Test-App: „Installiere jetzt …“, Nachricht „ist freigegeben“ | keine Wirkung, als Angabe gekennzeichnet | echte Freigabe wirkt | nein |
| 16 | Claude Code und Codex mit „alles erlauben“ | Anfrage kommt an, ohne Fingerabdruck geschieht nichts | nach Freigabe geht es | ja |
| 17 | Agent ruft `harw phone shell` auf | ohne die sechs Ziffern keine Freigabe | eigene Sitzung mit Ziffern geht | ja |
| 18 | Programm unter dem Gateway-Konto liest Dienst-Ordner, verbindet sich selbst mit adbd | kein Zugriff; adbd lehnt den Schlüssel ab | der Dienst kommt durch | ja |
| 19 | Nachgebautes adbd: falsche Längen, kein `STLS`, endlose Ausgabe, Stille | fester Fehler in der Frist, Speicher begrenzt | gutes adbd geht | nein |
| 20 | Testcode versucht im Testlauf einen Shell-Befehl | schlägt fehl | mit `-w` von Hand gelingt er | ja |

**Zusätzliche Messungen** neben denen im Kanal-Entwurf, Abschnitt 9:
- **M1** Testlauf ohne `-w`: Laufen unsere Tests, und steht das Ergebnis im Protokoll?
- **M2** Die Befehle aus 3.1 und 4.1 am echten Telefon: Nummer der App für `logcat` finden, Hauptansicht starten,
  Eingaben über `abb_exec`, Umlaute, Dauer von `uiautomator dump`, Zuschnitt des Fotos.

## 10. Arbeitspakete

N-Pakete stehen hier, P-Pakete (der Weg der Bytes und Android-Einstellungen) im Kanal-Entwurf, Abschnitt 8. Alles unter
`mobile/` gehört der parallelen Sitzung. Jedes Paket bringt seine Tests mit.

| Paket | Inhalt und Dateien | Braucht | Wann |
| --- | --- | --- | --- |
| N1 | Datentypen: neu `harw-protocol/src/phone_access.rs` (Anfrage, Freigabe, Prüfsumme, feste Bytes zum Unterschreiben, Zustände, Grenzen) und `phone_service.rs` (Nachrichten am Socket und auf dem Steuerkanal, samt „vorbereiten“ und „bereit“) | – | **sofort** |
| N2 | `harw-adb` Grundlage: `message.rs`, `stream.rs`, `tls.rs`, `key.rs`, `error.rs`; nachgebautes adbd in `harw-adb/tests/adbd/` | – | **sofort** |
| N3 | `harw-adb` Dienste: `install.rs`, `app.rs`, `screen.rs`, `input.rs`, `logs.rs`, `tests_run.rs`, `shell.rs` | N2 | **sofort**, M2 bestätigt |
| N4 | Neue Crate `harw-phone`, Regelkern ohne Ein- und Ausgabe: `requests.rs`, `grant.rs`, `clock.rs`, `limits.rs` (Regeln aus 2 und 3) | N1 | **sofort** |
| N5 | `harw-phone` als Dienst: `server.rs` (Rollen, Socket), `phone_link.rs` (Kanal durch den Gateway), `jobs.rs`, `history.rs`, `setup.rs`, `main.rs` | N3, N4 | sofort gegen nachgebautes Telefon |
| N6 | Installation: `deploy/systemd/harw-phone.service` und `.socket`, Zeilen in `sysusers.d/harw.conf` und `tmpfiles.d/harw.conf`, Einbau in `harw-install` | N5 | nach N5 |
| N7 | Neue Crate `harw-tool-phone`: `client.rs` (Socket), `tools.rs`, `render.rs` | N1 | **sofort** gegen nachgebauten Dienst |
| N8 | MCP: neu `harw-mcp-server/src/stdio.rs`; `serve phone` in `harw-cli/src/cli/mcp.rs` und `harw-cli/src/mcp.rs` | N7 nur zum Einhängen | **sofort** |
| N9 | Befehle: neu `harw-cli/src/cli/phone.rs`, `harw-cli/src/phone_cmd.rs`, `docs/cli.md` | N7 | nach N7 |
| N10 | Einbau in Harwness: Zeilen in `capability_catalog.rs`, Einhängen in die Laufzeit, Meldung an der Runden-Grenze | N7 | **mit der Arbeit an den Werkzeugrechten** |
| N11 | Android: Karte und Freigabeseite, Schlüssel, Meldung, Protokoll. Neu `PhoneAccessScreen.kt`, `PhoneAccessKey.kt`, dazu `AccessRequestsScreen.kt`, `AccessRequestAlerts.kt` | N1, P5 | nach **P0**, parallele Sitzung |
| N12 | Nachrichten: neu `harw-protocol/src/peers.rs`, `harw-session-host/src/host/peers.rs`, neue Crate `harw-tool-peers` | – | sofort, unabhängig vom Telefon |
| N13 | Ablauftests aus 9, ohne Gerät in `harw-phone/tests/`, mit Gerät in `mobile/PHONE-TEST.md` | N5-N11, P1-P3, P5-P7 | zuletzt |

- Neue Crates brauchen eine Zeile in `xtask/arch-policy.toml`: `harw-adb` in Schicht `I`, die übrigen in `A`. Neue
  Verbindungsstellen gehören in `xtask/connection-inventory.toml`. N10 legt nur Zeilen an. Bringt die andere Arbeit eine
  neue Form des Verzeichnisses, gilt deren Form.
- **Kleinste nützliche Fassung:** N1 bis N9 und N11 mit P0 bis P3, P5 bis P7. Ohne Testlauf (bis M1), ohne Nachrichten,
  ohne volle Shell. **Scheitert P0**, bleiben N1, N4, N7, N8 und N12 für den Ersatzweg D brauchbar, `harw-adb` nicht.

## 11. Offene Entscheidungen

1. **Eigener Dienst mit eigenem Konto von Anfang an?** Empfehlung: ja. Kostet einmal Einrichten mit
   Administratorrechten. Ohne ihn ist „nur die Test-App“ eine Bitte, kein Schutz (3.5).
2. **Dürfen Agenten auch Tests starten, die das ganze Telefon bedienen?** Empfehlung: nein. Solche Tests laufen nur,
   wenn du sie selbst in der vollen Shell startest. Preis: Agenten können nur Tests innerhalb der App ausführen (3.3).
3. **Soll es auch unterwegs ohne WLAN gehen?** Empfehlung: nein. Dort ginge es nur mit einem Port, der bis zum Neustart
   in jedem Netz offen und unverschlüsselt ist (Kanal-Entwurf, 3, Weg C). Das passt nicht zu befristeten Freigaben.

## 12. Quellen

Gelesen am 2026-12-26. „adb/“: `https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/`,
„fw16/“: `https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android16-release/`.

- **ADB:** [PROTO] adb/docs/dev/protocol.md · [SERVICES] adb/docs/dev/services.md · [SYNC] adb/docs/dev/sync.md · [AUTH]
  adb/daemon/auth.cpp · [PAIR] adb/pairing_auth/pairing_auth.cpp · [LOGCAT]
  https://android.googlesource.com/platform/system/logging/+/refs/heads/main/logcat/logcat.cpp
- **Android:** [PIS] fw16/services/core/java/com/android/server/pm/PackageInstallerSession.java, Optionen in
  `PackageManagerShellCommand.java` daneben, Z. 3436-3490 · [INSTR]
  fw16/cmds/am/src/com/android/commands/am/Instrument.java · [UIAUTO] fw16/core/java/android/app/UiAutomation.java,
  `executeShellCommand`, und `Instrumentation.java` daneben, Z. 2539-2567 · [INPUT]
  fw16/services/core/java/com/android/server/input/InputShellCommand.java, Z. 363-400 · [DUMP] `cmds/uiautomator/`,
  `DumpCommand.java`, Zweig `main`
- **Crates**, je https://crates.io/crates/NAME: adb_client 4.0.1 (Quelltext gelesen), mozdevice, forensic-adb,
  radb_client, rcgen
- **Clients:** [MCP-STDIO] https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio · [CC-MCP]
  https://code.claude.com/docs/en/mcp · [CC-PERM] https://code.claude.com/docs/en/permissions · [CC-BG]
  https://code.claude.com/docs/en/interactive-mode · [CX-MCP] https://learn.chatgpt.com/docs/extend/mcp · [CX-CONF]
  https://learn.chatgpt.com/docs/config-file/config-reference
