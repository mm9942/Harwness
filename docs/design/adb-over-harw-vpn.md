# ADB über die Harw-Verbindung

> Status: Entwurf, nichts davon ist gebaut · Stand: 2026-12-26 · Codebasis: `d89b3e19`

„Harw-VPN“ meint den VPN-Dienst der Harw-App (`HarwVpnService`). „Ungeprüft“ heißt: nicht bestätigt, vor dem Bauen am
Telefon messen. Android-Aussagen stammen aus AOSP oder der offiziellen Dokumentation, Ausnahmen sind genannt; das
Telefon eines Herstellers kann abweichen. Quellen stehen in Abschnitt 11.

Dieses Dokument beschreibt den **Weg der Bytes** zum Telefon. Wer ihn wann wofür benutzen darf, mit welchen Werkzeugen
und für wie lange, regelt [phone-access-requests-and-tools.md](phone-access-requests-and-tools.md), hier kurz
„Anfrage-Entwurf“. Bei Widersprüchen gilt für Freigaben und Umfang der Anfrage-Entwurf.

## 1. Kurzfassung für die Eigentümerin

**Was du danach kannst.** Will jemand auf deinem Telefon testen, bekommst du dort eine Anfrage. Gibst du sie mit
Fingerabdruck frei, kann dein Server für die gewählte Zeit eine Testfassung deiner App installieren, starten und ihre
Meldungen lesen, in einer zweiten Stufe auch bedienen. Das geht mit eingeschaltetem Harw-VPN und auch ohne. Tailscale
brauchst du dafür nicht mehr. Einen Schalter, der dauerhaft an bleibt, gibt es nicht. Wie Fragen, Freigeben und Beenden
aussehen, steht im Anfrage-Entwurf, Abschnitt 1.

**Was du einmal tun musst:**

1. Entwickleroptionen und drahtloses Debugging einschalten und bei deinem WLAN „In diesem Netzwerk immer erlauben“
   ankreuzen.
2. Den Zugangsdienst auf dem Server einrichten und einmal koppeln, auch wenn der Server es heute schon ist. Der Dienst
   bekommt einen eigenen Schlüssel.
3. In der App den Fingerabdruck für Freigaben einrichten und die angezeigte Zahl mit der am Server vergleichen.
4. Der App einmal erlauben, das drahtlose Debugging selbst zu schalten. Den Befehl dafür führt der Dienst aus.
5. USB-Debugging ausschalten und die alte Kopplung des Servers entfernen.

Adresse und Nummer tippst du nur dabei ab. Später schaltet die App das drahtlose Debugging für eine Freigabe selbst ein
und danach wieder aus.

**Nach einem Neustart** ist jede Freigabe vorbei. Wer weiter testen will, fragt neu.

**Was Android nicht erlaubt.**

- Ohne WLAN, also nur mit mobilen Daten, lässt sich drahtloses Debugging nicht einschalten. Daran ändert kein VPN
  etwas. Eine neue App-Version kannst du dann trotzdem laden und von Hand installieren, aber ohne Tests und
  Protokolle.
- In einem fremden WLAN musst du einmal zustimmen, bis Android 16 sogar je WLAN-Sender.
- Es ist immer nur ein VPN aktiv. Schaltest du das Harw-VPN ein, geht Tailscale aus.

**Was der Stopp nicht kann.** Er schließt den Zugang, macht aber nichts rückgängig. Eine installierte Testfassung
bleibt. Laufende Programme soll der Stopp mit beenden; ob das auf deinem Telefon klappt, messen wir zuerst. Hast du am
USB-Kabel selbst mit `adb` gearbeitet, gilt im Zweifel: Telefon neu starten und unbekannte Apps löschen.

## 2. Heute

### 2.1 Das VPN kann keine Verbindung zum Telefon annehmen

| Tatsache | Beleg |
| --- | --- |
| Alles wird in den Tunnel geleitet | `mobile/android/app/src/main/kotlin/dev/harw/mobile/HarwVpnService.kt:334-335` |
| Neue Verbindungen entstehen nur aus einem ersten Paket vom Telefon, Fremdes wird verworfen | `harw-vpn/src/vpn/router.rs:67-85` |
| Private, Loopback- und Tailnet-Adressen sind keine erlaubten Ziele | `harw-vpn/src/vpn/router.rs:114-136` |
| Während das VPN den Gateway hält, ist der direkte Weg gesperrt, nur Onion bleibt | `mobile/rust/src/core/route.rs:963-967` |

Android erlaubt nur ein VPN zugleich [VPN]. Wer ADB über Tailscale benutzt, verliert es deshalb beim Einschalten des
Harw-VPN.

### 2.2 Was wir schon haben

- Die App wählt selbst zum Server und hält dabei eine beidseitig geprüfte Verbindung. Das Terminal hat dafür einen
  eigenen Kanal mit Prüfung von Gerät, Schlüssel, Rolle und Widerruf (`harw-node-listener/src/terminal.rs:50-205`). Er
  läuft mit und ohne VPN (`mobile/rust/src/core/route.rs:860-883`).
- Der Verbindungsdienst läuft im Hintergrund (`HarwConnectionService`, `AndroidManifest.xml:104`). Nach Neustart und
  App-Update baut er die Verbindung wieder auf, wenn automatisches Verbinden an ist und nicht von Hand getrennt wurde
  (`ConnectionBootReceiver.kt:11-14`).
- Eine dauerhafte, am Telefon gespeicherte Erlaubnis für genau ein Gerät gibt es bei der Diagnose
  (`harw-protocol/src/endpoint.rs:401-415`), samt Zugriffsliste (`mobile/rust/src/diagnostics/standing.rs:16`). Sie
  schließt Aktionen ausdrücklich aus (`endpoint.rs:393-398`). ADB bekommt deshalb einen **eigenen** Typ und kein
  Diagnoserecht.
