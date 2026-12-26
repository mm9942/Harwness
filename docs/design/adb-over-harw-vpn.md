# ADB über die Harw-Verbindung

> Status: Entwurf, nichts davon ist gebaut · Stand: 2026-12-26 · Codebasis: `d89b3e19`

„Harw-VPN“ meint den VPN-Dienst der Harw-App (`HarwVpnService`). „Ungeprüft“ heißt: nicht bestätigt, vor dem Bauen am
Telefon messen. Android-Aussagen stammen aus AOSP oder der offiziellen Dokumentation, Ausnahmen sind genannt; das
Telefon eines Herstellers kann abweichen. Quellen stehen in Abschnitt 11.

## 1. Kurzfassung für die Eigentümerin

**Was du danach kannst.** Du legst in der Harw-App einen Schalter um: „Dieser Server darf mein Telefon zum Testen
benutzen“. Danach kann dein Server deine eigenen Apps installieren, starten, testen und ihre Meldungen lesen. Das geht
mit eingeschaltetem Harw-VPN und auch ohne. Tailscale brauchst du dafür nicht mehr. Adresse und Nummer musst du nie
abtippen, und das drahtlose Debugging schaltet die App bei Bedarf selbst ein und wieder aus.

**Was du einmal tun musst** (wer heute schon drahtlos verbunden ist, hat 1 und 2 meist erledigt):

1. Entwickleroptionen und USB-Debugging einschalten.
2. Den Server einmal koppeln.
3. Bei deinem WLAN „In diesem Netzwerk immer erlauben“ ankreuzen.
4. Der App einmal erlauben, das drahtlose Debugging selbst zu schalten. Den Befehl dafür führt der Server aus, während
   er noch auf dem alten Weg verbunden ist.
5. In der App den Schalter umlegen und mit Fingerabdruck bestätigen.

**Nach einem Neustart.** Telefon entsperren und im vertrauten WLAN sein. Den Rest soll die App selbst tun. War der
Schalter noch gültig, bleibt er es.

**Was Android nicht erlaubt.**

- Ohne WLAN, also nur mit mobilen Daten, lässt sich drahtloses Debugging nicht einschalten. Daran ändert kein VPN
  etwas. Eine neue App-Version kannst du dann trotzdem laden und von Hand installieren, aber ohne Tests und
  Protokolle.
- In einem fremden WLAN musst du einmal zustimmen, bis Android 16 sogar je WLAN-Sender.
- Es ist immer nur ein VPN aktiv. Schaltest du das Harw-VPN ein, geht Tailscale aus.

**Was du wissen solltest.** Solange der Schalter an ist, kann der Server auf dem Telefon viel mehr als installieren:
Bildschirm ansehen, tippen, Dateien lesen. Das gilt dann auch für Agenten auf dem Server. Deshalb ist er am Anfang
aus, zeigt dauerhaft eine Meldung und hat dort einen Stopp-Knopf.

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
| Fremdes WLAN | erst nach deiner Zustimmung | Port dort offen | geht |
| Neustart | nach Entsperren im vertrauten WLAN von selbst | muss neu gestartet werden | geht |
| Update der Harw-App | Tunnel endet, Dienst startet neu, Schalter bleibt | wie A | geht |
| Verbindung weg | `adb` versucht es rund eine Minute, danach neuer Aufruf | wie A | Übertragung neu |

Belege zu Android: Abschalten bei verlorenem WLAN oder anderem Sender und Verweigern ohne WLAN in Android 16 [DM16, Z.
646-695 und 1049-1070], automatisches Fortsetzen in Android 17 [DM17, Z. 932-1012; BLOG17]. Dort hängt es an einem
Schalter im Quelltext; der Stand auf echten Geräten ist ungeprüft. `adb` wiederholt 20-mal im Abstand von 3 Sekunden
[TRANSPORT, Z. 149-150].

## 4. Ablauf

