# ADB über die Harw-Verbindung

> Status: Entwurf, nichts davon ist gebaut · Stand: 2026-12-26 · Codebasis: `d89b3e19`

„Harw-VPN“ meint den VPN-Dienst der Harw-App (`HarwVpnService`). „Ungeprüft“ heißt: nicht bestätigt, vor dem Bauen am
Telefon messen. Android-Aussagen stammen aus AOSP oder der offiziellen Dokumentation, Ausnahmen sind genannt; das
Telefon eines Herstellers kann abweichen. Quellen stehen in Abschnitt 11.

## 1. Kurzfassung für die Eigentümerin

**Was du danach kannst.** Du legst in der Harw-App einen Schalter um: „Dieser Server darf mein Telefon zum Testen
benutzen“. Danach kann dein Server deine eigenen Apps installieren, starten, testen und ihre Meldungen lesen. Das geht
mit eingeschaltetem Harw-VPN und auch ohne. Tailscale brauchst du dafür nicht mehr. Adresse und Nummer tippst du nur
beim Einrichten ab, und das drahtlose Debugging schaltet die App bei Bedarf selbst ein und wieder aus.

**Wie lange der Schalter an bleibt, wählst du beim Einschalten:**

- **Bis ich ausschalte.** Du schaltest einmal ein und dann nie wieder, auch nicht nach einem Neustart. Nur das erfüllt
  deinen Wunsch ganz. Dafür hat jeder Agent mit einer Shell auf dem Server dauerhaft volle Kontrolle über das Telefon.
- **8 Stunden.** Danach oder nach einem Neustart ist der Schalter aus, und du bestätigst neu, also etwa einmal am Tag.

**Was du einmal tun musst:**

1. Entwickleroptionen und drahtloses Debugging einschalten und bei deinem WLAN „In diesem Netzwerk immer erlauben“
   ankreuzen.
2. Den Server einmal koppeln, auch wenn er es heute schon ist. Er bekommt für diesen Weg einen eigenen Schlüssel.
3. Der App einmal erlauben, das drahtlose Debugging selbst zu schalten. Den Befehl dafür führt der Server aus.
4. In der App den Schalter umlegen, Dauer wählen und mit Fingerabdruck bestätigen.
5. USB-Debugging ausschalten und die alte Kopplung des Servers entfernen.

**Nach einem Neustart.** Telefon entsperren und im vertrauten WLAN sein. Bei „bis ich ausschalte“ soll die App den Rest
selbst tun. Bei „8 Stunden“ legst du den Schalter neu um.

**Was Android nicht erlaubt.**

- Ohne WLAN, also nur mit mobilen Daten, lässt sich drahtloses Debugging nicht einschalten. Daran ändert kein VPN
  etwas. Eine neue App-Version kannst du dann trotzdem laden und von Hand installieren, aber ohne Tests und
  Protokolle.
- In einem fremden WLAN musst du einmal zustimmen, bis Android 16 sogar je WLAN-Sender.
- Es ist immer nur ein VPN aktiv. Schaltest du das Harw-VPN ein, geht Tailscale aus.

**Was du wissen solltest.** Solange der Schalter an ist, kann der Server auf dem Telefon viel mehr als installieren:
Bildschirm ansehen, tippen, Dateien lesen. Das gilt dann auch für Agenten auf dem Server. Deshalb ist er am Anfang
aus, zeigt dauerhaft eine Meldung und hat dort einen Stopp-Knopf.

**Was der Stopp nicht kann.** Er schließt den Zugang, macht aber nichts rückgängig. Ein Agent kann vorher ein Programm
gestartet oder eine App installiert haben. Programme soll der Stopp mit beenden; ob das auf deinem Telefon klappt,
messen wir zuerst. Installierte Apps bleiben. Im Zweifel: Telefon neu starten und unbekannte Apps löschen.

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
Server weitere Benutzer, vorher `ADB_SERVER_SOCKET` auf einen Socket in einem Ordner 0700 setzen (Grund in 4.2).

### 2.4 Widerspruch zu einem älteren Plan

Plan 21 sagt für die Diagnose „no … arbitrary TCP proxy, shell bridge“ und „No generic adb, logcat“
(`docs/planning/pr180-persistent-uia/21-unified-endpoint-control-and-diagnostics.md:23,50`). Das bleibt für die
Diagnose richtig. Dieser Entwurf ist eine **bewusste, getrennte Ausnahme**: eigener Kanal, eigener Schalter, ein
festes Ziel, das der Server nicht wählen kann.

## 3. Wege im Vergleich

| Weg | Aufwand | Schutz | Erfüllt den Wunsch |
| --- | --- | --- | --- |
| **A** Byte-Tunnel zum adbd des Telefons; App schaltet drahtloses Debugging selbst | mittel | ADB bleibt Ende zu Ende verschlüsselt, Schalter am Telefon | ja, im vertrauten WLAN |
| **B** Lauschadresse im VPN | hoch | neue Angriffsfläche im VPN | nur mit VPN, sonst wie A |
| **C** fester Port mit `adb tcpip` | klein, auf A aufbauend | Port in jedem Netz offen, unverschlüsselt | bis zum Neustart, auch mobil |
| **D** eigene Funktionen statt ADB | hoch | am besten, keine Shell | teilweise |