- `mobile/scripts/phone-adb` ruft normales `adb` auf und nimmt jede Kennung über `--serial`, verbindet aber nicht selbst.

### 2.3 Warum der Server „kein Telefon“ melden kann

`phone-adb` meldet das, sobald `adb devices` leer ist (Zeilen 43-51). Leer ist die Liste auch dann, wenn das Telefon
über Tailscale erreichbar ist, dem `adb` auf dem Server aber niemand Adresse und Port genannt hat. Automatisch findet
`adb` Geräte über mDNS, und Google verlangt dafür dasselbe WLAN [ADB]. Der Port wechselt außerdem bei jedem
Einschalten [WIFI-CPP]. Dass genau das die Ursache ist, ist eine Vermutung.

**Was heute schon hilft, ohne etwas zu bauen.** Bei laufendem Tailscale den Server einmal mit `adb pair NAME:KOPPELPORT`
koppeln; Port und Code zeigt das Telefon unter „Gerät mit einem Kopplungscode koppeln“. Dann `adb connect NAME:PORT` mit
dem Tailscale-Namen des Telefons und dem Port, der direkt unter „Drahtloses Debugging“ steht; er ist ein anderer.
`adb devices` muss das Telefon danach zeigen. Das hält, bis das Harw-VPN angeht oder der Port wechselt. Hat der
Server weitere Benutzer, vorher `ADB_SERVER_SOCKET` auf einen Socket in einem Ordner 0700 setzen: Der gewöhnliche
`adb`-Server lauscht auf Loopback-Port 5037 [CMDLINE, Z. 85 und 1667-1697], und eine Prüfung, wer dort anfragt, haben
wir im Quelltext nicht gefunden. Ist der neue Weg eingerichtet, endet dieser (4.1, Schritt 7).

### 2.4 Widerspruch zu einem älteren Plan

Plan 21 sagt für die Diagnose „no … arbitrary TCP proxy, shell bridge“ und „No generic adb, logcat“
(`docs/planning/pr180-persistent-uia/21-unified-endpoint-control-and-diagnostics.md:23,50`). Das bleibt für die
Diagnose richtig. Dieser Entwurf ist eine **bewusste, getrennte Ausnahme**: eigener Kanal, eine
Freigabe je Anfrage, ein festes Ziel, das der Server nicht wählen kann.

## 3. Wege im Vergleich

| Weg | Aufwand | Schutz | Erfüllt den Wunsch |
| --- | --- | --- | --- |
| **A** Byte-Tunnel zum adbd des Telefons; App schaltet drahtloses Debugging selbst | mittel | ADB bleibt Ende zu Ende verschlüsselt, Freigabe am Telefon | ja, im vertrauten WLAN |
| **B** Lauschadresse im VPN | hoch | neue Angriffsfläche im VPN | nur mit VPN, sonst wie A |
| **C** fester Port mit `adb tcpip` | klein, auf A aufbauend | Port in jedem Netz offen, unverschlüsselt | bis zum Neustart, auch mobil |
| **D** eigene Funktionen statt ADB | hoch | am besten, keine Shell | teilweise |

- **A** ist ein Kanal nach dem Muster des Terminals. Will der Server ADB, verbindet die App sich mit `127.0.0.1` und
  reicht Bytes durch. Server und adbd sprechen darin TLS miteinander [WIFI-MD]. Solange drahtloses Debugging an ist,
  lauscht adbd selbst auch im WLAN [WIFI-CPP], verlangt dort aber einen gekoppelten Schlüssel.
- **B** bräuchte eingehende Verbindungen in einem Dienst, der heute bewusst nur ausgehende kennt. Das WLAN-Problem löst
  es nicht, und ohne VPN gibt es nichts. Kein Vorteil gegenüber A.
- **C** hängt nicht am WLAN-Schalter und geht darum als einziger ADB-Weg ohne WLAN und Kabel. Der Port lauscht aber bis
  zum Neustart auf allen Netzen, denen das Telefon beitritt [MAIN-CPP]. Google schreibt selbst, dass der Verkehr
  mitgelesen und verändert werden kann [WIFI-MD]. Ihn ohne Root auf Loopback zu beschränken, geht nach unserer Suche nicht.
- **D** heißt: App-Paket über unseren Dateikanal schicken und den Android-Installer aufrufen, wie es die App für eigene
  Updates schon tut (`AppUpdate.kt:277-291`). Protokolle anderer Apps, Testläufe und Bildschirmfotos ohne Rückfrage
  gibt Android einer normalen App nicht. D ist die Ergänzung für unterwegs, kein Ersatz.

Ob USB-Debugging selbst als Weg taugt, prüft [adb-usb-debugging-over-onion.md](adb-usb-debugging-over-onion.md).

### Empfehlung

**A bauen.** Einfachster Weg, der installieren **und** testen kann, ohne dauerhaft offenen Port und ohne ADB-Schlüssel in
der App. Auf der Serverseite spricht nicht das Programm `adb`, sondern eine kleine eigene Rust-Crate, `harw-adb`. Gründe
und Umfang stehen im Anfrage-Entwurf, Abschnitt 4. C kommt nicht in die erste Fassung (dort Entscheidung 3), D bei
Bedarf später für unterwegs.

### Verhalten je Lage