### 4.1 Einmalige Einrichtung

1. Entwickleroptionen, USB-Debugging und drahtloses Debugging am Telefon einschalten, im WLAN „immer erlauben“
   ankreuzen.
2. Server koppeln: USB-Kabel oder `adb pair` im selben WLAN oder über Tailscale, **bevor** das Harw-VPN läuft. Für das
   Koppeln öffnet Android einen eigenen Port, den der Tunnel absichtlich nicht bedient.
3. `harw phone setup` prüft die Verbindung und führt nach Rückfrage einen Befehl aus:
   `adb shell pm grant dev.harw.mobile android.permission.WRITE_SECURE_SETTINGS`.
   Seine Schutzstufe `development` lässt das zu [MANIFEST17, Z. 5768]. Im Manifest der App fehlt es heute noch.
4. Die App fragt einmal nach „Geräte in der Nähe“ (`ACCESS_LOCAL_NETWORK`). Android 17 verlangt das für `NsdManager`
   [LNP], und wir zielen auf SDK 37 (`build.gradle.kts:67`).
5. Schalter in der App umlegen. Die Seite zeigt Server, Dauer und den Satz „Volle Kontrolle über das Telefon, solange
   an“. Danach Fingerabdruck, wie in Abschnitt 5 beschrieben.

Zu messen: Android vergisst gekoppelte Schlüssel nach sieben Tagen, wenn die Zeit nicht erneuert wird [DM16, Z.
2116-2138; SETTINGS, Z. 16817]. Nach unserer Lesart erneuert eine WLAN-Verbindung sie nicht [DM16, Z. 1194-1200], die
Dokumentation spricht dagegen nur vom Widerruf [ADB]. Stimmt unsere Lesart, kommt „Zeitlimit für ADB-Autorisierung
deaktivieren“ als sechster Schritt dazu. Von Hand, denn es gilt für alle gekoppelten Rechner.

### 4.2 Tägliche Benutzung

```
adb ── Unix-Socket ── Gateway ══ Onion, beidseitig geprüft ══ Harw-App ── 127.0.0.1:Port ── adbd
└──────────────────────────── TLS zwischen adb und adbd ─────────────────────────────────┘
```

1. Ist der Schalter an, hält die App **einen** wartenden Kanal zum Server offen. adbd muss dabei noch nicht laufen.
2. Der Server legt einen Unix-Socket an, Ordner 0700, Socket 0600. Kein TCP-Port, denn der stünde jedem Benutzer des
   Servers offen.
3. Das unveränderte `adb` verbindet sich: `adb connect localfilesystem:/…/telefon.sock`. Das kann `adb` mindestens
   seit dem Zweig von Android 13 [EMU-CPP, Z. 92]. Pfad gleich Gerätekennung, sie bleibt also immer gleich, auch wenn
   der Port auf dem Telefon wechselt. In der Hilfe von `adb connect` steht diese Form nicht, deshalb zuerst messen.
4. Der Server schickt „öffnen“. Diese Nachricht hat **kein Feld für Adresse oder Port**.
5. Die App prüft Schalter, Ablauf und Server. Wenn nötig setzt sie `adb_wifi_enabled` auf 1.
6. Die App fragt Android nach dem Dienst `_adb-tls-connect._tcp`, nimmt nur Treffer mit einer eigenen Adresse des
   Telefons und davon nur den Port. So findet auch Shizuku ihn [SHIZUKU]. Portwechsel werden bei jedem Öffnen neu
   gelesen. **Kein Durchprobieren von Ports.**
7. Die App verbindet zu `127.0.0.1:Port`. Beginnt die Antwort nicht mit `STLS`, trennt sie. Damit geht nie
   unverschlüsseltes ADB durch den Tunnel.
8. Danach fließen Bytes in Blöcken von höchstens 16 KiB, wie beim Terminal (`harw-protocol/src/terminal.rs:50`). Eine
   ADB-Verbindung zugleich; ADB bündelt seine Ströme selbst.