- **A** ist ein Kanal nach dem Muster des Terminals. Will der Server ADB, verbindet die App sich mit `127.0.0.1` und
  reicht Bytes durch. `adb` und adbd sprechen darin TLS miteinander [WIFI-MD]. Solange drahtloses Debugging an ist,
  lauscht adbd selbst auch im WLAN [WIFI-CPP], verlangt dort aber einen gekoppelten Schlüssel.
- **B** bräuchte eingehende Verbindungen in einem Dienst, der heute bewusst nur ausgehende kennt. Das WLAN-Problem löst
  es nicht, und ohne VPN gibt es nichts. Kein Vorteil gegenüber A.
- **C** hängt nicht am WLAN-Schalter und geht darum als einziger ADB-Weg ohne WLAN und Kabel. Der Port lauscht aber bis
  zum Neustart auf allen Netzen, denen das Telefon beitritt [MAIN-CPP]. Google schreibt selbst, dass der Verkehr
  mitgelesen und verändert werden kann [WIFI-MD]. Ihn ohne Root auf Loopback zu beschränken, geht nach unserer Suche nicht.
- **D** heißt: App-Paket über unseren Dateikanal schicken und den Android-Installer aufrufen, wie es die App für eigene
  Updates schon tut (`AppUpdate.kt:277-291`). Protokolle anderer Apps, Testläufe und Bildschirmfotos ohne Rückfrage
  gibt Android einer normalen App nicht. D ist die Ergänzung für unterwegs, kein Ersatz.

### Empfehlung

**A bauen.** Einfachster Weg, der installieren **und** testen kann, ohne dauerhaft offenen Port, ohne eigenen
ADB-Nachbau und ohne ADB-Schlüssel in der App. C kommt nicht in die erste Fassung (Entscheidung 3). Danach folgen
benannte Aufträge für Agenten, dann bei Bedarf D für unterwegs.

### Verhalten je Lage

| Lage | A | C (Zusatz) | D |
| --- | --- | --- | --- |
| VPN an | geht über Onion; Loopback bei VPN mit Sperre ungeprüft | wie A | geht |
| VPN aus | geht, gleicher Kanal über das normale Tor der App | wie A | geht |
| Wechsel VPN an/aus | reißt ab, App verbindet neu; laufende Installation wiederholen | wie A | Übertragung neu |
| Mobile Daten ohne WLAN | **geht nicht**, Anzeige nennt den Grund | geht bis zum Neustart | geht |
| Anderes vertrautes WLAN | bis 16 schaltet Android ab, App wieder ein; ab 17 selbsttätig | geht weiter | geht |
| Fremdes WLAN | erst nach deiner Zustimmung, höchstens eine Frage (4.2) | Port dort offen | geht |
| Neustart | „bis ich ausschalte“: nach Entsperren im vertrauten WLAN von selbst; „8 Stunden“: Schalter aus | muss neu gestartet werden | geht |
| Update der Harw-App | Tunnel endet, Dienst startet neu und räumt auf (4.3), Schalter bleibt | wie A | geht |
| Verbindung weg | Sitzung endet, der nächste `harw phone`-Befehl baut sie neu auf | wie A | Übertragung neu |

Belege zu Android: Abschalten bei verlorenem WLAN oder anderem Sender und Verweigern ohne WLAN in Android 16 [DM16, Z.
646-695 und 1049-1070], automatisches Fortsetzen in Android 17 [DM17, Z. 932-1012; BLOG17]. Dort hängt es an einem
Schalter im Quelltext; der Stand auf echten Geräten ist ungeprüft.

## 4. Ablauf

### 4.1 Einmalige Einrichtung

1. Entwickleroptionen und drahtloses Debugging am Telefon einschalten, im WLAN „immer erlauben“ ankreuzen.
   USB-Debugging braucht dieser Weg nach dem Quelltext nicht (Messung 3).
2. `harw phone setup` koppelt den Server mit einem **eigenen Schlüssel** (4.2): im selben WLAN oder über Tailscale,
   **bevor** das Harw-VPN läuft. Adresse, Port und Code liest du einmal am Telefon ab. Für das Koppeln öffnet Android
   einen eigenen Port, den der Tunnel absichtlich nicht bedient.
3. Derselbe Befehl prüft die Verbindung und führt nach Rückfrage aus:
   `adb shell pm grant dev.harw.mobile android.permission.WRITE_SECURE_SETTINGS`.
   Seine Schutzstufe `development` lässt das zu [MANIFEST17, Z. 5768]. Im Manifest der App fehlt es heute noch.
4. Die App fragt einmal nach „Geräte in der Nähe“ (`ACCESS_LOCAL_NETWORK`). Android 17 verlangt das für `NsdManager`
   [LNP], und wir zielen auf SDK 37 (`build.gradle.kts:67`).
5. Schalter in der App umlegen. Die Seite zeigt Server, die Wahl „8 Stunden“ oder „Bis ich ausschalte“ und den Satz
   „Volle Kontrolle über das Telefon, solange an, auch für Agenten auf diesem Server“. Danach Fingerabdruck. Für „Bis
   ich ausschalte“ muss automatisches Verbinden an sein, sonst kommt nach einem Neustart nichts zurück (2.2).