| Lage | A | C (Zusatz) | D |
| --- | --- | --- | --- |
| VPN an | geht über Onion; Loopback bei VPN mit Sperre ungeprüft | wie A | geht |
| VPN aus | geht, gleicher Kanal über das normale Tor der App | wie A | geht |
| Wechsel VPN an/aus | reißt ab, App verbindet neu; laufende Installation wiederholen | wie A | Übertragung neu |
| Mobile Daten ohne WLAN | **geht nicht**, Anzeige nennt den Grund | geht bis zum Neustart | geht |
| Anderes vertrautes WLAN | bis 16 schaltet Android ab, App wieder ein; ab 17 selbsttätig | geht weiter | geht |
| Fremdes WLAN | erst nach deiner Zustimmung, höchstens eine Frage (4.2) | Port dort offen | geht |
| Neustart | Freigabe ist vorbei, neue Anfrage nötig | muss neu gestartet werden | geht |
| Update der Harw-App | Tunnel endet, Dienst startet neu und räumt auf (4.3), Freigabe gilt bis zu ihrem Ende | wie A | geht |
| Verbindung weg | Verbindung endet, der nächste Aufruf innerhalb der Freigabe baut sie neu auf | wie A | Übertragung neu |

Belege zu Android: Abschalten bei verlorenem WLAN oder anderem Sender und Verweigern ohne WLAN in Android 16 [DM16, Z.
646-695 und 1049-1070], automatisches Fortsetzen in Android 17 [DM17, Z. 932-1012; BLOG17]. Dort hängt es an einem
Schalter im Quelltext; der Stand auf echten Geräten ist ungeprüft.

## 4. Ablauf

### 4.1 Einmalige Einrichtung

1. Entwickleroptionen und drahtloses Debugging am Telefon einschalten, im WLAN „immer erlauben“ ankreuzen.
   USB-Debugging braucht dieser Weg nach dem Quelltext nicht (Messung 3).
2. `sudo harw phone setup` richtet den Dienst `harw-phone` mit eigenem Systemkonto ein (Anfrage-Entwurf, 3.5) und
   koppelt ihn mit einem **eigenen Schlüssel**: im selben WLAN oder über Tailscale, **bevor** das Harw-VPN läuft.
   Adresse, Port und Code liest du einmal am Telefon ab. Das Koppeln übernimmt einmalig das gewöhnliche `adb pair` im
   Konto des Dienstes. Android öffnet dafür einen eigenen Port, den der Tunnel absichtlich nicht bedient.
3. Dienst und App tauschen ihre Schlüssel: der Dienst den für Anfragen, die App den für Freigaben. Beide zeigen dieselbe
   Zahl, du vergleichst sie und bestätigst mit starkem Fingerabdruck. Am Server geht das nur mit Root.
4. Derselbe Befehl prüft die Verbindung und führt genau einmal aus, freigegeben mit dem Fingerabdruck aus Schritt 3:
   `pm grant dev.harw.mobile android.permission.WRITE_SECURE_SETTINGS`.
   Seine Schutzstufe `development` lässt das zu [MANIFEST17, Z. 5768]. Im Manifest der App fehlt es heute noch.
5. Die App fragt einmal nach „Geräte in der Nähe“ (`ACCESS_LOCAL_NETWORK`). Android 17 verlangt das für `NsdManager`
   [LNP], und wir zielen auf SDK 37 (`build.gradle.kts:67`). Sind Meldungen gesperrt, sagt die App, dass Anfragen sonst
   nicht auffallen und keine Freigabe möglich ist.
6. Ab jetzt schaltet **nur noch die App** das drahtlose Debugging: an für eine Freigabe, sonst aus. Der bisherige
   direkte Weg über Tailscale endet damit; die Seite sagt das vorher. Geht es außerhalb einer Freigabe an, etwa weil du
   einer alten Android-Frage spät zustimmst, schaltet die App es wieder aus. Für normales `adb` von Hand bleibt
   dir das USB-Kabel. USB-Debugging schaltest du dafür selbst ein; das Ende der nächsten Freigabe schaltet es aus.
7. USB-Debugging ausschalten und die alte Kopplung des Servers am Telefon entfernen. Dann hat das gewöhnliche `adb` des
   Servers keinen gültigen Schlüssel mehr. Ohne diesen Schritt bliebe ein Weg an den Freigaben vorbei; die Einrichtung
   gilt darum erst danach als fertig.

Zu messen: Android vergisst gekoppelte Schlüssel nach sieben Tagen, wenn die Zeit nicht erneuert wird [DM16, Z.
2116-2138; SETTINGS, Z. 16817]. Nach unserer Lesart erneuert eine WLAN-Verbindung sie nicht [DM16, Z. 1194-1200], die
Dokumentation spricht dagegen nur vom Widerruf [ADB]. Stimmt unsere Lesart, kommt „Zeitlimit für ADB-Autorisierung
deaktivieren“ als weiterer Schritt dazu. Von Hand, denn es gilt für alle gekoppelten Rechner.

### 4.2 Ablauf während einer Freigabe

```
harw-phone ── Unix-Socket ── Gateway ══ Onion, beidseitig geprüft ══ Harw-App ── 127.0.0.1:Port ── adbd
└──────────────────────────── TLS zwischen harw-phone und adbd ──────────────────────────────────┘
```

**Zwei Kanäle.** Der **Steuerkanal** ist klein und offen, solange die App mit dem Server verbunden ist. Er trägt
Anfragen, Freigaben, „vorbereiten“ und „Ende“. Der **ADB-Kanal** trägt die Bytes und besteht nur während einer Freigabe.
Der Gateway reicht beide an den Dienst durch und sieht vom ADB-Kanal nur verschlüsselte Bytes. Auf dem Server gibt es
keinen Port, an dem ein anderes Programm das Telefon ansprechen könnte.

1. Du gibst eine Anfrage frei. Die App merkt sich die Freigabe und schickt sie unterschrieben über den Steuerkanal.
2. Beim ersten Aufruf schickt der Dienst „vorbereiten“ mit der Kennung der Freigabe und laufender Nummer, unterschrieben
   (Anfrage-Entwurf, 2.3). Diese Nachricht hat **kein Feld für Adresse oder Port**.