9. Fehler haben feste Gründe: Schalter aus, abgelaufen, kein WLAN, WLAN nicht vertraut, Recht fehlt, Port nicht
   gefunden, adbd antwortet nicht, Telefon nicht verbunden.

**Tempo.** Ohne Sondermodus ist je Strom nur ein Paket von höchstens 1 MiB unterwegs [DELAYED-ACK, ADB-H]. Bei
angenommenen 0,5 s Hin- und Rückweg über Tor dauert ein Paket von 100 MiB mindestens rund 50 s, eher mehr. Gemessen
ist nichts. Der Kanal braucht eigene Grenzen: Die Vorgabe von 60 Minuten und 512 MiB würde große Installationen
abschneiden; für Dateien gilt schon 6 Stunden und 8 GiB (`harw-session-ws/src/limits.rs:46-72`).

### 4.3 Beenden

- **Stopp** in der Meldung oder Schalter aus: sofort, ohne Bestätigung, auch wenn der Server nicht erreichbar ist.
- Reihenfolge: Erlaubnis am Telefon löschen, Verbindung zu adbd schließen, Kanal schließen, dann drahtloses Debugging
  ausschalten, falls die App es eingeschaltet hat. Android trennt dabei auch andere TLS-Verbindungen [WIFI-CPP,
  `disable_wifi_debugging`].
- Hattest du es selbst eingeschaltet, bleibt es an. Die App sagt dann: „Drahtloses Debugging ist weiterhin an.
  Gekoppelte Rechner im selben Netz erreichen das Telefon direkt.“ Daneben steht ein Knopf zum Ausschalten.
- Leerlauf: nach 30 Minuten ohne ADB-Bytes endet die ADB-Verbindung und drahtloses Debugging geht aus. Der Schalter
  bleibt an, der nächste `harw phone`-Befehl weckt alles wieder. Der Server nimmt nach einem Leerlauf-Ende 90 Sekunden
  lang nur `harw phone` an, sonst holt die Wiederholung von `adb` die Verbindung gleich zurück.

### 4.4 Anzeige und Befehle

**App**, Einstellungen, eigener Eintrag „Telefon zum Testen“, nicht im VPN-Bereich, weil es auch ohne VPN geht. Oben
genau **ein** Schalter. Darunter Zustand in einem Satz, Server, Restzeit, letzte Benutzung, Zugriffsliste. Zustände:
Aus · Bereit · Verbunden · Wartet auf WLAN · Braucht dich.

| Befehl | Wirkung |
| --- | --- |
| `harw phone status` | Zustand, Grund, Restzeit, nächster Schritt |
| `harw phone setup` | führt einmalig durch 4.1 |
| `harw phone connect` | weckt die Verbindung, gibt die Kennung für `adb -s` aus |
| `harw phone adb -- …` | ruft das vorhandene `adb` mit der richtigen Kennung auf |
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
| Zeitgrenze | 8 Stunden als Vorgabe (Entscheidung 1), dazu 30 Minuten Leerlauf |
| Zugriffsliste | Am Telefon: wann, wie lange, wie viele Bytes, Ende und Grund. Nie Inhalte. Auf dem Server zusätzlich, welcher `harw phone`-Befehl lief |
| Widerruf | Gerät auf dem Server gesperrt: Kanal endet wie beim Terminal. Ohne Verbindung zählt der Stopp am Telefon |
| Zusatzrecht der App | `WRITE_SECURE_SETTINGS` erlaubt mehr als diesen einen Wert. Genau eine Datei darf es benutzen, nur für `adb_wifi_enabled`; ein Test prüft das |

- **Was die App nicht sehen kann.** Der Inhalt ist verschlüsselt. Die Zugriffsliste kann nicht sagen, *was* installiert
  wurde. Das weiß nur der Server.
