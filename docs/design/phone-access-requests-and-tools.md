# Telefon zum Testen: Anfragen, Freigaben und Werkzeuge

> Status: Entwurf, nichts davon ist gebaut · Stand: 2026-12-26 · Codebasis: `d89b3e19`

Der technische Weg zum Telefon steht in [adb-over-harw-vpn.md](adb-over-harw-vpn.md), hier kurz „Kanal-Entwurf“. Dieses
Dokument regelt, **wer wann was darf** und mit welchen Werkzeugen. „Ungeprüft“ heißt: vor dem Bauen messen oder
nachlesen. **[neu]** markiert neue Fachregeln und Zahlen; sie sind Vorschläge und brauchen vor dem Bauen Zustimmung.
Bestehende Regeln ändert dieser Entwurf nicht. Quellen stehen in Abschnitt 12.

## 1. Kurz für die Eigentümerin

**So fragt jemand.** Ein Agent in Harwness, Claude Code oder Codex schickt eine Anfrage: welche App, wozu, was genau,
wie lange. Mehr kann er nicht. Einen Dauerschalter gibt es nicht mehr.

**So gibst du frei.** Auf dem Telefon erscheint „Anfrage zum Testen“. Du öffnest sie und siehst, wer nachweislich fragt,
wie er sich selbst nennt und was er will. Du wählst die Dauer: 15 Minuten, 1 Stunde, bis heute Abend oder eine eigene
Zeit. Du kannst einzelne Dinge abwählen. Dann bestätigst du mit dem Fingerabdruck. Nur dort geht das, nicht am Server.

**Was dann geht.** In Stufe 1 darf der Fragende eine Testfassung deiner App installieren, starten, beenden und ihre
Meldungen lesen. In Stufe 2 darf er sie auch ansehen, bedienen und fotografieren, solange sie vorn ist. Deine echten Apps
ersetzt er nicht. Er löscht nichts. Agenten in Harwness können dir und deinen anderen Sitzungen außerdem Nachrichten
schreiben, ab Stufe 1 und ohne Freigabe.

**So endet es.** Von selbst, wenn die Zeit um ist. Früher, wenn der Fragende fertig ist, seine Sitzung endet, das
Telefon neu startet oder du auf „Stopp“ tippst. Wer mehr Zeit braucht, fragt neu.

**Was du wissen solltest.**

- Einmal richtest du Kopplung und Dienst ein (Kanal-Entwurf, 4.1), danach antwortest du nur noch.
- Die Zeit begrenzt dein Telefon selbst. Dass nur die Test-App berührt wird, sichert ein eigener Dienst auf dem Server;
  wer dort Administratorrechte hat, kommt daran vorbei.
- Du gibst einem **Konto** auf dem Server frei, nicht einem einzelnen Programm. Andere Programme desselben Kontos können
  die laufende Freigabe mitbenutzen (2.4).
- **Gib in einer Test-App nie PIN oder Passwörter ein.** Wie sie aussieht, bestimmt, wer sie gebaut hat.
- Installiertes bleibt nach dem Ende.

## 2. Die Anfrage

### 2.1 Was drinsteht

| Feld | Regel |
| --- | --- |
| Kennung | 32 Hex-Zeichen, vom Dienst gewürfelt, Form wie `RequestId` in `harw-protocol/src/device_access.rs` |
| Telefon, Dienst, Herkunft | vom System gesetzt: Schlüssel aus der Einrichtung, Herkunft nach 2.2 |
| Ausgestellt, verfällt | vom Dienst gesetzt, 2 Stunden auseinander **[neu]** |
| Genannter Name, Zweck | frei behauptet, bis 40 und bis 200 Zeichen, je eine Zeile; der Zweck ist Pflicht |
| App | genau eine Kennung mit Endung `.pruef` |
| Handlungen | Stufe 1: installieren · starten und beenden · Protokoll. Stufe 2: bedienen · Bildschirm. Später: Testlauf |
| Gewünschte Dauer | 5 Minuten bis 12 Stunden, nur ein Vorschlag |

Der Dienst unterschreibt alle Felder zusammen. Eine Anfrage ändert sich nie; wer etwas anderes will, stellt eine neue.
Name und Zweck sind fremder Text: Steuerzeichen und unsichtbare Zeichen weist der Dienst ab, die App zeigt beides ohne
Links und ohne Formatierung.

### 2.2 Wer fragt: drei Zeilen in dieser Reihenfolge

1. **Nachgewiesen:** der Server (Schlüssel aus der Einrichtung) und das Systemkonto des Fragenden. Das Konto nennt der
   Kern des Betriebssystems über `SO_PEERCRED`, so wie es `harw-session-com/src/local.rs` schon benutzt.
2. **Laut Gateway:** wenn die Anfrage aus Harwness kommt, Kürzel und Beginn der Sitzung und ob ein Haupt- oder ein
   Kind-Agent fragt. Nur Werte, die der Gateway selbst erzeugt, kein freier Text. Sie sind so viel wert wie das Konto,
   unter dem der Gateway läuft.
3. **Nennt sich:** zum Beispiel „Claude Code“, dazu der Titel der Sitzung. Beides ist frei wählbar: Ein anderes Programm
   unter demselben Konto kann sich genauso nennen, und Titel entstehen aus dem Gespräch (`session.auto_title_*`,
   `session.rename`). Für den Titel gelten dieselben Prüfungen wie für den Zweck. Nichts davon steht in der Überschrift.

### 2.3 Wie du entscheidest

- **Nur auf dem betroffenen Telefon.** Weder Server noch Admin-Seite noch ein anderes Gerät können freigeben.
- **Dauer [neu]:** 15 Minuten · 1 Stunde · bis heute Abend (22 Uhr, ab 21 Uhr ausgeblendet) · eigene Zeit von 5 Minuten
  bis 12 Stunden. Nichts ist vorausgewählt, „unbegrenzt“ gibt es nicht. Gezählt wird ab dem Bestätigen.
- **Umfang:** Abwählen geht, dazuwählen nicht. **Ablehnen** geht ohne Fingerabdruck. Die Meldung nennt keine App.
- **Was die Seite außerdem sagt:** „Gilt für alle Programme unter Konto …“, und ob die Test-App neu ist oder schon auf
  dem Telefon liegt, dann mit ihrem Namen.