6. Ab jetzt schaltet **nur noch die App** das drahtlose Debugging: an für eine Sitzung, sonst aus. Der bisherige
   direkte Weg über Tailscale endet damit; die Seite sagt das vorher. Geht es außerhalb einer Sitzung an, etwa weil du
   einer alten Android-Frage spät zustimmst, schaltet die App es wieder aus.
7. USB-Debugging ausschalten und die alte Kopplung des Servers am Telefon entfernen. Dann hat das gewöhnliche `adb` des
   Servers keinen gültigen Schlüssel mehr.

Zu messen: Android vergisst gekoppelte Schlüssel nach sieben Tagen, wenn die Zeit nicht erneuert wird [DM16, Z.
2116-2138; SETTINGS, Z. 16817]. Nach unserer Lesart erneuert eine WLAN-Verbindung sie nicht [DM16, Z. 1194-1200], die
Dokumentation spricht dagegen nur vom Widerruf [ADB]. Stimmt unsere Lesart, kommt „Zeitlimit für ADB-Autorisierung
deaktivieren“ als weiterer Schritt dazu. Von Hand, denn es gilt für alle gekoppelten Rechner.

### 4.2 Tägliche Benutzung

```
adb ── Unix-Socket ── Gateway ══ Onion, beidseitig geprüft ══ Harw-App ── 127.0.0.1:Port ── adbd
└──────────────────────────── TLS zwischen adb und adbd ─────────────────────────────────┘
```

**Eigener `adb`-Server.** Ein gewöhnlicher `adb`-Aufruf startet einen Server auf Loopback-Port 5037 [CMDLINE, Z. 85 und
1667-1697]. Eine Prüfung, wer dort anfragt, haben wir im Quelltext nicht gefunden. Wäre das Telefon dort verbunden,
bekäme jeder Benutzer des Servers und jeder Container mit Host-Netz die Shell. Deshalb läuft für das Telefon ein
eigener `adb`-Server:

- Ein Ordner mit Rechten 0700 enthält alles: den Socket des `adb`-Servers, den Socket des Telefons, den Schlüssel.
- Start und jeder Aufruf mit `adb -L localfilesystem:/…/adb.sock` (gleichwertig: `ADB_SERVER_SOCKET`), eigenem `HOME`
  für den eigenen Schlüssel [ADB-UTILS, Z. 289 und 310-312] und `ADB_MDNS_AUTO_CONNECT=0`, das jedes automatische
  Verbinden abschaltet [ADB-MDNS, Z. 56-60].
- `harw phone` benutzt nur diesen Server. Der auf 5037 bekommt das Telefon nie zu sehen.

**Reihenfolge.** `adb connect` wartet nur 10 Sekunden auf die fertige Verbindung [TRANSPORT, Z. 1538-1542]. Darum wird
erst das Telefon bereit gemacht und dann `adb` gerufen:

1. Ist der Schalter an, hält die App **einen** wartenden Kanal zum Server offen. adbd muss dabei noch nicht laufen.
2. `harw phone connect` schickt „vorbereiten“. Diese Nachricht hat **kein Feld für Adresse oder Port**. Nur ein
   `harw phone`-Befehl löst sie aus, nie eine Verbindung auf den Socket. So weckt auch keine Wiederholung von `adb`
   das Telefon.
3. Die App prüft Schalter, Ablauf und Server. Wenn nötig setzt sie `adb_wifi_enabled` auf 1.
4. Die App fragt Android nach dem Dienst `_adb-tls-connect._tcp`, nimmt nur Treffer mit einer eigenen Adresse des
   Telefons und davon nur den Port. So findet auch Shizuku ihn [SHIZUKU]. Der Port wird bei jedem Vorbereiten neu
   gelesen. **Kein Durchprobieren von Ports.**
5. Die App verbindet zu `127.0.0.1:Port` und meldet „bereit“.
6. Erst jetzt legt der Server den Socket des Telefons an (0600) und ruft das unveränderte `adb` auf:
   `connect localfilesystem:/…/telefon.sock`. Das kann `adb` mindestens seit dem Zweig von Android 13 [EMU-CPP, Z. 92].
   Pfad gleich Gerätekennung, sie bleibt also gleich, auch wenn der Port wechselt. In der Hilfe von `adb connect` steht
   diese Form nicht, deshalb zuerst messen. Ob das Telefon da ist, liest der Befehl danach aus dem Gerätezustand.
7. Beginnt die erste Antwort von adbd nicht mit `STLS`, trennt die App. Damit geht nie unverschlüsseltes ADB durch den
   Tunnel.
8. Danach fließen Bytes in Blöcken von höchstens 16 KiB, wie beim Terminal (`harw-protocol/src/terminal.rs:50`). Eine
   ADB-Verbindung zugleich; ADB bündelt seine Ströme selbst.
9. Endet die Sitzung, entfernt der Server den Socket und ruft `adb disconnect` für das Telefon auf. Das beendet auch die
   Wiederholungen von `adb`, sonst 20 im Abstand von 3 Sekunden [ADB-CPP, Z. 1441-1475; TRANSPORT, Z. 149-150 und
   222-233]. Ein bloßes `adb connect` scheitert dann sofort, weil der Socket fehlt. Den Grund nennt `harw phone status`.