- **Restlücke am Telefon.** `adb` nimmt jedes Gerätezertifikat an [TRANSPORT, Z. 539-540]. Eine bösartige App auf dem
  Telefon könnte sich als adbd ausgeben und bekäme gesendete App-Pakete zu sehen, aber keine Shell-Rechte. Ob Android
  verlässlich sagen kann, wem ein Port gehört, ist ungeprüft.
- **Direkter Weg am Schalter vorbei.** Der gekoppelte Schlüssel gilt auch ohne unseren Tunnel, solange drahtloses
  Debugging an ist und der Server das Telefon direkt erreicht. Darum schaltet die App es aus, und `adb` läuft auf dem
  Server ohne automatisches Verbinden (`ADB_MDNS_AUTO_CONNECT` [ADB-MAN], genauer Wert ungeprüft).

### 5.1 Agenten

**Klartext für die erste Fassung:** Ist der Schalter an, hat jeder Prozess unter deinem Server-Konto, also auch ein
Agent mit einer Shell dort, die **volle ADB-Shell**. Er kann Apps installieren, ersetzen und samt Daten löschen, den
Bildschirm ansehen, Eingaben auslösen, Protokolle und gemeinsam genutzte Dateien lesen, Daten debugbarer Apps öffnen
[RUN-AS], Einstellungen ändern und Apps Rechte geben. Je nach Version kommt er an SMS, Kontakte, Standort [SHELL].

**Der Stopp macht nichts rückgängig.** Was in dieser Zeit geändert wurde, bleibt: installierte Apps, vergebene Rechte,
sogar ein mit `adb tcpip` geöffneter Port bis zum Neustart. Der Stopp beendet unseren Weg und das drahtlose Debugging.
Im Zweifel: Telefon neu starten und „USB-Debugging-Autorisierungen aufheben“.

Eine Harwness-Rückfrage schützt nicht zuverlässig: Sie gilt nur für Agenten in Harwness, und im Modus Full Access fragt
nichts (`SECURITY.md:36-44`). Auch der Schlüssel unter `~/.android` ist für alle Prozesse des Kontos lesbar. Die Grenze
ist der Schalter am Telefon: Solange er aus ist, führt dieser Weg nicht hinein.

**Wer nicht herankommt:** andere Benutzer des Servers (Socket 0600), Geräte im WLAN ohne gekoppelten Schlüssel, andere
Geräte in Harw, und Agenten in der strengen Sandbox ohne Host-Netz und ohne Home-Ordner
(`harw-sandbox/src/bwrap.rs:5-7,21-26`), solange niemand den Socket einbindet.

**Zweite Fassung:** Schlüssel, `adb` und Socket gehören einem eigenen Systemkonto. Agenten erhalten nur benannte
Aufträge für eine Liste von Test-Apps: installieren, starten, beenden, testen, Protokoll dieser App, Bildschirmfoto
während sie vorn ist. Keine freie Shell, kein `adb`. Die volle Shell bleibt dir vorbehalten. Erst dann ist „bis ich
ausschalte“ für Agenten vertretbar. Wer auf dem Server Root wird, umgeht auch das.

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
- Zwei Stellen verlangen fest `dev.harw.mobile`: `AndroidVaultBiometricSlot.kt:544` und
  `AndroidUiaRoomPinNative.kt:653`. Sie brauchen die Kennung des jeweiligen Baus, sonst schlagen Fingerabdruck und
  Raum-PIN in der Testfassung fehl.
- `phone-adb` startet fest `dev.harw.mobile/.MainActivity` (Zeile 71).
- `verify-ota-release.py:28` lässt nur die echte Kennung zu. **So lassen**, damit eine Testfassung nie als Update
  verteilt wird.
- VPN in der Testfassung aus (`harw_vpn_supported` auf `false`). Sonst beendet sie das VPN der echten App und damit
  den eigenen Testweg.