3. Die App prüft Unterschrift, Nummer, Freigabe, Ablauf und Dienst. Wenn nötig setzt sie `adb_wifi_enabled` auf 1.
4. Die App fragt Android nach dem Dienst `_adb-tls-connect._tcp`, nimmt nur Treffer mit einer eigenen Adresse des
   Telefons und davon nur den Port. So findet auch Shizuku ihn [SHIZUKU]. Der Port wird bei jedem Vorbereiten neu
   gelesen. **Kein Durchprobieren von Ports.** Gibt es mehr als einen Treffer mit eigener Adresse, bricht sie ab und
   schreibt es ins Protokoll.
5. Die App verbindet zu `127.0.0.1:Port`, öffnet den ADB-Kanal und meldet „bereit“.
6. Der Dienst spricht mit `harw-adb` darüber: `CNXN` senden, `STLS` empfangen, `STLS` senden, TLS
   mit seinem eigenen Schlüssel, darin das `CNXN` von adbd, dann der Auftrag.
7. Beginnt die erste Antwort von adbd nicht mit `STLS`, trennt die App. Damit geht nie unverschlüsseltes ADB durch den
   Tunnel.
8. Danach fließen Bytes in Blöcken von höchstens 16 KiB, wie beim Terminal (`harw-protocol/src/terminal.rs:50`). Eine
   ADB-Verbindung zugleich; ADB bündelt seine Ströme selbst.
9. Reißt der Kanal ab, endet der laufende Auftrag mit einem festen Fehler. Von selbst wiederholt wird nichts. Der nächste
   Aufruf innerhalb der Freigabe beginnt wieder bei Schritt 2.
10. Fehler haben feste Gründe: keine Freigabe, abgelaufen, kein WLAN, WLAN nicht vertraut, Recht fehlt, Port nicht
    gefunden, Port nicht eindeutig, adbd antwortet nicht, Telefon nicht verbunden.

**Unbekanntes WLAN.** Dort öffnet jeder Versuch die Android-Frage, ob drahtloses Debugging erlaubt ist, und bis Android
16 fällt der Wert auf 0 zurück [DM16, Z. 1062-1071]. In Android 17 kann er auf 1 stehen bleiben [DM17, Z. 956-965].
Damit niemand dich mit Fragen überhäuft, gilt: höchstens **ein erfolgloser** Versuch je WLAN-Verbindung. Ist das WLAN
da, aber nach 60 Sekunden kein Dienst zu finden, merkt sich die App „WLAN nicht vertraut“, setzt den Wert auf 0 und
lehnt jedes „vorbereiten“ mit diesem Grund ab. Das endet, wenn du in der App tippst oder das Telefon sich neu mit einem
WLAN verbindet. Den Namen des WLANs muss die App dafür nicht kennen.

**Tempo.** Ohne Sondermodus ist je Strom nur ein Paket von höchstens 1 MiB unterwegs [DELAYED-ACK, ADB-H]. Bei
angenommenen 0,5 s Hin- und Rückweg über Tor dauert ein Paket von 100 MiB mindestens rund 50 s, eher mehr. Gemessen
ist nichts. Der Kanal braucht eigene Grenzen: Die Vorgabe von 60 Minuten und 512 MiB würde große Installationen
abschneiden; für Dateien gilt schon 6 Stunden und 8 GiB (`harw-session-ws/src/limits.rs:46-72`).

### 4.3 Beenden

- **Stopp** in der Meldung oder auf der Seite, Ablauf der Zeit, Ende der fragenden Sitzung. Der Stopp wirkt sofort, ohne
  Bestätigung, auch wenn der Server nicht erreichbar ist.
- Reihenfolge: Freigabe am Telefon löschen, Verbindung zu adbd schließen, Kanal schließen, dann drahtloses Debugging
  **und USB-Debugging** ausschalten. Android trennt dabei auch andere TLS-Verbindungen [WIFI-CPP,
  `disable_wifi_debugging`].
- **Warum beide.** Android beendet adbd nur, wenn beide aus sind [SVC16, Z. 403-407; SVC17, Z. 407-410]. Bleibt eines an,
  kann ein abgekoppelter Hintergrundprozess weiterlaufen: Beim Ende einer Shell bekommt nur ihr direkter Prozess ein
  Signal [SHELL-SVC, Z. 580-586]. Wird adbd dagegen beendet, tötet `init` dessen ganze Prozessgruppe [INIT, Z. 200-217
  und 978-983]. Nach dieser Lesart sterben abgekoppelte Prozesse mit; am Telefon ist das ungeprüft (Messung 6).
- **Leerlauf:** Nach 30 Minuten ohne ADB-Bytes endet die Verbindung, und drahtloses Debugging geht aus. Die Freigabe läuft
  bis zu ihrem Ende weiter, der nächste Aufruf des Fragenden weckt alles wieder.
- **Server weg:** Nach 5 Minuten ohne Verbindung zum Server gilt dasselbe wie bei Leerlauf.
- **App weg:** Bei Absturz, Update oder erzwungenem Beenden bleibt das drahtlose Debugging zunächst an, und gekoppelte
  Rechner erreichen das Telefon direkt, ohne unsere Meldung. Darum speichert die App „von Harw eingeschaltet“,
  **bevor** sie den Wert setzt, und löscht das erst, wenn er wieder 0 ist. Bei jedem Start des Dienstes, nach Update und
  Neustart schaltet sie zuerst aus, wenn der Vermerk da ist und keine Verbindung läuft. Ein **erzwungenes Beenden**, das
  auch eine ADB-Shell auslösen darf [SHELL, Z. 207], kann sie erst beim nächsten Öffnen der App bereinigen.