10. Fehler haben feste Gründe: Schalter aus, abgelaufen, kein WLAN, WLAN nicht vertraut, Recht fehlt, Port nicht
    gefunden, adbd antwortet nicht, Telefon nicht verbunden.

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

- **Stopp** in der Meldung oder Schalter aus: sofort, ohne Bestätigung, auch wenn der Server nicht erreichbar ist.
- Reihenfolge: Erlaubnis am Telefon löschen, Verbindung zu adbd schließen, Kanal schließen, dann drahtloses Debugging
  **und USB-Debugging** ausschalten. Android trennt dabei auch andere TLS-Verbindungen [WIFI-CPP,
  `disable_wifi_debugging`].
- **Warum beide.** Android beendet adbd nur, wenn beide aus sind [SVC16, Z. 403-407; SVC17, Z. 407-410]. Bleibt eines an,
  kann ein abgekoppelter Hintergrundprozess weiterlaufen: Beim Ende einer Shell bekommt nur ihr direkter Prozess ein
  Signal [SHELL-SVC, Z. 580-586]. Wird adbd dagegen beendet, tötet `init` dessen ganze Prozessgruppe [INIT, Z. 200-217
  und 978-983]. Nach dieser Lesart sterben abgekoppelte Prozesse mit; am Telefon ist das ungeprüft (Messung 6).
- **Leerlauf:** Nach 30 Minuten ohne ADB-Bytes endet die Sitzung, und drahtloses Debugging geht aus. Der Schalter
  bleibt an, der nächste `harw phone`-Befehl weckt alles wieder. Das ist kein Schutz vor Agenten, denn auch sie können
  diesen Befehl aufrufen.
- **Server weg:** Nach 5 Minuten ohne Verbindung zum Server gilt dasselbe wie bei Leerlauf.
- **App weg:** Bei Absturz, Update oder erzwungenem Beenden bleibt das drahtlose Debugging zunächst an, und gekoppelte
  Rechner erreichen das Telefon direkt, ohne unsere Meldung. Darum speichert die App „von Harw eingeschaltet“,
  **bevor** sie den Wert setzt, und löscht das erst, wenn er wieder 0 ist. Bei jedem Start des Dienstes, nach Update und
  Neustart schaltet sie zuerst aus, wenn der Vermerk da ist und keine Sitzung läuft. Ein **erzwungenes Beenden**, das
  auch die ADB-Shell auslösen darf [SHELL, Z. 207], kann sie erst beim nächsten Öffnen der App bereinigen.
- Gelingt das Ausschalten nicht, sagt die App: „Drahtloses Debugging ist noch an. Gekoppelte Rechner im selben WLAN oder
  über Tailscale erreichen das Telefon, auch dieser Server.“ Daneben steht ein Knopf zu den Einstellungen.

### 4.4 Anzeige und Befehle

**App**, Einstellungen, eigener Eintrag „Telefon zum Testen“, nicht im VPN-Bereich, weil es auch ohne VPN geht. Oben
genau **ein** Schalter mit der Dauer. Darunter Zustand in einem Satz, Server, Restzeit, letzte Benutzungen. Zustände:
Aus · Bereit · Verbunden · Wartet auf WLAN · Braucht dich.

| Befehl | Wirkung |
| --- | --- |
| `harw phone status` | Zustand, Grund, Restzeit, nächster Schritt |
| `harw phone setup` | führt einmalig durch 4.1 |
| `harw phone connect` | macht das Telefon bereit und verbindet; nennt Kennung und Server-Socket für eigene `adb`-Aufrufe |
| `harw phone adb -- …` | wie `connect`, dann das vorhandene `adb` mit eigenem Server und richtiger Kennung |
| `harw phone install DATEI` | installiert und prüft danach die Version auf dem Telefon |
| `harw phone stop` | beendet die Verbindung; kann den Schalter **nicht** einschalten |

## 5. Schutz

| Regel | Umsetzung |
| --- | --- |
| Am Anfang aus | Ohne gespeicherte Erlaubnis öffnet die App keinen Kanal |
| Ein Server, ein Telefon | Bindung an Knoten und Schlüssel beider Seiten, als Ganzes verglichen wie bei `StandingGrant`. Neu eingeschriebenes Gerät passt nie |
| Entscheidung am Telefon | Der Server zeigt den Zustand, kann aber weder einschalten noch verlängern |
| Nur adbd | Ziel fest `127.0.0.1`, Port nur aus der Abfrage bei Android, Antwort muss `STLS` sein |
| Bestätigung | Einschalten und Verlängern mit starkem Fingerabdruck oder Gesicht, nicht mit PIN: Wer Eingaben am Telefon auslösen kann, soll die Erlaubnis nicht selbst verlängern |
| Sichtbar | Dauerhafte Meldung mit Server, Restzeit, Stopp. Ist die Meldung blockiert, geht der Schalter nicht an |
| Dauer | „8 Stunden“ oder „bis ich ausschalte“, beim Einschalten gewählt (Entscheidung 1) |
| Uhr | „8 Stunden“ zählt mit `elapsedRealtime`, nicht mit der Uhrzeit: Die darf die ADB-Shell stellen [SHELL, Z. 291]. Ein Neustart beendet diese Erlaubnis. Gespeichert werden Startwert und Bootzähler; ist der Zähler anders oder die Zeit kleiner als der Startwert, ist sie vorbei |
| Protokoll | Ein kurzes am Telefon: wann, wie lange, wie viele Bytes, Ende und Grund. Nie Inhalte |
| Widerruf | Gerät auf dem Server gesperrt: Kanal endet wie beim Terminal. Ohne Verbindung zählt der Stopp am Telefon |
| Zusatzrecht der App | `WRITE_SECURE_SETTINGS` erlaubt mehr als diesen einen Wert. Genau eine Datei darf es benutzen: `adb_wifi_enabled` auf 1 oder 0, `adb_enabled` nur auf 0. Ein Test prüft das |