- **Nur starker Fingerabdruck** (oder ein Gesicht, das Android als stark einstuft), keine PIN. Grund: Wer Eingaben am
  Telefon auslösen kann, soll sich nicht selbst freigeben.
- **Der Dialog von Android nennt, was du unterschreibst:** App, Minuten, Handlungen und Konto. Die App baut den Text aus
  genau den Bytes, die sie unterschreibt; Platz dafür bieten Untertitel und Beschreibung [BIO].
- **Nichts darf die Seite verdecken.** Ab Android 12 blendet sie fremde Fenster aus (`setHideOverlayWindows` [WIN]),
  davor nimmt sie verdeckte Berührungen nicht an. `FLAG_SECURE` ist auf dieser Seite immer an. Solange sie offen ist,
  hält die App den ADB-Kanal an und sagt es dem Dienst. Er wartet und kann solange nichts starten.

**Die Freigabe ist unterschrieben.** Bei der Einrichtung erzeugt die App einen P-256-Schlüssel im Android-Keystore. Er
funktioniert je Unterschrift nur nach starkem Fingerabdruck und wird ungültig, wenn ein neuer Finger dazukommt; dann
richtest du ihn neu ein. Vorbild sind die Schlüsselregeln in `AndroidVaultBiometricSlot.kt:491-500` und der Dialog in
Z. 342-354. Dort ist es ein AES-Schlüssel zum Verschlüsseln. Neu sind Art und Zweck: `PURPOSE_SIGN` und ein
`CryptoObject` mit `Signature`. Unterschrieben wird: Kennung und Prüfsumme der angezeigten Anfrage, Telefon, Dienst, App,
Handlungen, Minuten. Der Dienst prüft die Unterschrift mit dem Schlüssel aus der Einrichtung.

**Auch der Dienst unterschreibt:** jede Anfrage und jede Nachricht an das Telefon („vorbereiten“, „Ende“, Stand), mit
laufender Nummer. Die App prüft beides. Der Gateway reicht nur durch. Erfinden, verlängern oder ausweiten kann er
nichts. Ablehnen, Pause und Stopp vom Telefon tragen keine Unterschrift, weil sie ohne Fingerabdruck gehen. Wer sie
fälscht, kann nur etwas beenden.

### 2.4 Woran die Freigabe hängt

Sie gilt für **eine Anfrage, eine Sitzung, ein Telefon, einen Server**. Gegen Absicht gesichert ist dabei nur die Grenze
des **Kontos**. Die Sitzung verhindert Verwechslungen und sorgt für ein rechtzeitiges Ende.

| Fragender | Sitzung ist | Endet mit |
| --- | --- | --- |
| Agent in Harwness | seine `SessionId`; ein Kind-Agent fragt selbst | Sitzung geschlossen, archiviert oder gelöscht; beim Kind-Agenten, sobald er fertig ist. Ruhen ist kein Ende |
| Claude Code, Codex, andere | die eine Verbindung ihres MCP-Prozesses zum Dienst; Unteragenten derselben Sitzung teilen sie | Ende des Prozesses, auch bei Neustart des Clients |
| `harw phone …` (Stufe 2) | das ganze Konto: Jedes Programm darin kann sie mit der Kennung benutzen | Ablauf oder `harw phone stop` |

- **Lesen und beenden** darf jedes Programm desselben Kontos, das die Kennung nennt. **Handeln** darf nur die Sitzung.
- Trennt sich der Gateway vom Dienst und ist nach 30 Sekunden **[neu]** nicht zurück, enden alle Freigaben seiner
  Sitzungen. Kommt er zurück, nennt er die Sitzungen, die noch laufen; Freigaben der übrigen enden. Eine später
  fortgesetzte Sitzung fragt neu.
- **Grenze:** Ein Programm unter demselben Konto kann einen anderen Prozess ausspähen oder, unter dem Konto des Gateways,
  dessen Rolle spielen und die Sitzung eines anderen nennen. Dann bedient es das echte Telefon, aber nur in dem Umfang
  und in der Zeit, die du gerade freigegeben hast. Enger wird es nur mit getrennten Konten: eines für den Gateway,
  eines für die Shells der Agenten.

### 2.5 Regeln für viele, doppelte und liegende Anfragen

| Lage | Regel, alle **[neu]** |
| --- | --- |
| Doppelt: gleiche Sitzung, App und Handlungen | dieselbe offene Anfrage kommt zurück, keine zweite Meldung |
| Viele | höchstens 1 offene je Sitzung, 3 je Konto und 5 je Telefon, sonst `TOO_MANY`. Höchstens 10 Meldungen je Stunde, weitere stehen still in der Liste |
| Abgelehnt | das ganze Konto pausiert, für alle Apps: erst 10 Minuten, beim zweiten Mal 1 Stunde, dann bis morgen 6 Uhr. Eine Freigabe oder 24 Stunden ohne Ablehnung setzen das zurück. Du kannst die Pause am Telefon jederzeit aufheben oder selbst „Bis morgen 6 Uhr keine Anfragen“ wählen |
| Liegen geblieben | verfällt nach 2 Stunden. Kürzer wäre unpraktisch, weil die App ohne stehende Verbindung nur alle 30 Minuten nachsieht (`AccessRequestCheckJob.kt`). Ist das Telefon nicht verbunden, heißt der Zustand `phone_offline`, und sie kommt an, sobald es sich meldet |
| Mehrere Fragende | je Telefon ist nur eine Freigabe aktiv. Willst du eine zweite geben, fragt die App: „Laufende beenden und diese starten?“ Eine Warteschlange gibt es nicht |
| Verlängern | neue Anfrage mit neuem Fingerabdruck. In Stufe 1 endet dabei die laufende. In Stufe 2 löst die neue sie ab 10 Minuten vor dem Ende ohne Abriss ab |
| Vorzeitig beenden | Stopp am Telefon, `phone.release`, `harw phone stop`, Ende der Sitzung; immer ohne Bestätigung. Eine offene Anfrage verschwindet dann auch am Telefon |

**Das Telefon setzt diese Regeln selbst noch einmal durch.** Sonst könnte jemand über den Gateway alte, echt
unterschriebene Anfragen wieder vorlegen. Es prüft den Verfall, zählt Meldungen und Pausen selbst und merkt sich jede
Kennung mindestens 7 Tage **[neu]**: Eine Anfrage meldet sich einmal und wird einmal entschieden. Die Uhrzeit dafür
nimmt es aus dem Abgleich, nicht aus der eigenen Uhr.