- Gelingt das Ausschalten nicht, sagt die App: „Drahtloses Debugging ist noch an. Gekoppelte Rechner im selben WLAN oder
  über Tailscale erreichen das Telefon, auch dieser Server.“ Daneben steht ein Knopf zu den Einstellungen.

### 4.4 Anzeige und Befehle

**App**, Einstellungen, eigener Eintrag „Telefon zum Testen“, nicht im VPN-Bereich, weil es auch ohne VPN geht. Er zeigt
die laufende Freigabe mit Restzeit und Stopp, offene Anfragen, die letzten Benutzungen und die Einrichtung. Zustände:
Nicht eingerichtet · Bereit · Freigegeben · Verbunden · Wartet auf WLAN · Braucht dich. Einen Schalter zum Einschalten
gibt es nicht: Freigeben kannst du nur auf eine Anfrage hin.

**Befehle** (`harw phone …`) und Werkzeuge stehen im Anfrage-Entwurf, Abschnitte 5 und 7. Ein Befehl `harw phone adb`
entfällt, weil auf dem Server kein `adb` mehr mit dem Telefon verbunden ist.

## 5. Schutz

| Regel | Umsetzung |
| --- | --- |
| Am Anfang zu | Ohne laufende Freigabe öffnet die App keinen ADB-Kanal |
| Ein Dienst, ein Telefon | Bindung an Knoten und Schlüssel beider Seiten, als Ganzes verglichen wie bei `StandingGrant`. Neu eingeschriebenes Gerät passt nie |
| Entscheidung am Telefon | Der Server kann fragen, aber weder freigeben noch verlängern. Freigaben sind am Telefon unterschrieben (Anfrage-Entwurf, 2.3) |
| Nur adbd | Ziel fest `127.0.0.1`, Port nur aus der Abfrage bei Android, Antwort muss `STLS` sein |
| Bestätigung | Jede Freigabe mit starkem Fingerabdruck oder Gesicht, nicht mit PIN: Wer Eingaben am Telefon auslösen kann, soll sich nicht selbst freigeben |
| Sichtbar | Dauerhafte Meldung mit App, Restzeit, Stopp. Ist die Meldung blockiert, geht keine Freigabe |
| Dauer | Je Anfrage gewählt, höchstens 12 Stunden, nie unbegrenzt (Anfrage-Entwurf, 2.3) |
| Uhr | Die Dauer zählt mit `elapsedRealtime`, nicht mit der Uhrzeit: Die darf eine ADB-Shell stellen [SHELL, Z. 291]. Ein Neustart beendet die Freigabe. Gespeichert werden Startwert und Bootzähler; ist der Zähler anders oder die Zeit kleiner als der Startwert, ist sie vorbei |
| Protokoll | Je Anfrage am Telefon und beim Dienst (Anfrage-Entwurf, 8). Nie Inhalte |
| Widerruf | Gerät auf dem Server gesperrt: Kanal endet wie beim Terminal. Ohne Verbindung zählt der Stopp am Telefon |
| Zusatzrecht der App | `WRITE_SECURE_SETTINGS` erlaubt mehr als diesen einen Wert. Genau eine Datei darf es benutzen: `adb_wifi_enabled` auf 1 oder 0, `adb_enabled` nur auf 0. Ein Test prüft das |

- **Was die App nicht sehen kann.** Der Inhalt ist verschlüsselt. Was installiert wurde, steht deshalb nur im Protokoll
  des Dienstes.
- **Restlücke am Telefon.** adbd zeigt bei jedem Start ein neues Zertifikat [AUTH], der Dienst kann es also nicht
  wiedererkennen. Eine bösartige App auf dem Telefon, auch eine Test-App, könnte sich als adbd ausgeben. Sie bekäme
  gesendete App-Pakete zu sehen und könnte Ergebnisse fälschen, aber keine Shell-Rechte. Mehrere Treffer führen deshalb
  zum Abbruch (4.2, Schritt 4). Ob Android verlässlich sagen kann, wem ein Port gehört, ist ungeprüft.
- **Direkter Weg an der App vorbei.** Der gekoppelte Schlüssel gilt auch ohne unseren Tunnel, solange drahtloses
  Debugging an ist und der Server das Telefon direkt erreicht, etwa über Tailscale. Darum gehört er nur dem Dienst, und
  drahtloses Debugging ist außerhalb einer Freigabe aus (4.3).

### 5.1 Was Agenten können

Agenten bekommen keine ADB-Shell, sondern benannte Handlungen für eine Test-App. Welche das sind, wer sie durchsetzt und
wo die Grenze liegt, steht im Anfrage-Entwurf, Abschnitt 3. Hier nur, was den Weg selbst betrifft:

- **Unter deinem Server-Konto** kann ein Agent weder den Schlüssel lesen noch selbst ADB sprechen. Beides gehört dem
  Konto des Dienstes. Eine laufende Freigabe kann er in deren Umfang mitbenutzen (Anfrage-Entwurf, 2.4). Wer auf dem
  Server Root wird, umgeht auch das.
- **Andere Benutzer und Container mit Host-Netz** finden keinen Port vor. Den Socket des Dienstes dürfen nur Mitglieder
  der Gruppe `harw-phone-clients` öffnen, und auch sie bekommen nur Handlungen innerhalb einer Freigabe.
- **Die echte Harw-App** ist nie eine Test-App. Wer sie ersetzen dürfte, könnte auch die Freigabe in ihr ändern.

**Volle Shell.** Über Harw gibt es sie nicht, nur von Hand am USB-Kabel. Solange sie offen ist, kann sie Apps installieren,
ersetzen und samt Daten löschen, den Bildschirm ansehen, Eingaben auslösen, Dateien lesen, Daten debugbarer Apps öffnen
[RUN-AS], Einstellungen ändern und Apps Rechte geben [SHELL]. **Der Stopp macht davon nichts rückgängig:**