- **Was die App nicht sehen kann.** Der Inhalt ist verschlüsselt. Das Protokoll kann nicht sagen, *was* installiert
  wurde.
- **Restlücke am Telefon.** `adb` nimmt jedes Gerätezertifikat an [TRANSPORT, Z. 539-540]. Eine bösartige App auf dem
  Telefon könnte sich als adbd ausgeben und bekäme gesendete App-Pakete zu sehen, aber keine Shell-Rechte. Ob Android
  verlässlich sagen kann, wem ein Port gehört, ist ungeprüft.
- **Direkter Weg am Schalter vorbei.** Der gekoppelte Schlüssel gilt auch ohne unseren Tunnel, solange drahtloses
  Debugging an ist und der Server das Telefon direkt erreicht, etwa über Tailscale. Darum ist es außerhalb einer Sitzung
  aus (4.3), und der eigene `adb`-Server verbindet nie von selbst (4.2).

### 5.1 Agenten

**Klartext für die erste Fassung:** Ist der Schalter an, hat jeder Prozess unter deinem Server-Konto, also auch ein
Agent mit einer Shell dort, die **volle ADB-Shell**. Er kann Apps installieren, ersetzen und samt Daten löschen, den
Bildschirm ansehen, Eingaben auslösen, Protokolle und gemeinsam genutzte Dateien lesen, Daten debugbarer Apps öffnen
[RUN-AS], Einstellungen ändern und Apps Rechte geben. Je nach Version kommt er an SMS, Kontakte, Standort [SHELL].

**Der Stopp macht nichts rückgängig.** Was in dieser Zeit geändert wurde, bleibt:

- **Laufende Prozesse.** Ein Agent kann einen Prozess mit Shell-Rechten vom Terminal lösen, der selbst nach außen
  verbindet. Der Stopp soll ihn mit adbd beenden (4.3), belegt ist das nur im Quelltext. Was in einer gestarteten App
  läuft, gehört nicht zu adbd und bleibt.
- **Installierte Apps und vergebene Rechte.** Eine App mit solchen Rechten könnte Debugging auch wieder einschalten.
- **Ein mit `adb tcpip` gesetzter Port.** Er ist zu, solange adbd nicht läuft, und nach unserer Lesart beim nächsten
  Einschalten wieder offen, bis zum Neustart [MAIN-CPP].

Im Zweifel: Telefon neu starten, „USB-Debugging-Autorisierungen aufheben“ und unbekannte Apps löschen.

Eine Harwness-Rückfrage schützt nicht zuverlässig: Sie gilt nur für Agenten in Harwness, und im Modus Full Access fragt
nichts (`SECURITY.md:36-44`). Auch der eigene Schlüssel ist für alle Prozesse des Kontos lesbar. Der Schalter am Telefon
begrenzt, wann dieser Weg **hinein** führt. Er nimmt nichts zurück, was vorher geschah.

**Wer nicht herankommt:** andere Benutzer des Servers und Container mit Host-Netz (beide Sockets im Ordner 0700, nichts
auf Port 5037), Geräte im WLAN ohne gekoppelten Schlüssel, andere Geräte in Harw, und Agenten in der strengen Sandbox
ohne Host-Netz und ohne Home-Ordner (`harw-sandbox/src/bwrap.rs:5-7,21-26`). Das gilt, solange niemand den Ordner
einbindet.

**Zweite Fassung:** Schlüssel, `adb` und Socket gehören einem eigenen Systemkonto. Agenten erhalten nur benannte
Aufträge für eine Liste von Test-Apps: installieren, starten, beenden, testen, Protokoll dieser App, Bildschirmfoto
während sie vorn ist. Keine freie Shell, kein `adb`. Die volle Shell bleibt dir vorbehalten. Erst dann kostet „bis ich
ausschalte“ nicht mehr die volle Kontrolle für jeden Agenten. Wer auf dem Server Root wird, umgeht auch das.

Ein Rest bleibt auch dann: Eine installierte App führt ihren eigenen Code aus. Und wer eine richtig signierte neue
Harw-App installieren darf, bestimmt auch über den Schalter in ihr. Darum steht die echte Harw-App nie auf der Liste
für Agenten.

## 6. Testfassungen unserer Apps