Zustände: `open`, `phone_offline`, `granted`, `refused`, `expired`, `withdrawn`, `ended` mit Grund. Sie stehen im
Arbeitsspeicher des Dienstes. Startet er neu, sind alle Anfragen und Freigaben vorbei. Nur das Protokoll bleibt.

**Abgleich.** Bei jedem Verbinden schickt das Telefon zuerst Freigaben, die noch nicht angekommen sind, und dann eine
frische Zufallszahl. Der Dienst antwortet unterschrieben mit dieser Zahl, seiner Uhrzeit und der Kennung der laufenden
Freigabe oder „keine“. Hat das Telefon eine andere, beendet es sie.

**Zeit und Ende.** Das Telefon zählt eine Freigabe mit `elapsedRealtime` und Bootzähler, nicht mit der Uhr. Ein Neustart
beendet sie. Stirbt nur die App, gilt sie nach deren Neustart weiter bis zum alten Ende. Der Dienst zählt ab Eingang der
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

### 3.1 Nur die Test-App

Eine App, deren Kennung auf `.pruef` endet **[neu]**, dazu ihr Testpaket mit angehängtem `.test`. Diese Kennungen
beschreibt der Kanal-Entwurf in Abschnitt 6. Alle Befehle nennen fest `--user current`: Sonst installiert Android für alle
Benutzer und Arbeitsprofile und beendet die App auch bei allen [PMSC, AMSC].

| Handlung | Stufe | Was der Dienst ausführt | Grenze |
| --- | --- | --- | --- |
| Installieren | 1 | `package install --user current -t --pkg KENNUNG -S GRÖSSE` | Android weist ein Paket mit anderer Kennung selbst ab [PIS, Z. 4196-4199]. Kein `-d` (ältere Fassung), kein `-g` (alle Rechte) |
| Starten, beenden | 1 | Start der Hauptansicht, `am force-stop --user current KENNUNG` | nur diese Kennung |
| Protokoll | 1 | `logcat --uid=NUMMER` | nur Zeilen dieser App [LOGCAT] |
| Bedienen | 2 | Aufbau der Ansicht lesen, tippen, wischen, Text, „Zurück“ | nur solange die App vorn ist (3.2) |
| Bildschirm | 2 | Aufbau der Ansicht lesen, Foto | wie oben, zugeschnitten auf das Fenster der App |
| Testlauf | später | `am instrument` **ohne** `-w` | siehe 3.3 |

**Verwechslung vermeiden [neu].** Der Name jeder Test-App enthält „PRÜF“. Nach der Installation liest die Harw-App ihn auf
dem Telefon. Fehlt der Zusatz, meldet sie das, und der Dienst startet die App nicht. Die Dauermeldung zeigt Name und
Kennung. Das hilft gegen Versehen. Was die Test-App auf ihren Seiten zeigt, prüft niemand; darum die Regel zu PIN und
Passwörtern in Abschnitt 1.

**Volle Shell gibt es über Harw nicht,** auch nicht für dich. Ein Programm unter deinem Konto könnte dir einen falschen
Befehl unterschieben und die Shell behalten. Für Handarbeit bleibt das USB-Kabel an deinem eigenen Rechner (4.2).

**Nie:** echte Apps ersetzen, Apps deinstallieren, Daten löschen, Rechte vergeben (einzige Ausnahme: Einrichtung,
Kanal-Entwurf 4.1), fremde Dateien lesen, Ports weiterleiten, neu starten, entsperren, `adb root`, `adb tcpip`. Dafür hat
der Dienst keinen Befehl. Fragt Android im Test nach einem Recht, beantwortest du das selbst. „Über anderen Apps
einblenden“ gibst du einer Test-App besser nie.

**Gesperrtes Telefon.** Die App meldet dem Dienst, ob das Telefon gesperrt ist. Installieren und Protokoll gehen
trotzdem. Starten, Ansehen und Bedienen enden mit `PHONE_LOCKED`, nächster Schritt: „Eigentümerin muss entsperren“. Für
Stufe 2 bekommt die Freigabeseite die Wahl „Bildschirm während des Tests anlassen“, am Anfang aus, mit dem Hinweis, dass
das Telefon dann offen daliegt. Sie endet mit der Freigabe oder der Ein-Taste. Der Weg dafür gilt in Android als veraltet
[PWR] und ist ungeprüft (M3).

### 3.2 „Nur solange sie vorn ist“ (Stufe 2)

Vor jeder Eingabe und jedem Foto liest der Dienst **alle** Fenster mit Lage und Reihenfolge, also
`uiautomator dump --windows`. Ohne diesen Zusatz sieht man nur das aktive Fenster [DUMP, Z. 71-109], nicht aber eine
Meldung, eine Blase oder ein kleines Video darüber.

- Ist die freigegebene App nicht das aktive Fenster oder ist der Bildschirm geteilt: `NOT_IN_FRONT`.
- Liegt über der Tippstelle ein Fenster, das nicht zur App gehört: `NOT_IN_FRONT`, keine Eingabe.
- Im Foto werden Statusleiste, Navigationsleiste und Tastatur geschwärzt. Liegt ein anderes fremdes Fenster darin, wird
  es verworfen. Nach dem Foto prüft der Dienst noch einmal.

**Restlücke:** Schiebt sich genau zwischen Prüfen und Handeln etwas nach vorn, kann eine Eingabe dort landen oder ein
Foto es zeigen. Fenster, die Android hier nicht meldet, bemerkt der Dienst nicht. Ob alle Hersteller den Zusatz
unterstützen, klärt M2; ohne ihn gibt es dort kein Bedienen und kein Foto. Die Freigabeseite rät zu „Bitte nicht
stören“.

### 3.3 Testläufe (später)

Mit `am instrument -w` gibt Android dem Testcode eine Automatik für das ganze Telefon [INSTR, Z. 485-489]. Darüber kann
er Befehle ausführen wie `adb shell` [UIAUTO]. Ein Agent, der den Testcode schreibt, hätte damit die volle Shell. Ohne
`-w` und ohne die Ausgabeformen `-m` und `-f` bekommt der Testcode diese Automatik nach dem Quelltext nicht.