- **Laufende Prozesse.** Ein vom Terminal gelöster Prozess mit Shell-Rechten soll mit adbd enden (4.3); belegt ist das nur
  im Quelltext. Was in einer gestarteten App läuft, gehört nicht zu adbd und bleibt.
- **Installierte Apps und vergebene Rechte.** Eine App mit solchen Rechten könnte Debugging auch wieder einschalten.
- **Ein mit `adb tcpip` gesetzter Port.** Er ist zu, solange adbd nicht läuft, und nach unserer Lesart beim nächsten
  Einschalten wieder offen, bis zum Neustart [MAIN-CPP].

Im Zweifel: Telefon neu starten, „USB-Debugging-Autorisierungen aufheben“ und unbekannte Apps löschen. Danach muss der
Dienst neu gekoppelt werden.

## 6. Testfassungen unserer Apps

Die echten Apps und ihre Daten dürfen bei Tests nie berührt werden.

- **Eigene Kennung.** Testfassungen heißen `dev.harw.mobile.pruef`, mit anderem Symbol und „PRÜF“ im Namen. Android führt sie als
  eigene Apps mit eigenen Daten; Gradle sieht das mit `applicationIdSuffix` vor [VARIANTS]. Heute hat der Debug-Bau
  dieselbe Kennung wie die echte App (`build.gradle.kts:65` ohne Suffix). Weitere eigene Apps folgen demselben Muster.
- **Eigener Signaturschlüssel**, nie der der echten App. Dann lehnt Android ab, wenn eine Testfassung versehentlich mit
  echter Kennung gebaut wurde.

**Was in Harwness dafür zu ändern ist:**

- Provider benutzen schon `${applicationId}` und stören nicht (`AndroidManifest.xml:168,177`).
- Drei Stellen verlangen fest `dev.harw.mobile`: `AndroidVaultBiometricSlot.kt:544`, `AndroidUiaRoomPinNative.kt:653`
  und im nativen Kern `mobile/rust/src/uia_room_jni.rs:54`. Sie brauchen die Kennung des jeweiligen Baus, sonst schlagen
  Fingerabdruck und Raum-PIN in der Testfassung fehl. Den nativen Kern muss der Bau der Testfassung also mit deren
  Kennung übersetzen.
- `phone-adb` startet fest `dev.harw.mobile/.MainActivity` (Zeile 71).
- `mobile/scripts/verify-ota-release.py:28` und `mobile/scripts/admit-release-apk:18` lassen nur die echte Kennung zu.
  **So lassen**, damit eine Testfassung nie als Update verteilt wird.
- VPN in der Testfassung aus (`harw_vpn_supported` auf `false`). Sonst beendet sie das VPN der echten App und damit
  den eigenen Testweg.
- Eigene Einschreibung an einem Test-Gateway mit eigenem Home, nie die Owner-Identität. Push bleibt aus.

**Testlauf:** beide Pakete installieren (App und Tests, je mit Testkennung), Testlauf starten, Ergebnis und Protokoll
holen, Testfassung stehen lassen. Wie der Testlauf startet, ohne dem Testcode die volle Shell zu geben, steht im
Anfrage-Entwurf, 3.3. Nicht `connectedAndroidTest`: Dafür ist gemeldet, dass Gradle die App danach deinstalliert und so
ihre Daten löscht [AGP-ISSUE]. Einen `androidTest`-Ordner gibt es heute noch nicht.

Drei Dinge schützen die echten Apps: eigene Kennung, eigener Signaturschlüssel, und der Dienst installiert nur Kennungen
mit der Endung `.pruef`. Die echte Harw-App wird über diesen Weg deshalb **nicht** aktualisiert. Sie bekommt ihre Updates
wie bisher.

## 7. Ablauftests

„Echt“ heißt: braucht ein echtes Telefon. Die anderen laufen mit einem nachgebauten adbd auf Loopback.

| Nr. | Ablauf | Erwartung | Echt |
| --- | --- | --- | --- |
| 1 | Nie etwas freigegeben, Dienst schickt „vorbereiten“ | kein ADB-Kanal, Grund „keine Freigabe“, kein Port offen | nein |
| 2 | Freigeben, Testfassung installieren, starten, Protokoll holen | gelingt, Eintrag im Protokoll | ja |
| 3 | Dasselbe mit VPN an: App-Auswahl, ganzes Gerät, mit „Ohne VPN blockieren“ | gelingt in allen drei Lagen | ja |
| 4 | Kaltstart über Onion: drahtloses Debugging vorher aus, erster Aufruf nach der Freigabe | App schaltet ein, findet den Port, meldet „bereit“; nach dem Ende wieder aus | ja |
| 5 | Port wechselt zwischen zwei Aufrufen | zweiter Aufruf gelingt | beides |
| 6 | WLAN-Wechsel während einer Installation | klarer Abbruch, keine halbe App, neuer Aufruf gelingt | ja |
| 7 | Nur mobile Daten | „Wartet auf WLAN“, kein Dauerversuch | ja |
| 8 | VPN während einer Freigabe an und aus | Abriss, der nächste Aufruf verbindet ohne Handgriff am Telefon | ja |
| 9 | Neustart während einer Freigabe | Freigabe vorbei, drahtloses Debugging aus, neue Anfrage geht | ja |
| 10 | Stopp während einer Installation und während einer Shell am USB-Kabel | beides endet sofort, neue Verbindung abgelehnt | ja |
| 11 | Stopp ohne Netz | Freigabe sofort weg, bleibt nach Rückkehr weg | beides |
| 12 | Gerät auf dem Server gesperrt | offener Kanal endet, neuer wird abgelehnt | beides |
| 13 | Anderer Server oder Schlüssel, oder „vorbereiten“ mit zusätzlichem Adressfeld | abgelehnt, keine Verbindung zu Loopback | nein |
| 14 | Port antwortet ohne `STLS` | sofort getrennt | nein |
| 15 | Zweite ADB-Verbindung zugleich | abgelehnt, erste läuft weiter | nein |
| 16 | 30 Minuten Leerlauf in einer längeren Freigabe, dann ein Aufruf | erst zu, dann wieder da | beides |
| 17 | Harw-App während einer Freigabe gewöhnlich aktualisieren | Aufräumen beim Start, Freigabe gilt bis zum alten Ende | ja |
| 18 | Testlauf von Harwness | echte App: Version, Installationszeit und Daten unverändert | ja |
| 19 | Während einer Freigabe: anderer Benutzer und Container mit Host-Netz suchen Port 5037, Schlüssel und Socket des Dienstes | kein Port, kein Zugriff | nein |
| 20 | Recht entzogen oder Entwickleroptionen aus | „Braucht dich“ mit genau einem nächsten Schritt | ja |
| 21 | Acht Tage nach dem Koppeln | verbindet ohne neues Koppeln | ja |
| 22 | Während einer Freigabe über eine Shell am USB-Kabel einen abgekoppelten Prozess starten, dann Stopp | adbd und Prozess sind weg | ja |
| 23 | Uhr während einer Freigabe zurückstellen | Restzeit läuft unverändert ab | beides |
| 24 | App während einer Freigabe beenden: Absturz, Update, erzwungen | nach dem nächsten Start der App ist drahtloses Debugging aus, bis der nächste Aufruf kommt | ja |
| 25 | Verbindung zum Server fällt länger als 5 Minuten aus | drahtloses Debugging aus, Freigabe läuft nur nach Zeit ab | ja |
| 26 | Wechsel in ein unbekanntes WLAN, dann zehn Aufrufe | höchstens eine Android-Frage, sonst Grund „WLAN nicht vertraut“ | ja |