Die echten Apps und ihre Daten dürfen bei Tests nie berührt werden.

- **Eigene Kennung.** Testfassungen heißen `dev.harw.mobile.pruef`, mit anderem Namen und Symbol. Android führt sie als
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

**Testlauf:** beide Pakete installieren (App und Tests, je mit Testkennung), dann `adb shell am instrument -w`,
Ergebnis und Protokoll holen, Testfassung stehen lassen. Nicht `connectedAndroidTest`: Dafür ist gemeldet, dass Gradle
die App danach deinstalliert und so ihre Daten löscht [AGP-ISSUE]. Einen `androidTest`-Ordner gibt es heute noch
nicht.

Eigene Kennung und eigener Signaturschlüssel sind der Schutz der echten Apps. Eine zusätzliche Rückfrage in
`harw phone install` bei echten Kennungen kommt frühestens später; sie hielte niemanden mit `adb` auf.

**Echte Harw-App über den eigenen Tunnel aktualisieren:** Die App wird beendet, der Tunnel reißt ab, der Befehl kann
trotz Erfolg einen Fehler zeigen. Deshalb wartet `harw phone install` auf die neue Verbindung und vergleicht die
Version, statt dem Rückgabewert zu glauben.

## 7. Ablauftests

„Echt“ heißt: braucht ein echtes Telefon. Die anderen laufen mit einem nachgebauten adbd auf Loopback.

| Nr. | Ablauf | Erwartung | Echt |
| --- | --- | --- | --- |
| 1 | Schalter nie berührt, Server ruft `connect` | kein Kanal, Grund „Schalter aus“, kein Port offen | nein |
| 2 | Einschalten, Testfassung installieren, starten, Protokoll holen | gelingt, Eintrag im Protokoll | ja |
| 3 | Dasselbe mit VPN an: App-Auswahl, ganzes Gerät, mit „Ohne VPN blockieren“ | gelingt in allen drei Lagen | ja |
| 4 | Kaltstart über Onion: drahtloses Debugging vorher aus, `harw phone connect` | App schaltet ein und findet den Port, erst nach „bereit“ läuft `adb connect` und gelingt; nach der Sitzung wieder aus | ja |
| 5 | Port wechselt zwischen zwei Befehlen | gleiche Kennung, zweiter Befehl gelingt | beides |
| 6 | WLAN-Wechsel während einer Installation | klarer Abbruch, keine halbe App, Wiederholung gelingt | ja |
| 7 | Nur mobile Daten | „Wartet auf WLAN“, kein Dauerversuch | ja |
| 8 | VPN mitten in der Sitzung an und aus | Abriss, der nächste Befehl verbindet ohne Handgriff am Telefon | ja |
| 9 | Neustart mit „bis ich ausschalte“ und mit „8 Stunden“ | erstes: nach Entsperren im WLAN bereit; zweites: aus | ja |
| 10 | Stopp, während `adb shell` offen ist | Shell endet sofort, neue Verbindung abgelehnt | ja |
| 11 | Stopp ohne Netz | Erlaubnis sofort weg, bleibt nach Rückkehr weg | beides |
| 12 | Gerät auf dem Server gesperrt | offener Kanal endet, neuer wird abgelehnt | beides |
| 13 | Anderer Server oder Schlüssel, oder „vorbereiten“ mit zusätzlichem Adressfeld | abgelehnt, keine Verbindung zu Loopback | nein |
| 14 | Port antwortet ohne `STLS` | sofort getrennt | nein |
| 15 | Zweite ADB-Verbindung zugleich | abgelehnt, erste läuft weiter | nein |
| 16 | 30 Minuten Leerlauf, dann `harw phone connect` | erst zu, dann wieder da; `adb connect` allein scheitert sofort und weckt nichts | beides |
| 17 | Harw-App über den Tunnel aktualisieren | Version stimmt, Schalter bleibt | ja |
| 18 | Testlauf von Harwness | echte App: Version, Installationszeit und Daten unverändert | ja |
| 19 | Während einer Sitzung: anderer Benutzer des Servers und Container mit Host-Netz versuchen `127.0.0.1:5037` und beide Sockets | 5037 kennt das Telefon nicht, beide Sockets verweigern den Zugriff | nein |
| 20 | Recht entzogen oder Entwickleroptionen aus | „Braucht dich“ mit genau einem nächsten Schritt | ja |
| 21 | Acht Tage nach dem Koppeln | verbindet ohne neues Koppeln | ja |
| 22 | Abgekoppelten Prozess über `adb shell` starten, dann Stopp, einmal mit vorher eingeschaltetem USB-Debugging | adbd und Prozess sind weg | ja |
| 23 | Bei „8 Stunden“ Uhr über `adb` zurückstellen | Restzeit läuft unverändert ab | beides |
| 24 | App während einer Sitzung beenden: Absturz, Update, erzwungen | nach dem nächsten Start der App ist drahtloses Debugging aus | ja |
| 25 | Verbindung zum Server fällt länger als 5 Minuten aus | drahtloses Debugging aus, Schalter bleibt | ja |
| 26 | Wechsel in ein unbekanntes WLAN, dann zehnmal `harw phone connect` | höchstens eine Android-Frage, sonst Grund „WLAN nicht vertraut“ | ja |