- Eigene Einschreibung an einem Test-Gateway mit eigenem Home, nie die Owner-Identität. Push bleibt aus.

**Testlauf:** beide Pakete installieren (App und Tests, je mit Testkennung), dann `adb shell am instrument -w`,
Ergebnis und Protokoll holen, Testfassung stehen lassen. Nicht `connectedAndroidTest`: Dafür ist gemeldet, dass Gradle
die App danach deinstalliert und so ihre Daten löscht [AGP-ISSUE]. Einen `androidTest`-Ordner gibt es heute noch
nicht.

**Sperre gegen Versehen:** `harw phone install` liest vorher Kennung und Signatur aus der Datei. Für eine echte
Kennung verlangt es `--echt` und fragt nach. Löschen und Datenleeren gibt es dort gar nicht. Das schützt vor Fehlern,
nicht vor jemandem mit `adb`.

**Echte Harw-App über den eigenen Tunnel aktualisieren:** Die App wird beendet, der Tunnel reißt ab, der Befehl kann
trotz Erfolg einen Fehler zeigen. Deshalb wartet `harw phone install` auf die neue Verbindung und vergleicht die
Version, statt dem Rückgabewert zu glauben.

## 7. Ablauftests

„Echt“ heißt: braucht ein echtes Telefon. Die anderen laufen mit einem nachgebauten adbd auf Loopback.

| Nr. | Ablauf | Erwartung | Echt |
| --- | --- | --- | --- |
| 1 | Schalter nie berührt, Server ruft `connect` | kein Kanal, Grund „Schalter aus“, kein Port offen | nein |
| 2 | Einschalten, Testfassung installieren, starten, Protokoll holen | gelingt, Eintrag in der Zugriffsliste | ja |
| 3 | Dasselbe mit VPN an: App-Auswahl, ganzes Gerät, mit „Ohne VPN blockieren“ | gelingt in allen drei Lagen | ja |
| 4 | Drahtloses Debugging vorher aus | App schaltet ein, findet Port, danach wieder aus | ja |
| 5 | Port wechselt zwischen zwei Befehlen | gleiche Kennung, zweiter Befehl gelingt | beides |
| 6 | WLAN-Wechsel während einer Installation | klarer Abbruch, keine halbe App, Wiederholung gelingt | ja |
| 7 | Nur mobile Daten | „Wartet auf WLAN“, kein Dauerversuch | ja |
| 8 | VPN mitten in der Sitzung an und aus | Abriss, neue Verbindung ohne Handgriff | ja |
| 9 | Neustart mit gültigem und mit abgelaufenem Schalter | gültig: nach Entsperren im WLAN bereit, Restzeit läuft weiter; abgelaufen: bleibt aus | ja |
| 10 | Stopp, während `adb shell` offen ist | Shell endet sofort, neue Verbindung abgelehnt | ja |
| 11 | Stopp ohne Netz | Erlaubnis sofort weg, bleibt nach Rückkehr weg | beides |
| 12 | Gerät auf dem Server gesperrt | offener Kanal endet, neuer wird abgelehnt | beides |
| 13 | Anderer Server oder Schlüssel, oder „öffnen“ mit zusätzlichem Adressfeld | abgelehnt, keine Verbindung zu Loopback | nein |
| 14 | Port antwortet ohne `STLS` | sofort getrennt | nein |
| 15 | Zweite ADB-Verbindung zugleich | abgelehnt, erste läuft weiter | nein |
| 16 | 30 Minuten Leerlauf, dann `harw phone connect` | erst zu, dann wieder da; `adb` allein weckt nicht sofort | beides |
| 17 | Harw-App über den Tunnel aktualisieren | Version stimmt, Schalter bleibt | ja |
| 18 | Testlauf von Harwness | echte App: Version, Installationszeit und Daten unverändert | ja |
| 19 | Anderer Benutzer des Servers öffnet den Socket | Zugriff verweigert | nein |
| 20 | Recht entzogen oder Entwickleroptionen aus | „Braucht dich“ mit genau einem nächsten Schritt | ja |
| 21 | Acht Tage nach dem Koppeln | verbindet ohne neues Koppeln | ja |