Tests zu Anfragen, Umfang, Werkzeugen und MCP stehen im Anfrage-Entwurf, Abschnitt 9.

## 8. Arbeitspakete

Hier stehen die P-Pakete: Messungen, Kanäle, Android-Einstellungen, Testfassung. Anfragen, `harw-adb`, Dienst, Werkzeuge,
MCP und Befehle sind die N-Pakete im Anfrage-Entwurf, Abschnitt 10. P4, P8 und P9 sind dort aufgegangen (N9, N13, N4 bis
N7); die Nummern bleiben frei. `mobile/` gehört der parallelen Sitzung. Pakete dort baut sie selbst oder gibt sie
ausdrücklich ab. „Hier“ meint die Sitzung, die Gateway und Befehlszeile betreut.

| Paket | Inhalt und Dateien | Braucht | Wer |
| --- | --- | --- | --- |
| P0 | Messungen aus Abschnitt 9, mit kleiner Wegwerf-App unter eigener Kennung | – | parallele Sitzung, mit der Eigentümerin am Telefon |
| P1 | Vertrag der Kanäle: `harw-protocol/src/channel.rs` (zwei neue `ClientChannel`: Steuern und ADB), neu `harw-protocol/src/phone_adb.rs`: Rahmen der ADB-Bytes, Grenzen, Zulassung. Alle Nachrichten des Steuerkanals kommen aus N1 | P0, N1 | hier, von der parallelen Sitzung gegengelesen |
| P2 | Gateway: neu `harw-node-listener/src/phone_adb.rs` nach `terminal.rs`, Einbau in `harw-node-listener/src/lib.rs` und bei `harw-cli/src/session_serve_remote.rs:2296-2312`; reicht beide Kanäle an den Socket von `harw-phone` durch und nennt die Sitzung des Fragenden | P1, N5 | hier |
| P3 | Client-Kanal: `harw-session-remote/src/connector.rs`, neu `phone_adb.rs`, eigene Grenzen neben `harw-session-ws/src/limits.rs` | P1 | hier |
| P5 | Telefon-Kern: neu `mobile/rust/src/core/phone_adb.rs`, Wählen in `core/route.rs`; laufende Freigabe und Protokoll nach dem Muster von `diagnostics/standing.rs`, Prüfung der Unterschrift des Dienstes | P1, P3 | parallele Sitzung |
| P6 | Android: neu `PhoneAdbControl.kt` (Einstellungen, Vermerk und Aufräumen, Portsuche, einzige Datei mit dem Zusatzrecht), Seite in `SettingsHub.kt`, Meldung in `HarwConnectionService.kt`, Manifest, Texte. Die Freigabeseite ist N11 | P5 | parallele Sitzung |
| P7 | Testfassung nach Abschnitt 6: `build.gradle.kts`, drei Kennungsprüfungen samt nativem Kern, Ressourcen, `phone-adb` | – | parallele Sitzung |

Neue Verbindungsstellen gehören in `xtask/connection-inventory.toml`, sonst schlägt die Prüfung fehl. Für `harw-vpn`
erwarten wir keine Änderung. Für `harw-onion` wohl auch nicht, weil `dial_hub_isolated`
(`harw-onion/src/client/vpn.rs:216-230`) neutral ist; das klärt P5.

- **Schon vorher nützlich:** P7 allein. Danach berühren Tests über USB oder den heutigen Weg die echte App nicht mehr.
- **Kleine erste Fassung:** steht im Anfrage-Entwurf, Abschnitt 10. Ohne festen Port, ein Server, ein Telefon.

## 9. Zuerst am Telefon messen

Keinen Kanal und nichts auf dem Telefon bauen, bevor 1 bis 6 beantwortet sind. Was ohne Messung beginnen kann, steht im
Anfrage-Entwurf, Abschnitt 10. Scheitert 1 oder 2, fällt Weg A, und D wird der Weg. Überlebt in 6 ein
Prozess den Stopp, muss die App beim Stopp zum Neustart des Telefons raten.