## 8. Arbeitspakete

`mobile/` gehört der parallelen Sitzung. Pakete dort baut sie selbst oder gibt sie ausdrücklich ab. „Hier“ meint die
Sitzung, die Gateway und Befehlszeile betreut.

| Paket | Inhalt und Dateien | Braucht | Wer |
| --- | --- | --- | --- |
| P0 | Messungen aus Abschnitt 9, mit kleiner Wegwerf-App unter eigener Kennung | – | parallele Sitzung, mit der Eigentümerin am Telefon |
| P1 | Vertrag: `harw-protocol/src/channel.rs` (neuer `ClientChannel`), neu `harw-protocol/src/phone_adb.rs`: Nachrichten, Grenzen, Gründe, Erlaubnistyp mit Dauer | P0, Entscheidung 1 | hier, von der parallelen Sitzung gegengelesen |
| P2 | Server: neu `harw-node-listener/src/phone_adb.rs` nach `terminal.rs`, Einbau in `harw-node-listener/src/lib.rs`; Socket-Dienst, eigener `adb`-Server und Einbau bei `harw-cli/src/session_serve_remote.rs:2296-2312` | P1 | hier |
| P3 | Client-Kanal: `harw-session-remote/src/connector.rs`, neu `phone_adb.rs`, eigene Grenzen neben `harw-session-ws/src/limits.rs` | P1 | hier |
| P4 | Befehle: neu `harw-cli/src/phone_cmd.rs` und `harw-cli/src/cli/phone.rs`, `docs/cli.md` | P2 | hier |
| P5 | Telefon-Kern: neu `mobile/rust/src/core/phone_adb.rs`, Wählen in `core/route.rs`; Erlaubnis und Protokoll nach `diagnostics/standing.rs` | P1, P3 | parallele Sitzung |
| P6 | Android: neu `PhoneAdbSwitch.kt` (Einstellungen, Vermerk und Aufräumen, Portsuche, einzige Datei mit dem Zusatzrecht), Seite in `SettingsHub.kt`, Meldung in `HarwConnectionService.kt`, Manifest, Texte | P5 | parallele Sitzung |
| P7 | Testfassung nach Abschnitt 6: `build.gradle.kts`, drei Kennungsprüfungen samt nativem Kern, Ressourcen, `phone-adb` | – | parallele Sitzung |
| P8 | Ablauftests: ohne Telefon in den Testordnern der Crates, mit Telefon in `mobile/PHONE-TEST.md` | P2-P7 | beide, je eigener Teil |
| P9 | Zweite Fassung: eigenes Systemkonto, benannte Aufträge, Werkzeug für Agenten | P8 | hier |

Neue Verbindungsstellen gehören in `xtask/connection-inventory.toml`, sonst schlägt die Prüfung fehl. Für `harw-vpn`
erwarten wir keine Änderung. Für `harw-onion` wohl auch nicht, weil `dial_hub_isolated`
(`harw-onion/src/client/vpn.rs:216-230`) neutral ist; das klärt P5.

- **Schon vorher nützlich:** P7 allein. Danach berühren Tests über USB oder den heutigen Weg die echte App nicht mehr.
- **Kleine erste Fassung:** P0 bis P6 mit einem Server, einem Telefon, zwei Dauern zur Wahl, Meldung mit Stopp,
  Leerlauf-Ende, einem kurzen Protokoll am Telefon und den Befehlen aus 4.4. Ohne Agentenwerkzeug, ohne festen Port,
  ohne zweites Protokoll auf dem Server.

## 9. Zuerst am Telefon messen

Nichts bauen, bevor 1 bis 6 beantwortet sind. Scheitert 1 oder 2, fällt Weg A, und D wird der Weg. Überlebt in 6 ein
Prozess den Stopp, muss die App beim Stopp zum Neustart des Telefons raten.

1. Android-Version, Hersteller und Sicherheitsstand. Mindestens 2026-05-01, dort ist eine kritische Lücke in adbd
   geschlossen (CVE-2026-0073) [BULLETIN]. Ist das Telefon älter: erst aktualisieren.
2. Erreicht eine normale App adbd auf `127.0.0.1`: VPN aus, VPN für einzelne Apps, VPN für alles, mit „Ohne VPN
   blockieren“?
3. Kann die App nach der einmaligen Erlaubnis drahtloses Debugging einschalten? Auch nach Neustart, App-Update und
   Wechsel des WLAN-Senders? Geht es mit ausgeschaltetem USB-Debugging? Verlangt der Hersteller einen zusätzlichen
   Schalter?
4. Findet `NsdManager` den Port, auch bei dunklem Bildschirm und mit VPN?
5. Läuft das `adb` auf dem Server mit `-L localfilesystem:…` und eigenem `HOME` neben dem gewöhnlichen, ohne ihn zu
   stören? Nimmt es `connect localfilesystem:…` an, samt `-s`, `install`, `logcat`, `disconnect` und neuem Verbinden?