## 8. Arbeitspakete

`mobile/` gehört der parallelen Sitzung. Pakete dort baut sie selbst oder gibt sie ausdrücklich ab. „Hier“ meint die
Sitzung, die Gateway und Befehlszeile betreut.

| Paket | Inhalt und Dateien | Braucht | Wer |
| --- | --- | --- | --- |
| P0 | Messungen aus Abschnitt 9, mit kleiner Wegwerf-App unter eigener Kennung | – | parallele Sitzung, mit der Eigentümerin am Telefon |
| P1 | Vertrag: `harw-protocol/src/channel.rs` (neuer `ClientChannel`), neu `harw-protocol/src/phone_adb.rs`: Nachrichten, Grenzen, Gründe, Erlaubnistyp | P0 | hier, von der parallelen Sitzung gegengelesen |
| P2 | Server: neu `harw-node-listener/src/phone_adb.rs` nach `terminal.rs`, Einbau in `harw-node-listener/src/lib.rs`; Socket-Dienst und Einbau bei `harw-cli/src/session_serve_remote.rs:2296-2312` | P1 | hier |
| P3 | Client-Kanal: `harw-session-remote/src/connector.rs`, neu `phone_adb.rs`, eigene Grenzen neben `harw-session-ws/src/limits.rs` | P1 | hier |
| P4 | Befehle: neu `harw-cli/src/phone_cmd.rs` und `harw-cli/src/cli/phone.rs`, `docs/cli.md` | P2 | hier |
| P5 | Telefon-Kern: neu `mobile/rust/src/core/phone_adb.rs`, Wählen in `core/route.rs`; Erlaubnis und Zugriffsliste nach `diagnostics/standing.rs` | P1, P3 | parallele Sitzung |
| P6 | Android: neu `PhoneAdbSwitch.kt` (Einstellung, Portsuche, einzige Datei mit dem Zusatzrecht), Seite in `SettingsHub.kt`, Meldung in `HarwConnectionService.kt`, Manifest, Texte | P5 | parallele Sitzung |
| P7 | Testfassung nach Abschnitt 6: `build.gradle.kts`, zwei Kennungsprüfungen, Ressourcen, `phone-adb` | – | parallele Sitzung |
| P8 | Ablauftests: ohne Telefon in den Testordnern der Crates, mit Telefon in `mobile/PHONE-TEST.md` | P2-P7 | beide, je eigener Teil |
| P9 | Zweite Fassung: eigenes Systemkonto, benannte Aufträge, Werkzeug für Agenten | P8 | hier |

Neue Verbindungsstellen gehören in `xtask/connection-inventory.toml`, sonst schlägt die Prüfung fehl. Für `harw-vpn`
erwarten wir keine Änderung. Für `harw-onion` wohl auch nicht, weil `dial_hub_isolated`
(`harw-onion/src/client/vpn.rs:216-230`) neutral ist; das klärt P5.

- **Schon vorher nützlich:** P7 allein. Danach berühren Tests über USB oder den heutigen Weg die echte App nicht mehr.
- **Kleine erste Fassung:** P0 bis P6 mit einem Server, einem Telefon, Dauer fest 8 Stunden und den Befehlen aus 4.4.
  Ohne Dauer-Auswahl, ohne Agentenwerkzeug, ohne festen Port.

## 9. Zuerst am Telefon messen

Nichts bauen, bevor 1 bis 5 beantwortet sind. Scheitert 1 oder 2, fällt Weg A, und D wird der Weg.