1. Android-Version, Hersteller und Sicherheitsstand. Mindestens 2026-05-01, dort ist eine kritische Lücke in adbd
   geschlossen (CVE-2026-0073) [BULLETIN]. Ist das Telefon älter: erst aktualisieren.
2. Erreicht eine normale App adbd auf `127.0.0.1`: VPN aus, VPN für einzelne Apps, VPN für alles, mit „Ohne VPN
   blockieren“?
3. Kann die App nach der einmaligen Erlaubnis drahtloses Debugging einschalten? Auch nach Neustart, App-Update und
   Wechsel des WLAN-Senders? Geht es mit ausgeschaltetem USB-Debugging? Verlangt der Hersteller einen zusätzlichen
   Schalter?
4. Findet `NsdManager` den Port, auch bei dunklem Bildschirm und mit VPN?
5. Nimmt adbd den Schlüssel an, den ein einmaliges `adb pair` mit eigenem `HOME` und eigenem Socket erzeugt hat, wenn sich
   danach ein anderes Programm als `adb` damit meldet? Dazu genügt eine kleine Probe mit rustls: `CNXN` senden,
   `STLS` empfangen und zurückschicken, TLS 1.3, ein harmloser Befehl.
6. Endet adbd wirklich, wenn beide Debugging-Schalter aus sind, und stirbt ein abgekoppelter Prozess mit? Öffnet adbd
   ohne USB-Debugging den Standardport 5555? Das tut es laut Quelltext, wenn es keinen USB-Endpunkt findet [MAIN-CPP,
   `!is_usb`]. Ist nach `adb tcpip` und Stopp der Port zu, und erkennt die App ihn beim nächsten Einschalten?
7. Kaltstart über Onion: Wie lange dauert „vorbereiten“ bis „bereit“, und wie lange danach der TLS-Handschlag?
8. Installationsdauer und Stabilität eines echten Pakets über Onion. Bleibt nach einem Abriss etwas Halbes zurück?
9. Hält der Steuerkanal eine Nacht im Ruhezustand, und was kostet das an Akku?
10. Hält die Kopplung länger als sieben Tage?
11. Wie verhält sich ein unbekanntes WLAN: Fällt der Wert auf 0 zurück, und wie oft fragt Android?

**Äußeres Risiko.** Ein ADB-Betreuer bei Google hat im Juli 2026 laut Berichten gefragt, ob adbd nur noch am WLAN
lauschen soll [WLAN0]. Das würde Weg A und auch ADB über Tailscale beenden. Eine Entscheidung haben wir nicht
gefunden, den Eintrag selbst nicht gelesen. AOSP 17 enthält außerdem schon ein Recht `USE_LOOPBACK_INTERFACE` hinter
einem Schalter [MANIFEST17, Z. 3874]. USB und D bleiben deshalb als Rückfall erhalten, und vor P5 wird der Stand neu
geprüft.

## 10. Entscheidungen

Entschieden: kein Dauerschalter, sondern eine befristete Freigabe je Anfrage. Agenten bekommen benannte Handlungen für
Test-Apps, eine volle Shell gibt es über Harw nicht. Offen sind vier Punkte, alle im Anfrage-Entwurf, Abschnitt 11: der
eigene Dienst von Anfang an, Testläufe mit Automatik für das ganze Telefon, unterwegs ohne WLAN (Weg C), und ob zuerst
Stufe 1 ohne Bedienen reicht.

## 11. Quellen

AOSP gelesen am 2026-12-26 in den Zweigen `main`, `android16-release` und `android17-release`. „adb/“ steht für
`https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/`, „fw16/“ und „fw17/“ für
`https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android16-release/` und `…/android17-release/`.

- [ADB] https://developer.android.com/tools/adb · [VPN] https://developer.android.com/develop/connectivity/vpn
- [LNP] https://developer.android.com/privacy-and-security/local-network-permission · [VARIANTS] https://developer.android.com/build/build-variants
- [BLOG17] https://android-developers.googleblog.com/2026/09/wireless-debugging-adb-wifi-2.html
- [BULLETIN] https://source.android.com/docs/security/bulletin/2026/2026-05-01
- [WIFI-MD] adb/docs/dev/adb_wifi.md · [DELAYED-ACK] adb/docs/dev/delayed_ack.md
- [WIFI-CPP] adb/daemon/adb_wifi.cpp · [MAIN-CPP] adb/daemon/main.cpp · [AUTH] adb/daemon/auth.cpp · [ADB-H] adb/adb.h
- [CMDLINE] adb/client/commandline.cpp · [SHELL-SVC] adb/daemon/shell_service.cpp
- [DM16] fw16/services/core/java/com/android/server/adb/AdbDebuggingManager.java · [DM17] fw17/, gleiche Datei
- [SVC16] fw16/services/core/java/com/android/server/adb/AdbService.java · [SVC17] fw17/, gleiche Datei
- [INIT] https://android.googlesource.com/platform/system/core/+/refs/heads/main/init/service.cpp
- [SETTINGS] fw16/core/java/android/provider/Settings.java · [MANIFEST17] fw17/core/res/AndroidManifest.xml
- [SHELL] https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/packages/Shell/AndroidManifest.xml
- [RUN-AS] https://android.googlesource.com/platform/system/core/+/refs/heads/main/run-as/run-as.cpp
- [AGP-ISSUE] https://issuetracker.google.com/issues/295039976 (nur über die Suche gelesen) · [SHIZUKU] https://github.com/RikkaApps/Shizuku, `AdbMdns.kt` (nur als Vorbild)
- [WLAN0] https://kitsumed.github.io/blog/posts/android-may-soon-restrict-on-device-adb/ (keine offizielle Quelle)