6. Endet adbd wirklich, wenn beide Debugging-Schalter aus sind, und stirbt ein abgekoppelter Prozess mit? Öffnet adbd
   ohne USB-Debugging den Standardport 5555? Das tut es laut Quelltext, wenn es keinen USB-Endpunkt findet [MAIN-CPP,
   `!is_usb`]. Ist nach `adb tcpip` und Stopp der Port zu, und erkennt die App ihn beim nächsten Einschalten?
7. Kaltstart über Onion: Wie lange dauert „vorbereiten“ bis „bereit“, und wie lange danach `adb connect`? Das zweite
   muss deutlich unter 10 Sekunden bleiben.
8. Installationsdauer und Stabilität eines echten Pakets über Onion, mit und ohne `ADB_BURST_MODE`.
9. Hält der wartende Kanal eine Nacht im Ruhezustand, und was kostet das an Akku?
10. Hält die Kopplung länger als sieben Tage?
11. Wie verhält sich ein unbekanntes WLAN: Fällt der Wert auf 0 zurück, und wie oft fragt Android?

**Äußeres Risiko.** Ein ADB-Betreuer bei Google hat im Juli 2026 laut Berichten gefragt, ob adbd nur noch am WLAN
lauschen soll [WLAN0]. Das würde Weg A und auch ADB über Tailscale beenden. Eine Entscheidung haben wir nicht
gefunden, den Eintrag selbst nicht gelesen. AOSP 17 enthält außerdem schon ein Recht `USE_LOOPBACK_INTERFACE` hinter
einem Schalter [MANIFEST17, Z. 3874]. USB und D bleiben deshalb als Rückfall erhalten, und vor P5 wird der Stand neu
geprüft.

## 10. Offene Entscheidungen

1. **Welche Dauer willst du benutzen?** Vor P1 zu klären, denn davon hängt der Erlaubnistyp ab. Empfehlung: beide
   anbieten, nichts vorauswählen. Willst du wirklich nicht jeden Tag etwas einschalten, ist es „bis ich ausschalte“. Der
   Preis: Jeder Agent mit Shell auf dem Server hat dann dauerhaft volle Kontrolle über das Telefon, bis die zweite
   Fassung gebaut ist. Ist dir das zu viel, reicht nur „8 Stunden“, mit einmal Bestätigen am Tag.
2. **Was dürfen Agenten?** Empfehlung: benannte Aufträge nur für Test-Apps, volle Shell nur für die Eigentümerin. Bis
   das gebaut ist, gilt der Klartext in 5.1.
3. **Soll es auch unterwegs ohne WLAN gehen?** Empfehlung: nein, dort D zum Installieren. Alternative: Weg C als
   eigener, auffälliger Schalter bis zum Neustart, mit offenem Port in jedem Netz.

## 11. Quellen

AOSP gelesen am 2026-12-26 in den Zweigen `main`, `android16-release` und `android17-release`. „adb/“ steht für
`https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/main/`, „fw16/“ und „fw17/“ für
`https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android16-release/` und `…/android17-release/`.

- [ADB] https://developer.android.com/tools/adb · [VPN] https://developer.android.com/develop/connectivity/vpn
- [LNP] https://developer.android.com/privacy-and-security/local-network-permission · [VARIANTS] https://developer.android.com/build/build-variants
- [BLOG17] https://android-developers.googleblog.com/2026/09/wireless-debugging-adb-wifi-2.html
- [BULLETIN] https://source.android.com/docs/security/bulletin/2026/2026-05-01
- [WIFI-MD] adb/docs/dev/adb_wifi.md · [DELAYED-ACK] adb/docs/dev/delayed_ack.md
- [WIFI-CPP] adb/daemon/adb_wifi.cpp · [MAIN-CPP] adb/daemon/main.cpp · [TRANSPORT] adb/transport.cpp · [ADB-H] adb/adb.h
- [CMDLINE] adb/client/commandline.cpp · [ADB-CPP] adb/adb.cpp · [ADB-MDNS] adb/adb_mdns.cpp · [ADB-UTILS] adb/adb_utils.cpp · [SHELL-SVC] adb/daemon/shell_service.cpp
- [EMU-CPP] adb/client/transport_emulator.cpp, in den Zweigen von Android 13 und 14 `client/transport_local.cpp`
- [DM16] fw16/services/core/java/com/android/server/adb/AdbDebuggingManager.java · [DM17] fw17/, gleiche Datei
- [SVC16] fw16/services/core/java/com/android/server/adb/AdbService.java · [SVC17] fw17/, gleiche Datei
- [INIT] https://android.googlesource.com/platform/system/core/+/refs/heads/main/init/service.cpp
- [SETTINGS] fw16/core/java/android/provider/Settings.java · [MANIFEST17] fw17/core/res/AndroidManifest.xml
- [SHELL] https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/packages/Shell/AndroidManifest.xml
- [RUN-AS] https://android.googlesource.com/platform/system/core/+/refs/heads/main/run-as/run-as.cpp
- [AGP-ISSUE] https://issuetracker.google.com/issues/295039976 (nur über die Suche gelesen) · [SHIZUKU] https://github.com/RikkaApps/Shizuku, `AdbMdns.kt` (nur als Vorbild)
- [WLAN0] https://kitsumed.github.io/blog/posts/android-may-soon-restrict-on-device-adb/ (keine offizielle Quelle)