1. Android-Version, Hersteller und Sicherheitsstand. Mindestens 2026-05-01, dort ist eine kritische Lücke in adbd
   geschlossen (CVE-2026-0073) [BULLETIN]. Ist das Telefon älter: erst aktualisieren.
2. Erreicht eine normale App adbd auf `127.0.0.1`: VPN aus, VPN für einzelne Apps, VPN für alles, mit „Ohne VPN
   blockieren“?
3. Kann die App nach der einmaligen Erlaubnis drahtloses Debugging einschalten? Auch nach Neustart, App-Update und
   Wechsel des WLAN-Senders? Verlangt der Hersteller einen zusätzlichen Schalter?
4. Findet `NsdManager` den Port, auch bei dunklem Bildschirm und mit VPN?
5. Nimmt das `adb` auf dem Server `connect localfilesystem:…` an, samt `-s`, `install`, `logcat` und Wiederverbinden?
6. Installationsdauer und Stabilität eines echten Pakets über Onion, mit und ohne `ADB_BURST_MODE`.
7. Hält der wartende Kanal eine Nacht im Ruhezustand, und was kostet das an Akku?
8. Hält die Kopplung länger als sieben Tage? Beendet das Ausschalten eine laufende `adb`-Sitzung wirklich, und erkennt
   die App danach einen mit `adb tcpip` geöffneten Port?

**Äußeres Risiko.** Ein ADB-Betreuer bei Google hat im Juli 2026 laut Berichten gefragt, ob adbd nur noch am WLAN
lauschen soll [WLAN0]. Das würde Weg A und auch ADB über Tailscale beenden. Eine Entscheidung haben wir nicht
gefunden, den Eintrag selbst nicht gelesen. AOSP 17 enthält außerdem schon ein Recht `USE_LOOPBACK_INTERFACE` hinter
einem Schalter [MANIFEST17, Z. 3874]. USB und D bleiben deshalb als Rückfall erhalten, und vor P5 wird der Stand neu
geprüft.

## 10. Offene Entscheidungen

1. **Wie lange bleibt der Schalter an?** Empfehlung: 8 Stunden in der ersten Fassung, einmal tippen und bestätigen
   genügt. „Bis ich ausschalte“ kommt mit der zweiten Fassung, wenn Agenten nicht mehr an den Schlüssel kommen. Wer es
   sofort will, nimmt in Kauf, dass jeder Agent mit Shell auf dem Server dauerhaft volle Kontrolle über das Telefon
   hat.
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
- [WIFI-MD] adb/docs/dev/adb_wifi.md · [DELAYED-ACK] adb/docs/dev/delayed_ack.md · [ADB-MAN] adb/docs/user/adb.1.md
- [WIFI-CPP] adb/daemon/adb_wifi.cpp · [MAIN-CPP] adb/daemon/main.cpp · [TRANSPORT] adb/transport.cpp · [ADB-H] adb/adb.h
- [EMU-CPP] adb/client/transport_emulator.cpp, in den Zweigen von Android 13 und 14 `client/transport_local.cpp`
- [DM16] fw16/services/core/java/com/android/server/adb/AdbDebuggingManager.java · [DM17] fw17/, gleiche Datei
- [SETTINGS] fw16/core/java/android/provider/Settings.java · [MANIFEST17] fw17/core/res/AndroidManifest.xml
- [SHELL] https://android.googlesource.com/platform/frameworks/base/+/refs/heads/main/packages/Shell/AndroidManifest.xml
- [RUN-AS] https://android.googlesource.com/platform/system/core/+/refs/heads/main/run-as/run-as.cpp
- [AGP-ISSUE] https://issuetracker.google.com/issues/295039976 (nur über die Suche gelesen) · [SHIZUKU] https://github.com/RikkaApps/Shizuku, `AdbMdns.kt` (nur als Vorbild)
- [WLAN0] https://kitsumed.github.io/blog/posts/android-may-soon-restrict-on-device-adb/ (keine offizielle Quelle)