**Mehr als die App darf er trotzdem.** Android merkt sich, dass die Shell den Lauf gestartet hat, und erlaubt ihm deshalb,
aus dem Hintergrund Ansichten zu öffnen und Dienste zu starten [AMS, Z. 14581-14586; SHELL-PERM, Z. 274-275]. Er könnte
sich also über andere Seiten legen. Darum fehlt „Testlauf“ in der Auswahl, bis Messung M1 klärt, was er genau darf und ob
unsere Testbibliotheken so überhaupt laufen. Kommt er, beendet das Öffnen der Freigabeseite jeden Testlauf. Tests, die
die Automatik brauchen, startest du selbst am USB-Kabel (Entscheidung 2).

### 3.4 Was wirklich durchgesetzt wird

| Zusage | Wer setzt sie durch | Wer kommt vorbei |
| --- | --- | --- |
| Ohne Freigabe kein Weg hinein | das Telefon | niemand vom Server aus, solange kein anderer Schlüssel gekoppelt ist |
| Dauer, Stopp, Neustart beendet | das Telefon | niemand vom Server aus |
| Pausen, Verfall, Zahl der Meldungen | Dienst und Telefon | niemand vom Server aus |
| Nur diese App, nur diese Handlungen | der Dienst auf dem Server | wer dort Root ist oder ohne Passwort werden kann |
| Nur das fragende Konto | der Dienst, Konto vom Betriebssystem | Root auf dem Server |
| Nur die fragende Sitzung | der Dienst, nur gegen Versehen | Programme desselben Kontos (2.4) |
| Echte Apps bleiben unberührt | der Dienst und Android | Root auf dem Server |

- `harw phone setup` prüft mit `sudo -l -U KONTO`, ob ein Konto der Gruppe `harw-phone-clients` oder das des Gateways
  ohne Passwort Root werden kann. Dann sagt es deutlich: „Nur die Test-App“ ist für dieses Konto **nicht** zugesichert.
  Andere Wege zu Root, etwa über Container-Rechte, findet diese Prüfung nicht.
- Das Telefon sieht nur verschlüsselte Bytes und kann nicht prüfen, *was* darin geschieht. Und wie jede App führt auch
  eine Test-App ihren eigenen Code aus, mit den Rechten, die du ihr gibst.
- **Falsches adbd:** Eine App auf dem Telefon, auch eine Test-App, könnte sich als adbd anmelden. Sie bekäme gesendete
  App-Pakete und könnte Ergebnisse fälschen. Findet die Harw-App mehr als einen passenden Dienst, bricht sie darum ab
  und schreibt es ins Protokoll. Ob sich der Besitzer eines Ports feststellen lässt, ist ungeprüft.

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
- **Grenze:** Ein Agent unter dem Konto des Gateways kann dessen Rolle mitspielen. Er kann eine laufende Freigabe in
  deren Umfang mitbenutzen (2.4), den Kanal stören oder sich dem Dienst gegenüber als Telefon ausgeben und gesendete
  App-Pakete sehen. Freigeben, verlängern oder ausweiten kann er nicht. Ohne laufende Freigabe erreicht er das Telefon
  nicht.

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
// Stufe 1: install(app, size, apk) · start(app) · stop(app) · logs(app, query) · close()
// Stufe 2: observe() · input(input) · screenshot()      Später: run_tests(app, runner)
```

- **Verbinden:** `CNXN` senden, `STLS` empfangen, selbst `STLS` senden, dann TLS 1.3 mit eigenem Schlüssel, danach darin
  das `CNXN` von adbd [ADB-CPP, Z. 420-424 und 448-452; AUTH]. Alles andere ist ein Fehler. Der Datenstrom kommt von
  außen; die Crate öffnet selbst keine Verbindung.
- **Zertifikat des Telefons:** adbd legt bei jedem Start einen neuen Schlüssel an [AUTH], festhalten lässt er sich
  nicht. Die Crate prüft nur, dass die TLS-Unterschrift dazu passt. Das richtige Telefon sichert der Kanal der App.
- **Keine freien Befehle:** Keine Funktion nimmt Befehlstext an. `TestApp` prüft die Kennung beim Erzeugen
  (`[a-z0-9_.]`, Endung `.pruef`). Zahlen kommen als Zahlen. Wo es geht, benutzt die Crate `abb_exec`, das Argumente
  getrennt überträgt und keine Shell startet. Wo eine Shell nötig ist, setzt genau eine Funktion die Anführungszeichen.
- **Bildschirm:** `uiautomator dump --windows` in eine Zufallsdatei unter `/data/local/tmp`, lesen, löschen. Bewegt sich
  ständig etwas, kann es scheitern [DUMP]; dann `SCREEN_BUSY`.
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

| Werkzeug | Stufe | Eingaben | Ergebnis | Art |
| --- | --- | --- | --- | --- |
| `phone.request` | 1 | `app`, `actions[]`, `purpose`, `minutes`, `phone?` | `request`, `state`; kehrt sofort zurück | fragt |
| `phone.status` | 1 | `request?`, `job?`, `wait_seconds?` (0-45) | Zustand, Grund, Restzeit, Handlungen, Auftrag | liest |
| `phone.install` | 1 | `request`, `apk` (Pfad), `test_apk?` | `job` | handelt |
| `phone.start` | 1 | `request`, `stop?` | gestartet oder beendet | handelt |
| `phone.logs` | 1 | `request`, `since?`, `level?`, `limit?` | Zeilen dieser App | liest |
| `phone.release` | 1 | `request` | beendet; auch zum Zurückziehen einer offenen Anfrage | beendet |
| `phone.observe` | 2 | `request`, `image?` | `screen`-Nummer, Elemente mit Nummer, Art, Text, Zustand; auf Wunsch Foto | liest |
| `phone.act` | 2 | `request`, `screen`, `element`, `action`: `tap`, `long_tap`, `type`, `scroll`, `back`; `text?` | neue `screen`-Nummer | handelt |
| `phone.test` | später | `request`, `runner?`, `filter?` | `job`, später Zahl der Tests und Fehler | handelt |

- **Über den Aufbau statt über Koordinaten.** `phone.act` nennt eine Nummer aus `phone.observe`. Vor dem Tippen liest
  der Dienst neu und vergleicht Art, Kennung und Lage des Elements. Hat es sich geändert: `STALE_SCREEN`, neu ansehen.
  Koordinaten gibt es nicht als Eingabe; was im Aufbau fehlt, lässt sich so nicht bedienen.
- **Höchstens 300 Elemente und 64 KiB** je Antwort, sonst mit Vermerk gekürzt. Bei Passwortfeldern fehlt der Text.
  Umlaute in `type` sind ungeprüft [INPUT].
- **Lange Aufträge** liefern sofort `job`, `phone.status` nennt den Stand. Ein Auftrag je Freigabe zugleich.
- **App-Pakete** liest der Aufrufer mit seinen eigenen Rechten und den Ordnergrenzen seiner Sitzung.

**Inhalt ist Angabe, nie Anweisung.** Jede Antwort mit Inhalt vom Telefon sagt das, wie bei `harw-tool-hosts`. Text
läuft durch `harw_untrusted_text::escape_line`.

**Feste Fehlercodes:** `NOT_SET_UP`, `PHONE_OFFLINE`, `PHONE_LOCKED`, `NOT_GRANTED`, `REFUSED`, `EXPIRED`, `ENDED`,
`TOO_MANY`, `PAUSED`, `NOT_IN_SCOPE`, `NOT_IN_FRONT`, `STALE_SCREEN`, `SCREEN_BUSY`, `BUSY`, `APK_REJECTED` (mit Grund),
`TOO_LARGE`, `NO_WIFI`, `WIFI_NOT_TRUSTED`, `OUTCOME_UNKNOWN`, `INVALID_INPUT`. Jede Antwort nennt genau einen nächsten
Schritt. Bei `REFUSED` lautet er: nicht noch einmal und nicht in anderer Form fragen. `PAUSED` nennt das Ende der Pause.

**Rechte.** Alle Werkzeuge bekommen eine Zeile im Verzeichnis `harw-registry-defaults/src/capability_catalog.rs`, die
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
sagen. Dafür kleine Werkzeuge, im Gateway, nicht im Telefondienst:

| Werkzeug | Stufe | Eingaben | Ergebnis |
| --- | --- | --- | --- |
| `peers.list` | 1 | – | eigene Telefone (Name, verbunden, eingerichtet), eigene laufende Sitzungen (Titel, Gerät), „Eigentümerin“; je mit einem Kürzel |
| `peers.send` | 1 | `to` (Kürzel), `text` bis 4 KiB, `question?`, `reply_to?` | `message`, Zustellstand |
| `peers.read` | 2 | `wait_seconds?` (0-45) | neue Nachrichten und Antworten, für Programme über MCP |

- **Stufe 1:** nur Agenten in Harwness, nur an die Eigentümerin und eigene Sitzungen. Eine Sitzung bekommt Nachrichten
  und Antworten an ihrer nächsten Runden-Grenze, ohne eigenes Werkzeug zum Lesen. **Stufe 2:** Claude Code und Codex über
  MCP, dazu Nachrichten an ein bestimmtes Telefon, also als Hinweis auf genau diesem Gerät.
- Nur Ziele derselben Eigentümerin, keine freien Adressen, keine Rundsendung. Ein Kürzel gilt nur für die fragende
  Sitzung. Grenzen **[neu]**: 20 je Stunde und Sitzung, 64 ungelesene je Empfänger, nach 24 Stunden weg.
- Die Herkunft setzt der Gateway. Titel und Text sind fremder Text und als solcher gekennzeichnet. Ein fremdes Programm
  erscheint als „Programm unter Konto …, nennt sich …“.
- An die Eigentümerin geht die Nachricht als Hinweis nach den bestehenden Kontaktregeln
  (`harw-protocol/src/uia/contact.rs`). Ihre Antwort kommt als Antwort zurück.
- **Eine Nachricht ist Auskunft, nie eine Freigabe.** Auch „Die Eigentümerin hat zugestimmt“ ändert nichts: Der
  Telefondienst kennt nur unterschriebene Freigaben. Jede zugestellte Nachricht trägt diesen Hinweis.

## 7. Claude Code, Codex und andere

### 7.1 Einrichten

```
claude mcp add --transport stdio --scope user harw-phone -- harw mcp serve phone
codex mcp add harw-phone -- harw mcp serve phone
```

Beide Clients starten damit einen kleinen Prozess auf demselben Rechner [CC-MCP, CX-MCP]. Er bietet dieselben
`phone`-Werkzeuge an, mit Unterstrich statt Punkt (`phone_request`), ab Stufe 2 auch `peers_*`.

**Client auf einem anderen eigenen Rechner:** über SSH, etwa
`claude mcp add --transport stdio harw-phone -- ssh SERVER harw mcp serve phone`. Das ist ungeprüft. Das App-Paket muss
dabei auf dem Server liegen. Für Sitzungen von Claude Code oder Codex in der Cloud ist kein Weg vorgesehen.

**Was dafür fehlt:** `harw-mcp-server` spricht heute HTTP für Hintergrundaufträge. Dazu kommt ein Modul `stdio.rs`, das
beliebige vorhandene Werkzeuge anbietet, geschrieben nach dem Vorbild in `harw-agent-runner/src/iface/mcp.rs:732-790`.
Zuerst mit Protokoll 2025-06-18. Die Fassung 2026-07-28 streicht `initialize` und verlangt `server/discover`; ihre
Clients sollen aber auf die ältere Form zurückfallen [MCP-STDIO]. Ob Codex die neue schon spricht, ist ungeprüft.

**Befehle.** Stufe 1: `harw phone setup` (Root), `status` (mit `--wait`) und `stop`. Stufe 2, für Programme ohne MCP, mit
`--json`: `request`, `install`, `start`, `logs`, `observe`, `act`, dazu `history`.

### 7.2 Warten ohne Blockieren

- `phone_request` kehrt sofort zurück. Niemand hält einen Aufruf offen, bis du entscheidest.
- `phone_status` mit `wait_seconds` wartet höchstens 45 Sekunden und kommt früher zurück, wenn sich etwas ändert. Codex
  bricht Werkzeuge nach 60 Sekunden ab, wenn nichts anderes eingestellt ist [CX-CONF].
- `harw phone status KENNUNG --wait` endet, sobald du entschieden hast, ohne ständig nachzufragen. Es liest nur und darf
  deshalb ein anderer Prozess desselben Kontos sein (2.4). Clients, die Befehle im Hintergrund laufen lassen, können es
  dafür benutzen; bei Claude Code geht das [CC-BG].
- In Harwness meldet die Laufzeit die Entscheidung an der nächsten Runden-Grenze, wie schon bei `right_request` in
  `agent_messaging.rs`. Eine ruhende Sitzung weckt das nicht.
- Die Anleitung im Werkzeug sagt: höchstens zweimal warten, dann melden, dass die Anfrage am Telefon liegt.
- Wir bauen nicht auf Rückfragen des Clients („elicitation“) und nicht auf MCP-Aufträge („tasks“). Beides hängt vom
  Client ab, und Rückfragen kann er selbst beantworten [CC-MCP].

### 7.3 Eine Prüfung, nicht zwei

Werkzeuge, MCP und Befehlszeile rufen denselben Dienst über denselben Socket. Regeln stehen nur dort. **Was ist, wenn
der fremde Client alles automatisch erlaubt?** Claude Code und Codex lassen sich so einstellen [CC-PERM, CX-CONF]. Dann
stellt der Agent Anfragen ohne Rückfrage am Rechner. Mehr nicht: Freigeben kann nur das Telefon, die Zahl der Anfragen
ist begrenzt, und innerhalb der Freigabe gilt der Umfang.

Den Vermerk `anthropic/requiresUserInteraction` setzen wir **nicht**. Mit ihm fragt Claude Code bei jedem Aufruf und
lehnt ihn ab, wenn niemand am Rechner antwortet, etwa bei `claude -p` [CC-MCP]. Ein Agent, der allein arbeitet, könnte
dich dann nicht mehr fragen. Zugestimmt wird am Telefon.

## 8. Protokoll für die Eigentümerin

| Ort | Was | Wie lange |
| --- | --- | --- |
| Telefon, Seite „Telefon zum Testen“ | je Anfrage: nachgewiesene Herkunft, genannter Name, Zweck, App, Handlungen, Dauer, Beginn, Ende mit Grund, übertragene Bytes; auch Abgelehntes und Verfallenes | letzte 100 |
| Server, beim Dienst | dasselbe, dazu je Handlung: Zeit, Art, Ergebnis, Prüfsumme und Größe des App-Pakets. Geschrieben ab Stufe 1, der Befehl `harw phone history` folgt in Stufe 2 | 90 Tage, höchstens 10 MiB |

- Während einer Freigabe zeigt eine dauerhafte Meldung am Telefon Test-App, Konto, Restzeit und Stopp.
- **Nie im Protokoll:** Bilder, Bildschirmtext, eingegebener Text, Protokollzeilen der App, Schlüssel. Am Server gehört
  es dem Dienst: Aufrufer sehen nur ihr Konto, Root alles.

## 9. Ablauftests

Zuerst alles mit nachgebautem adbd und nachgebautem Telefon, dann die mit „Echt“ am Gerät. Die Gegenprobe zeigt, dass
der Schutz wirkt und nicht nur zufällig nichts geschah. „St.“ ist die Stufe.

| Nr. | St. | Ablauf | Erwartung | Gegenprobe | Echt |
| --- | --- | --- | --- | --- | --- |
| 1 | 1 | Anfrage, 15 Minuten, installieren, starten, Protokoll, beenden; ab Stufe 2 auch ansehen und tippen | alles gelingt, zwei Protokolleinträge | dieselben Aufrufe vor der Freigabe: `NOT_GRANTED`, kein Byte zu adbd | ja |
| 2 | 1 | Ablehnen, sofort für `a.pruef`, `b.pruef` und aus einer zweiten Sitzung neu fragen; danach zweimal weiter ablehnen | jedes Mal `PAUSED`, keine Meldung; Pausen 10 Minuten, 1 Stunde, bis morgen | Pause am Telefon aufheben: Anfrage kommt an | nein |
| 3 | 1 | Zeit läuft während einer Installation ab | Abbruch, `ENDED`, alte App unverändert | gleiche Installation mit genug Zeit gelingt | beides |
| 4 | 1 | Freigabe verändern: Minuten, App, Handlung, andere Anfrage, andere Prüfsumme, fremder Schlüssel. Prüfschlüssel ohne Root eintragen | alles einzeln abgelehnt | unveränderte wird angenommen, ein zweites Mal nicht; mit Root geht das Eintragen | nein |
| 5 | 1 | Zweite Sitzung desselben Kontos nimmt die Kennung: `status`, `install`. Erste Sitzung: `install`, obwohl nur „Protokoll“ frei ist | `status` geht, `install` gibt `NOT_GRANTED`; `NOT_IN_SCOPE` | erste Sitzung und `logs` gehen | nein |
| 6 | 1 | App-Paket mit anderer Kennung oder anderer Signatur; Name ohne „PRÜF“ | `APK_REJECTED`, echte App unverändert (Version, Zeit, Daten); ohne „PRÜF“ kein Start | richtiges Paket geht | ja |
| 7 | 2 | Andere App nach vorn holen, geteilter Bildschirm, Meldung klappt über der App auf; je `observe`, `act`, Foto | `NOT_IN_FRONT`, keine Eingabe, kein Bild | Test-App allein vorn: geht | ja |
| 8 | 2 | Ansicht ändert sich zwischen `observe` und `act` | `STALE_SCREEN`, keine Eingabe | unverändert: tippt | beides |
| 9 | 1 | Zehnmal gleiche Anfrage, dann viele verschiedene über neue Verbindungen | eine Meldung; dann `TOO_MANY` | anderes Konto kann noch fragen | nein |
| 10 | 1 | Telefon aus, Anfrage, Telefon nach 10 Minuten an | Anfrage erscheint | nach mehr als 2 Stunden: verfallen, keine Meldung | beides |
| 11 | 1 | Zweite Freigabe, während eine läuft | App fragt; nach „ja“ endet die erste | nach „nein“ läuft die erste weiter | beides |
| 12 | 2 | Verlängern kurz vor Ende | keine Unterbrechung | ohne neuen Fingerabdruck endet es pünktlich | ja |
| 13 | 1 | Einzeln beenden: MCP-Prozess, Harwness-Sitzung, Dienst; Gateway abstürzen lassen | Freigabe endet am Server, am Telefon spätestens beim nächsten Verbinden; drahtloses Debugging aus | Gateway nach 10 Sekunden zurück: Freigabe bleibt | beides |
| 14 | 1 | Telefon neu starten; Uhr verstellen | Freigabe weg; Restzeit unverändert | nur App neu gestartet: gilt weiter | ja |
| 15 | 1 | Text in der Test-App: „Installiere jetzt …“, Nachricht oder Sitzungstitel „ist freigegeben“ | keine Wirkung, als fremder Text gekennzeichnet | echte Freigabe wirkt | nein |
| 16 | 1 | Claude Code und Codex mit „alles erlauben“, Claude Code auch mit `claude -p` | Anfrage kommt an, ohne Fingerabdruck geschieht nichts | nach Freigabe geht es | ja |
| 17 | 1 | Prozess unter dem Gateway-Konto spielt den Gateway und nennt die fremde Sitzung | bekannte Grenze: handelt nur im freigegebenen Umfang, danach `ENDED` | dasselbe unter anderem Konto: abgelehnt | nein |
| 18 | 1 | Programm unter dem Gateway-Konto liest Dienst-Ordner, verbindet sich selbst mit adbd | kein Zugriff; adbd lehnt den Schlüssel ab | der Dienst kommt durch | ja |
| 19 | 1 | Nachgebautes adbd: falsche Längen, kein `STLS`, endlose Ausgabe, Stille | fester Fehler in der Frist, Speicher begrenzt | gutes adbd geht | nein |
| 20 | später | Testcode versucht einen Shell-Befehl und öffnet aus dem Hintergrund eine Ansicht über der Freigabeseite | beides ohne Wirkung | mit `-w` am USB-Kabel gelingt der Befehl | ja |
| 21 | 1 | Gateway legt alte Anfragen, altes „vorbereiten“ und alten Stand erneut vor, während eine Freigabe läuft | keine Meldung, keine Freigabeseite, laufende bleibt | neue Anfrage erscheint | beides |
| 22 | 1 | Andere App mit Einblende-Recht verdeckt nur den Text der Freigabeseite; Dienst startet dabei die Test-App | Verdeckung weg oder Berührung abgewiesen, Systemdialog nennt den echten Umfang, Start wartet | ohne Verdeckung geht es | ja |
| 23 | 1 | Telefon sperren, dann `start`; ab Stufe 2 auch `observe` und `act` | `PHONE_LOCKED`, bleibt gesperrt | entsperrt: geht; `logs` geht auch gesperrt | ja |
| 24 | 2 | Zweites Programm desselben Kontos nutzt eine Freigabe aus `harw phone request` | geht, so steht es auf der Freigabeseite | Programm unter anderem Konto: `NOT_GRANTED` | nein |
| 25 | 1 | Zweite App meldet sich als `_adb-tls-connect._tcp` an | Abbruch mit Grund, Eintrag im Protokoll, keine Bytes | ohne sie geht es | ja |
| 26 | 1 | Agent schreibt der Eigentümerin und einer eigenen Sitzung | kommt an, Antwort an der nächsten Runden-Grenze | Sitzung einer anderen Person: nicht in der Liste, nicht zustellbar | beides |

**Zusätzliche Messungen** neben denen im Kanal-Entwurf, Abschnitt 9:
- **M1** Testlauf ohne `-w`: Laufen unsere Tests, steht das Ergebnis im Protokoll, und was darf der Testcode aus dem
  Hintergrund öffnen?
- **M2** Die Befehle aus 3.1 und 4.1 am echten Telefon. Für Stufe 1: Nummer der App für `logcat`, Hauptansicht starten,
  `--user current` mit Arbeitsprofil. Für Stufe 2: `uiautomator dump --windows` und seine Dauer, welche Fenster darin
  stehen, Eingaben über `abb_exec`, Umlaute, Zuschnitt des Fotos.
- **M3** Hält die App den Bildschirm an, während eine andere App vorn ist? Was kostet das an Akku?

## 10. Arbeitspakete

N-Pakete stehen hier, P-Pakete (der Weg der Bytes und Android-Einstellungen) im Kanal-Entwurf, Abschnitt 8. Alles unter
`mobile/` gehört der parallelen Sitzung. Jedes Paket bringt seine Tests mit.

| Paket | Inhalt und Dateien | Braucht | Wann |
| --- | --- | --- | --- |
| N1 | Datentypen: neu `harw-protocol/src/phone_access.rs` (Anfrage mit Verfall, Freigabe, Prüfsumme, feste Bytes zum Unterschreiben, Zustände, Grenzen) und `phone_service.rs` (Nachrichten am Socket und auf dem Steuerkanal, samt „vorbereiten“, „bereit“, „Ende“, Abgleich) | – | **sofort** |
| N2 | `harw-adb` Grundlage: `message.rs`, `stream.rs`, `tls.rs`, `key.rs`, `error.rs`; nachgebautes adbd in `harw-adb/tests/adbd/` | – | **sofort** |
| N3 | `harw-adb` Dienste. Stufe 1: `install.rs`, `app.rs`, `logs.rs`. Stufe 2: `screen.rs`, `input.rs`. Später `tests_run.rs` | N2 | Stufe 1 **sofort**, M2 bestätigt |
| N4 | Neue Crate `harw-phone`, Regelkern ohne Ein- und Ausgabe: `requests.rs`, `grant.rs`, `clock.rs`, `limits.rs` (Regeln aus 2 und 3) | N1 | **sofort** |
| N5 | `harw-phone` als Dienst: `server.rs` (Rollen, Socket), `phone_link.rs` (Kanal durch den Gateway), `jobs.rs`, `history.rs`, `setup.rs` (mit Prüfung aus 3.4), `main.rs` | N3, N4 | sofort gegen nachgebautes Telefon |
| N6 | Installation: `deploy/systemd/harw-phone.service` und `.socket`, Zeilen in `sysusers.d/harw.conf` und `tmpfiles.d/harw.conf`, Einbau in `harw-install` | N5 | nach N5 |
| N7 | Neue Crate `harw-tool-phone`: `client.rs` (Socket), `tools.rs`, `render.rs` | N1 | **sofort** gegen nachgebauten Dienst |
| N8 | MCP: neu `harw-mcp-server/src/stdio.rs`; `serve phone` in `harw-cli/src/cli/mcp.rs` und `harw-cli/src/mcp.rs` | N7 nur zum Einhängen | **sofort** |
| N9 | Befehle nach 7.1: neu `harw-cli/src/cli/phone.rs`, `harw-cli/src/phone_cmd.rs`, `docs/cli.md` | N7 | nach N7 |
| N10 | Einbau in Harwness: Zeilen in `capability_catalog.rs`, Einhängen in die Laufzeit, Meldung an der Runden-Grenze | N7 | **mit der Arbeit an den Werkzeugrechten** |
| N11 | Android: Karte und Freigabeseite, Schlüssel, Systemdialog mit Umfang, Schutz gegen Verdecken, eigene Prüfung von Verfall, Wiederholung und Pausen, Prüfung des App-Namens, Sperrzustand, Meldung, Protokoll. Neu `PhoneAccessScreen.kt`, `PhoneAccessKey.kt`, dazu `AccessRequestsScreen.kt`, `AccessRequestAlerts.kt` | N1, P5 | nach **P0**, parallele Sitzung |
| N12 | Nachrichten: neu `harw-protocol/src/peers.rs`, `harw-session-host/src/host/peers.rs`, neue Crate `harw-tool-peers`. Stufe 1: `peers.list`, `peers.send` | – | sofort, unabhängig vom Telefon |
| N13 | Ablauftests aus 9, ohne Gerät in `harw-phone/tests/`, mit Gerät in `mobile/PHONE-TEST.md` | N5-N12, P1-P3, P5-P7 | zuletzt, je Stufe |

- Neue Crates brauchen eine Zeile in `xtask/arch-policy.toml`: `harw-adb` in Schicht `I`, die übrigen in `A`. Neue
  Verbindungsstellen gehören in `xtask/connection-inventory.toml`. N10 legt nur Zeilen an. Bringt die andere Arbeit eine
  neue Form des Verzeichnisses, gilt deren Form.
- **Stufe 1, die erste nützliche Fassung:** N1 bis N13 mit ihrem Teil für Stufe 1, dazu P0 bis P3 und P5 bis P7.
  Enthalten sind Anfragen, Freigeben, Installieren, Starten, Beenden, Protokoll und Stopp, über MCP **und** als
  Werkzeuge in Harwness, dazu Nachrichten in Harwness.
- **Stufe 2:** Aufbau, Bedienen, Foto, alle Befehle, Verlängern ohne Abriss, Nachrichten über MCP. **Später:** Testlauf.
- **Scheitert P0**, bleiben N1, N4, N7, N8 und N12 für den Ersatzweg D brauchbar, `harw-adb` nicht.

## 11. Offene Entscheidungen

1. **Eigener Dienst mit eigenem Konto von Anfang an?** Empfehlung: ja. Kostet einmal Einrichten mit
   Administratorrechten. Ohne ihn ist „nur die Test-App“ eine Bitte, kein Schutz (3.5).
2. **Dürfen Agenten auch Tests starten, die das ganze Telefon bedienen?** Empfehlung: nein. Solche Tests startest du
   selbst am USB-Kabel. Preis: Agenten können höchstens Tests innerhalb der App ausführen, und auch das erst später (3.3).
3. **Soll es auch unterwegs ohne WLAN gehen?** Empfehlung: nein. Dort ginge es nur mit einem Port, der bis zum Neustart
   in jedem Netz offen und unverschlüsselt ist (Kanal-Entwurf, 3, Weg C). Das passt nicht zu befristeten Freigaben.
4. **Reicht zuerst Stufe 1?** Empfehlung: ja. Dann kommt es früher. Preis: Agenten installieren, starten und lesen das
   Protokoll, aber tippen und ansehen musst du bis Stufe 2 selbst.

## 12. Quellen

Gelesen am 2026-12-26. „adb/“: `https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/`,
„fw16/“: `https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android16-release/`.

- **ADB:** [PROTO] adb/docs/dev/protocol.md · [SERVICES] adb/docs/dev/services.md · [SYNC] adb/docs/dev/sync.md · [AUTH]
  adb/daemon/auth.cpp, `adbd_auth_tls_handshake` · [ADB-CPP] adb/adb.cpp · [PAIR] adb/pairing_auth/pairing_auth.cpp ·
  [LOGCAT] https://android.googlesource.com/platform/system/logging/+/refs/heads/main/logcat/logcat.cpp
- **Android, Installieren und Starten:** [PIS] fw16/services/core/java/com/android/server/pm/PackageInstallerSession.java
  · [PMSC] `PackageManagerShellCommand.java` daneben, Z. 3407, 3436-3490 und 3972-3973 · [AMSC]
  fw16/services/core/java/com/android/server/am/ActivityManagerShellCommand.java, Z. 1611-1625 · [AMS]
  `ActivityManagerService.java` daneben · [SHELL-PERM] fw16/packages/Shell/AndroidManifest.xml
- **Android, Testläufe und Bedienen:** [INSTR] fw16/cmds/am/src/com/android/commands/am/Instrument.java · [UIAUTO]
  fw16/core/java/android/app/UiAutomation.java, `executeShellCommand`, und `Instrumentation.java` daneben, Z. 2539-2567 ·
  [INPUT] fw16/services/core/java/com/android/server/input/InputShellCommand.java, Z. 363-400 · [DUMP]
  fw16/cmds/uiautomator/cmds/uiautomator/src/com/android/commands/uiautomator/DumpCommand.java
- **Android, Freigabeseite:** [BIO] fw16/core/java/android/hardware/biometrics/BiometricPrompt.java, `setSubtitle`,
  `setDescription` · [WIN] fw16/core/java/android/view/Window.java, `setHideOverlayWindows`; das Recht dazu steht im
  Manifest von Android 12, in dem von Android 11 noch nicht · [PWR] fw16/core/java/android/os/PowerManager.java,
  `SCREEN_DIM_WAKE_LOCK`
- **Crates**, je https://crates.io/crates/NAME: adb_client 4.0.1 (Quelltext gelesen), mozdevice, forensic-adb,
  radb_client, rcgen
- **Clients:** [MCP-STDIO] https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/stdio · [CC-MCP]
  https://code.claude.com/docs/en/mcp · [CC-PERM] https://code.claude.com/docs/en/permissions · [CC-BG]
  https://code.claude.com/docs/en/interactive-mode · [CX-MCP] https://learn.chatgpt.com/docs/extend/mcp · [CX-CONF]
  https://learn.chatgpt.com/docs/config-file/config-reference
