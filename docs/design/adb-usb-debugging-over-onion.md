# USB-Debugging in der App selbst nutzen, erreichbar über Onion?

> Status: Machbarkeitsprüfung, nichts gebaut, nichts am Telefon probiert · Stand: 2026-12-26 · Codebasis: `d89b3e19`

„Ungeprüft“ heißt: nicht belegt, zuerst am Telefon messen. **[neu]** kennzeichnet eine vorgeschlagene Regel, die es noch
nicht gibt. „adbd“ ist das Programm auf dem Telefon, das ADB-Befehle ausführt. „Weg A“ und P-Pakete stehen in
[adb-over-harw-vpn.md](adb-over-harw-vpn.md) („Kanal-Entwurf“), Freigaben und N-Pakete in
[phone-access-requests-and-tools.md](phone-access-requests-and-tools.md) („Anfrage-Entwurf“). Quellen: Abschnitt 9.

## 1. Kurze Antwort für die Eigentümerin

**Nur USB-Debugging einschalten und die App benutzt es selbst: Das geht nicht.** USB-Debugging öffnet nur einen Zugang
am Kabel. Eine App auf demselben Telefon kommt da nicht hin, und ein Telefon kann sich nicht selbst anstecken.

**Mit einem Zwischenschritt geht es wahrscheinlich.** Einmal nach jedem Neustart sagt der Server dem Telefon, dass ADB
zusätzlich an einem Netzwerk-Port lauschen soll. Das geht während einer Freigabe in einem vertrauten WLAN. Danach kann
die App diesen Port bis zum nächsten Neustart benutzen und über Onion weiterreichen.

**Was du gewinnst:** Testen unterwegs, nur mit mobilen Daten. Der schon geplante Weg A braucht dagegen ein WLAN. Weg A
heißt: Die App schaltet drahtloses Debugging selbst ein und reicht es über Onion weiter.

**Was es kostet:** Während einer Freigabe ist dieser Port in jedem Netz offen, in dem das Telefon ist. Fremde kommen
ohne deine Zustimmung nicht hinein, solange adbd keine Lücke hat. Sie können aber ein Fenster „USB-Debugging zulassen?“
auslösen. Ein falscher Tipp darauf gibt ihnen fast alles. Am Ende einer Freigabe schaltet die App ADB ab, dann ist der
Port zu. Schaltest du vor dem nächsten Neustart selbst Debugging ein, etwa fürs Kabel, ist er wieder offen. Stürzt die
App während einer Freigabe ab, bleibt er offen, bis sie wieder läuft und aufräumt.

**Empfehlung:** Weg A zuerst und unverändert bauen. Für unterwegs zuerst das Einfachste probieren: Das Testtelefon geht
in den Hotspot eines zweiten Telefons. Für Android ist das ein WLAN, zu bauen ist dafür nichts. Den Port nur ergänzen,
wenn dir das nicht reicht **und** die Messungen 6 bis 9 (Abschnitt 7) gut ausgehen. Zwei Telefone per Kabel verbinden
lassen wir weg.

## 2. Was USB-Debugging wirklich ist

### 2.1 Wo adbd lauscht

| Aussage | Beleg |
| --- | --- |
| Mit USB-Debugging spricht adbd über besondere Dateien des USB-Treibers (FunctionFS), nicht über einen Port | [MAIN], `adbd_main`: Endpunkt vorhanden, dann `usb_init()` |
| Einen TCP-Port öffnet adbd nur, wenn eine von drei Systemeigenschaften gesetzt ist oder der USB-Endpunkt ganz fehlt; dann ist es 5555 | [MAIN], `service.adb.listen_addrs`, `service.adb.tcp.port`, `persist.adb.tcp.port` |
| Drahtloses Debugging ist ein eigener, zusätzlicher Port nur mit TLS | [WIFI-MD] |
| Beide Schalter starten dasselbe adbd. Es endet erst, wenn beide aus sind | [SVC17], `startAdbd`, `stopAdbd` |

### 2.2 Kommt eine gewöhnliche App heran, wenn nur USB-Debugging an ist?

**Nein.** Drei Türen, alle zu:

- **USB-Dateien.** Die Zugriffsregeln von Android geben sie adbd [SEPOLICY, `adbd.te`]. Für Apps gibt es keine.
- **Netzwerk.** Es gibt in diesem Zustand keinen Port.
- **Steuer-Socket** `/dev/socket/adbd`. Er gehört `system`, Rechte 660 [ADBD-RC]. Apps haben diese Gruppe nicht.

Mit dem Zusatzrecht `WRITE_SECURE_SETTINGS` aus Weg A kann die App USB-Debugging zwar **einschalten**, bekommt damit
aber keine Verbindung.

### 2.3 Alter Handschlag und Kopplung mit TLS

| | Alt: USB und Port aus `adb tcpip` | Neu: drahtloses Debugging |
| --- | --- | --- |
| Beginn | Telefon schickt eine Zufallszahl, der Rechner unterschreibt sie mit seinem RSA-Schlüssel | `STLS`, dann TLS 1.3 mit Zertifikat |
| Unbekannter Schlüssel | Fenster „USB-Debugging zulassen?“ am Telefon | Abweisung; vorher mit Code koppeln |
| Danach | Klartext. Am Kabel in Ordnung, im Netz mitlesbar | verschlüsselt |
| Schlüsselliste | dieselbe: `/data/misc/adb/adb_keys` am Telefon [WIFI-MD] | dieselbe |
| Frist ohne Nutzung | sieben Tage, jede Verbindung am Kabel erneuert sie | sieben Tage, TLS im Netz erneuert sie nach dem Quelltext **nicht** [DM17] |

Belege: [PROTO], [ADB-CPP], [AUTH], [WIFI-MD], [ADB]. Zwei Folgen sind wichtig:

1. **Ein einmal gekoppelter Schlüssel gilt überall**, auch am Kabel und am Port aus `adb tcpip`, ohne neues Fenster. Die
   Frist gilt aber auch überall: Weg A und a) könnten nach einer Woche ausfallen, bei a) mitten unterwegs. Gegenmittel
   und Messung stehen im Kanal-Entwurf (4.1 und Abschnitt 9, Nummer 10).
2. **TLS geht vermutlich auch am alten Port.** adbd nimmt `STLS` laut Quelltext an jeder Netzverbindung an, nicht nur am
   Port für drahtloses Debugging [ADB-CPP, `handle_packet`; TRANSPORT, `DoTlsHandshake`]. Gewöhnliches `adb` nutzt das
   nicht, `harw-adb` könnte es verlangen. **Ungeprüft**, Messung 6. Über USB kann adbd kein TLS [USB-CPP].

## 3. Die Wege

### a) USB-Debugging und einmal `adb tcpip`

**Das ist Weg C aus dem Kanal-Entwurf (Abschnitt 3).** Dort ist er zurückgestellt, weil der Port offen und
unverschlüsselt ist. Neu ist hier: Er lässt sich über den Tunnel von Weg A auslösen, und vermutlich geht TLS. Offen
bleibt der Port trotzdem.

**So geht es.** Ein berechtigter Rechner schickt adbd den Dienst `tcpip:PORT`. adbd merkt sich den Port, beendet sich
und startet neu [SERVICES-CPP, RESTART, ROOT-MD]. Dabei reißen alle laufenden ADB-Verbindungen ab. Danach erreicht die
App adbd auf `127.0.0.1:PORT` wie bei Weg A.

**Kann die App das selbst auslösen? Fast.** Sie braucht dafür eine berechtigte ADB-Verbindung, und der Schlüssel dafür
liegt absichtlich nicht in der App, sondern beim Dienst `harw-phone`. Der Dienst kann den Befehl aber **durch den Tunnel
von Weg A** schicken. Kabel und Rechner sind dann nicht nötig, nur einmal je Neustart ein vertrautes WLAN und eine
laufende Freigabe. Danach geht es ohne WLAN weiter. Das ist der größte Gewinn dieser Prüfung.

| Frage | Antwort |
| --- | --- |
| Wer erreicht den Port? | Jeder im selben Netz: WLAN, VPN, dazu jede App auf dem Telefon mit Internet-Recht. adbd bindet an alle Adressen, IPv4 und IPv6 [SOCKET, INADDR]. Ob Fremde ihn im Mobilfunk erreichen, hängt am Anbieter: ungeprüft |
| Nur auf Loopback begrenzen? | adbd könnte es [SOCKET], aber `tcpip` nimmt immer alle Adressen [MAIN]. Die nötige Eigenschaft darf die ADB-Shell nach unserer Suche nicht setzen [SEPOLICY]. **Ohne Root also nicht** |
| Kann die App ihn schützen? | Eine Sperre für fremde Programme hat eine App nicht. Sie kann aber adbd außerhalb einer Freigabe ganz abschalten, dann ist der Port zu. Ob das Harw-VPN eingehende Verbindungen abhält: ungeprüft |
| Wie lange hält es? | Bis zum Neustart. `service.*`-Eigenschaften überleben ihn nicht |
| Findet man den Port leicht? | Ja. adbd meldet ihn im WLAN selbst als `_adb._tcp` [WIFI2]. Dabei sieht jeder im selben WLAN auch Seriennummer und Modell [MDNS]; bei Weg A ist das genauso. Und jede App auf dem Telefon darf die Nummer lesen [SEPOLICY, `app.te`]. Eine zufällige Nummer schützt darum kaum |

**Ohne WLAN einschalten.** In Android 17 bleibt `adb_wifi_enabled` ohne WLAN auf 1, und adbd läuft [DM17,
`MSG_ADBDWIFI_ENABLE`; SVC17]. Das hängt an einem Schalter im Quelltext. Der alte Port wäre dann offen, ohne dass
USB-Debugging an ist. Android 16 setzt den Wert ohne WLAN auf 0 zurück [DM16]; dort bliebe nur `adb_enabled` auf 1.
Heute gilt: Die App setzt `adb_enabled` nur auf 0. Eine Ausnahme wäre eine **[neu]** Regel und kommt nur, falls Messung
7 zeigt, dass es anders nicht geht.

**Lagen.** Nach Neustart: erst wieder ein vertrautes WLAN. Die App muss im normalen Bereich des Telefons laufen, nicht
in einem getrennten Profil: Android 17 sperrt Loopback zwischen Profilen [BC17]. Ohne WLAN und mit mobilen Daten: geht
nach dem Quelltext. Wechsel vom WLAN ins Mobilfunknetz: Ist drahtloses Debugging an, reißt die Verbindung ab, auch am
alten Port. adbd trennt dann alle TLS-Verbindungen im Netz [NETMON; WIFI-CPP, `disable_wifi_debugging`]; Android 16
schaltet drahtloses Debugging dabei ganz aus [DM16]. Eine laufende Installation bricht ab, der nächste Aufruf verbindet
neu. Gesperrtes Telefon: Verbinden mit bekanntem Schlüssel sollte gehen, ungeprüft.

**Risiken.** Fremde lösen das Fenster aus; ein Tipp gibt volle Shell-Rechte. Eine neue Lücke in adbd wäre aus jedem Netz
erreichbar; im Mai 2026 wurde eine kritische geschlossen [BULLETIN]. Darum **[neu]**: Sicherheitsstand mindestens
2026-05-01 und höchstens drei Monate alt, sonst kein Port. Gelingt TLS nicht (Messung 6), fällt der Weg ganz weg, denn
Google nennt den alten Port selbst unverschlüsselt und angreifbar [WIFI-MD].

**Eine andere App kann sich als adbd ausgeben.** Außerhalb einer Freigabe ist der Port frei, und jede App kennt die
Nummer. Besetzt eine App ihn zuerst, kommt adbd nicht heran und versucht es nur jede Sekunde neu [LISTEN]. Die Harw-App
spräche dann mit der falschen Stelle. TLS hilft nicht, weil adbd nach jedem Start einen neuen Schlüssel zeigt [AUTH].
Die fremde App bekäme gesendete App-Pakete und könnte Ergebnisse fälschen, aber keine Shell-Rechte. Weg A hat eine
ähnliche Lücke und bricht bei mehreren Treffern ab (Kanal-Entwurf, 5). Hier hilft nur die schwächere Prüfung in
Abschnitt 5, Punkt 6.

### b) Ein Telefon als USB-Host für das andere

**So geht es.** Gerät 1 mit der Harw-App steckt per USB-C am Testtelefon. Android gibt Apps den Zugang zu
angeschlossenen USB-Geräten [USB-HOST]. Die App öffnet die ADB-Schnittstelle (Klasse 255, Unterklasse 66, Protokoll 1)
und reicht die Pakete über Onion weiter. In AOSP ist diese Schnittstelle für Apps nicht gesperrt [USB-HOSTMGR].

- **Erlaubnisse.** An Gerät 1 fragt Android einmal je Anstecken nach dem Zugriff. Am Testtelefon erscheint beim ersten
  Mal „USB-Debugging zulassen?“, dafür muss es entsperrt sein. USB-Debugging bleibt dort an.
- **Wer ist Host?** Ungeprüft: Zwei gleiche USB-C-Geräte handeln es aus, und Samsung bietet dafür „USB wird gesteuert
  von“. Dazu fanden wir nur Nutzerberichte, die sich widersprechen. Eine App darf die Rolle nicht setzen, das Recht
  `MANAGE_USB` haben nur Systemprogramme [MANIFEST17].
- **Strom.** Der Host versorgt den Bus [USB-HOST]. Gerät 1 leert sich also und lädt das Testtelefon. Ein Hub mit eigenem
  Netzteil könnte helfen, ungeprüft.
- **Samsung.** Nach einer Stunde Sperre blockiert das Telefon neue USB-Datenverbindungen bis zum Entsperren, ab Werk an;
  Laden geht weiter. Zubehör, das noch nie angesteckt war, blockiert es schon direkt nach dem Sperren [SAMSUNG-USB].
  Samsung nennt dafür Maus, Audio und Tastatur; ob Gerät 1 ein Telefon auch so behandelt, ist ungeprüft. „Auto Blocker“
  verhindert Befehle über das Kabel [SAMSUNG-AB]. Laut Nutzerberichten im Samsung-Entwicklerforum graut er USB-Debugging
  sogar aus [SAMSUNG-FORUM].
- **Schutz.** Über USB gibt es kein TLS. Der Gateway sähe alles im Klartext und könnte Befehle einschleusen. Nötig wäre
  eine eigene Verschlüsselung zwischen `harw-phone` und Gerät 1. Der ADB-Schlüssel bliebe beim Dienst. Freigeben müsste
  man weiter am **Testtelefon**; dessen Harw-App beendet, indem sie USB-Debugging ausschaltet.
- **Lagen.** WLAN: nicht nötig, Gerät 1 braucht nur Internet. Nach Neustart: Testtelefon einmal entsperren, eventuell
  neu anstecken.
- **Freie Vorbilder, nur Ideen, kein Code:** Tango/`ya-webadb` (MIT) spricht ADB über WebUSB, auch in Chrome für Android
  [TANGO]. `termux-adb` (MIT) macht genau Telefon an Telefon ohne Root [TERMUX-ADB]. Pflege ungeprüft.

**Ergebnis:** machbar, aber viel Aufwand. Weglassen.

### c) Die App steuert ihr eigenes Telefon über USB

**Geht nicht.** Der eine USB-C-Anschluss ist entweder Host oder Gerät. Ist das Telefon Host, kann sich adbd auf üblichen
Kerneln nicht an USB hängen [USB-CPP, `sys.usb.adb.disabled`]. Die USB-Schnittstelle für Apps zeigt nur **angesteckte**
Geräte, nicht das eigene. Ein Kabel zurück zu sich selbst hilft nicht, es gibt nur den einen Anschluss.

### d) Rechner am Kabel, der heutige Weg

`mobile/scripts/phone-adb` und `mobile/scripts/usb-test` benutzen gewöhnliches `adb` am Kabel. Das ist erprobt, braucht
kein WLAN und öffnet selbst keinen Port. Nach einem Neustart sperrt Samsung die USB-Daten, bis das Telefon einmal
entsperrt ist [SAMSUNG-USB]. Der Schlüssel gilt weiter, ab Werk bis zu sieben Tage ohne Nutzung (2.3). Nachteile:
Rechner und Kabel vor Ort, und die Freigaben aus dem Anfrage-Entwurf greifen hier nicht. Die Samsung-Sperren aus b)
gelten auch hier. Bleibt als Rückfall für dich, nicht für Agenten.

**Achtung, falls a) gebaut wird:** War das Telefon seit dem letzten Neustart für unterwegs vorbereitet, öffnet
USB-Debugging am Kabel auch den Port wieder, ohne Freigabe. Darum vorher neu starten.

### e) Weg A

Die App schaltet drahtloses Debugging selbst und verbindet sich mit adbd auf `127.0.0.1`. USB-Debugging braucht es dafür
nicht: Jeder der beiden Schalter startet adbd [SVC17]; am Telefon ist es noch zu messen (Kanal-Entwurf, Messung 3). Das
WLAN muss vertraut sein. Nach einem Neustart geht es ohne Kabel und ohne neue Kopplung weiter.

**Ergänzung ohne Bauen: Hotspot.** Android verlangt ein WLAN mit Internet, nicht ein bestimmtes [NETMON]. Das
Testtelefon kann also dem Hotspot eines zweiten Telefons beitreten und dort einmal „immer erlauben“ bekommen. Der eigene
Hotspot des Testtelefons zählt nicht. Ob Android später wieder fragt, steht im Quelltext:

- **Android 17:** nicht, solange der Name des Hotspots gleich bleibt [KEYSTORE17, `isTrustedNetwork`].
- **Android 16:** immer dann, wenn sich die Senderkennung (BSSID) ändert [DM16]. Ob sie das bei jedem Start des Hotspots
  tut, ist ungeprüft.

Messung 5 prüft beides auf dem echten Telefon. Kehrseite in Android 17: Auch ein fremdes WLAN mit demselben Namen gilt
als vertraut. Der Hotspot braucht darum einen unverwechselbaren Namen. Das gilt für Weg A in jedem WLAN.

## 4. Vergleich

| | a) Port nach `tcpip` | b) Telefon als Host | c) eigenes USB | d) Rechner am Kabel | e) Weg A |
| --- | --- | --- | --- | --- | --- |
| Ohne WLAN | ja, bis Neustart | ja | – | ja | nein; mit Hotspot ja |
| Nach Neustart ohne Kabel | erst einmal WLAN nötig | nein | – | nein | ja, im WLAN |
| Offene Ports im Netz | ja, während der Freigabe in jedem Netz | nein | – | nein | ja, während der Freigabe im WLAN, nur TLS |
| Kabel | nein | ja | – | ja | nein |
| Handgriffe | je Neustart eine Bestätigung im WLAN, dazu je Anfrage eine Freigabe | anstecken, entsperren, zwei Fragen | – | anstecken, entsperren | je Anfrage eine Freigabe |
| Bauaufwand | klein bis mittel, auf Weg A | hoch | – | keiner | mittel, schon geplant |
| Risiko | mittel: Fenster für Fremde, falsches adbd | mittel: eigene Verschlüsselung nötig | – | gering, aber ohne Freigaben | am kleinsten |
| Belegt? | Quelltext ja, TLS und Samsung ungeprüft | Android-Teil ja, Samsung ungeprüft | belegt: geht nicht | Skripte vorhanden, in Gebrauch | Quelltext ja, Messungen offen |

## 5. Schutz

Shell-Rechte sind mächtig: Apps ersetzen, Bildschirm lesen, tippen, Rechte vergeben. Darum gelten **alle bestehenden
Regeln** auch hier: nur auf Anfrage, Freigabe am Telefon mit starkem Fingerabdruck, gewählte Dauer, dauerhafte Meldung
mit Stopp, Schlüssel nur beim Dienst, benannte Handlungen statt voller Shell für Agenten. Eine Onion-Adresse gibt nie
ein Recht. Sie ist nur ein Weg, auf dem sich beide Seiten trotzdem ausweisen.

**Neu für a):**

1. **[neu] „Unterwegs vorbereiten“** ist eine eigene Handlung der Eigentümerin in der App, mit starkem Fingerabdruck.
   Kein Agent kann sie anfragen. **Es gibt sie nur während einer laufenden Freigabe**, im vertrauten WLAN. So bleibt es
   bei „nur auf Anfrage“, und kein Kanal entsteht ohne Freigabe. Preis: Nach einem Neustart muss zu Hause erst eine
   Anfrage da sein. Ohne diesen Preis ginge es nur mit einer Ausnahme (Frage 2).
2. **[neu] Die App wählt die Portnummer** und merkt sie sich mit dem Bootzähler. Der Server nennt weiter nie ein Ziel.
   Anders als bei Weg A kommt der Port hier nicht aus der Abfrage bei Android.
3. **[neu] Nur TLS.** `harw-adb` schickt `CNXN`, liest die alte Zufallszahl (`AUTH`), beantwortet sie nie, sondern
   schickt `STLS` und beginnt TLS. Die App lässt vor TLS nur genau diese drei Nachrichten durch, danach nur TLS-Daten.
   Sonst trennt sie. So entsteht über unseren Weg kein Klartext-Zugang und nie ein Android-Fenster.
4. **[neu] Warnung.** Freigabeseite und Meldung sagen: „Fragt Android ‚USB-Debugging zulassen?‘, tippe auf Abbrechen.
   Harw löst diese Frage nicht aus.“
5. **[neu] Weg A geht vor.** Gibt es ein vertrautes WLAN, benutzt die App dessen TLS-Port. Der alte Port ist während der
   Freigabe trotzdem offen, bis er zurückgesetzt ist oder das Telefon neu startet.
6. **[neu] Port vorher prüfen.** Bevor die App Debugging einschaltet oder vorbereitet, verbindet sie sich probeweise mit
   `127.0.0.1:PORT`. Antwortet dort schon etwas, bricht sie mit dem festen Grund „Port belegt“ ab, auch wenn es ein von
   Hand gestartetes adbd ist. Ganz schließt das die Lücke aus 3a nicht: Eine App kann noch in der Sekunde danach
   zugreifen.

**Ablauf beim Vorbereiten:** Freigabe läuft, kein Auftrag ist unterwegs → Port wählen und prüfen (6) → Unterschrift →
der Dienst schickt `tcpip:PORT` durch den Tunnel von Weg A → adbd startet neu und lauscht **ab jetzt in allen Netzen** →
die App verbindet neu über `127.0.0.1:PORT`, der Dienst prüft TLS. Scheitert das, beendet die App die Freigabe, schaltet
beide Schalter aus, und die Karte rät zum Neustart. Danach läuft die Freigabe normal weiter und endet wie unten.

**Was dafür an bestehenden Regeln neu wäre und Zustimmung braucht:** Der Anfrage-Entwurf (3.1) gibt dem Dienst keinen
Befehl für `adb tcpip`. Er bekäme genau zwei feste, `tcpip:` und `usb:`, nur nach dieser Unterschrift. Für Agenten
bleibt es verboten. Im Kanal-Entwurf ändern sich nur für diesen einen Port die Schritte 4 und 7 aus 4.2 und die Zeile
„Nur adbd“ aus Abschnitt 5.

**Ende einer Freigabe.** Wie bei Weg A: Kanal schließen, beide Debugging-Schalter aus, adbd endet, der Port ist zu.
**[neu]** Danach versucht die App selbst eine Verbindung zu `127.0.0.1:PORT`. Klappt sie noch, sagt die Meldung „Am
ADB-Port antwortet noch etwas. Telefon neu starten.“ Ob das adbd ist oder eine andere App, kann sie nicht sagen.

**Was offen bleibt:**

- Die Portnummer ist bis zum Neustart gesetzt. Schaltet jemand von Hand ein Debugging ein, ist der Port wieder offen,
  auch ohne Freigabe. Die App darf die Eigenschaft lesen [SEPOLICY, `app.te`] und zeigt „Unterwegs ist vorbereitet“ mit
  „Telefon neu starten“, während einer Freigabe auch mit „Zurücksetzen“ (`usb:` über den Tunnel).
- **App weg.** Stürzt die App während einer Freigabe ab oder wird sie beendet, bleibt Debugging zunächst an und der Port
  in jedem Netz offen. Aufgeräumt wird wie im Kanal-Entwurf (4.3), nach erzwungenem Beenden also erst beim nächsten
  Öffnen der App. Bei Weg A trifft das nur vertraute WLANs, hier jedes Netz.
- Eine andere App kann sich als adbd ausgeben (3a). Punkt 6 macht das schwerer, verhindert es aber nicht.
- Wer in dieser Zeit das Android-Fenster bestätigt bekam, bleibt berechtigt, wenn dabei „immer zulassen“ angehakt war,
  sonst nur für diese Verbindung [DM17, `MESSAGE_ADB_ALLOW`]. Abhilfe: „USB-Debugging-Autorisierungen aufheben“ und den
  Dienst neu koppeln.
- Installierte Apps und vergebene Rechte macht kein Stopp rückgängig, wie bei Weg A.

## 6. Empfehlung und Arbeitspakete

- **Bauen:** Weg A wie geplant. **Zuerst messen:** Hotspot (5), dann der Port (6 bis 9).
- **Später und nur auf Wunsch:** a) als Zusatz zu Weg A. Nicht in die erste Fassung.
- **Behalten:** d) als Rückfall von Hand. **Weglassen:** b) und c).
- **Abbruch von a):** Scheitert eine der Messungen 6 bis 9 auf einem Telefon, gibt es a) auf diesem Telefon nicht. Ganz
  entfällt a), wenn Google adbd auf WLAN beschränkt. Darüber wurde im Juli 2026 laut einem Bericht gesprochen [WLAN0].
  Im Quelltext bis `android17-qpr2-release` haben wir das nicht gefunden. Vor U1 neu prüfen.

Die Pakete U1 bis U5 beginnen erst nach U0 und deinem Ja zum Port (Fragen 1 bis 3). `mobile/` gehört der parallelen
Sitzung.

| Paket | Inhalt und Dateien | Braucht |
| --- | --- | --- |
| U0 | Messungen aus Abschnitt 7 mit der Wegwerf-App und der rustls-Probe aus P0. Ergebnis hier eintragen | P0 |
| U1 | `harw-adb`: in `src/tls.rs` die Wahl „TLS wird angeboten“ oder „TLS wird verlangt“; in `src/error.rs` der Code `TLS_REFUSED`. Nachgebautes adbd in `harw-adb/tests/adbd/` bekommt den alten Port mit `AUTH` und `STLS` | N2, U0 |
| U2 | Dienst: neu `harw-adb/src/tcp_port.rs` mit genau `set_port` und `reset_port`; Ablauf in `harw-phone/src/jobs.rs`, Regel in `harw-phone/src/grant.rs`: nur in laufender Freigabe und ohne laufenden Auftrag. Codes `ROAMING_NOT_APPROVED`, `PORT_OUT_OF_RANGE`. Abriss nach `tcpip:` ist hier Erfolg, erst die neue Verbindung bestätigt ihn | U1, U3, N4, N5 |
| U3 | Vertrag: in `harw-protocol/src/phone_access.rs` die unterschriebene Handlung „Unterwegs vorbereiten“ mit Kennung der Freigabe, Port und Bootzähler, in `phone_service.rs` die Nachrichten „vorbereitet“ und „zurückgesetzt“ | N1 |
| U4 | Telefon-Kern: in `mobile/rust/src/core/phone_adb.rs` der Filter aus 5, Punkt 3, als eigener Teil ohne Ein- und Ausgabe. Er ändert die Schritte 4 und 7 im Kanal-Entwurf (4.2) nur für diesen einen Port. Neuer Grund „Port belegt“ | P5, U1 |
| U5 | Android: in `PhoneAdbControl.kt` Port wählen, vorher prüfen, merken, Eigenschaft lesen, Ende prüfen; Karte „Unterwegs“ auf der Seite aus P6; Unterschrift über N11; Texte | P6, N11, U3, U4 |
| U6 | Ablauftests in `mobile/PHONE-TEST.md` und `harw-phone/tests/` | U1–U5 |

| Paket | Funktionstest | Gegenprobe |
| --- | --- | --- |
| U1 | Altes adbd mit TLS: Verbindung steht, harmloser Befehl läuft | adbd ohne `STLS` nach `AUTH`: `TLS_REFUSED`, und die Aufzeichnung enthält keine `AUTH`-Antwort von uns. Ohne den Schalter „verlangt“ schlägt der Test fehl |
| U2 | Unterschriebene Vorbereitung setzt den Port, neue Verbindung gelingt; Zurücksetzen schließt ihn | Dieselbe Bitte von einem Agenten, ohne laufende Freigabe, mit alter Unterschrift oder Port außerhalb der Grenzen: feste Fehler, kein Byte an adbd |
| U3 | Hin- und Rückwandlung ist byte-gleich | Ein verändertes Byte, anderer Bootzähler oder zusätzliches Feld wird abgelehnt |
| U4 | Echter Ablauf `CNXN`, `AUTH`, `STLS`, TLS geht durch, auch in Ein-Byte-Stücken | `AUTH` vom Server, `OPEN` vor TLS oder Klartext danach: sofort getrennt |
| U5 | Ohne WLAN: freigeben, installieren, Stopp; danach ist der Port zu | Neustart: Karte sagt „nicht vorbereitet“, kein Verbindungsversuch. Port absichtlich offen gelassen: Warnung erscheint. Nach der Freigabe, in der vorbereitet wurde, ist der Port zu. Eine zweite App besetzt den Port: „Port belegt“, kein ADB-Kanal |
| U6 | Ganzer Ablauf über Onion mit mobilen Daten, mit und ohne Harw-VPN. WLAN verlassen: fester Fehler, der nächste Aufruf verbindet neu | Zweites Gerät im selben Netz: außerhalb der Freigabe keine Antwort am Port |

## 7. Messliste, auf jedem Testtelefon einzeln

**Nichts davon ist ausgeführt.** Ein gutes Ergebnis auf einem Telefon belegt nichts für ein anderes: Android 16 und 17
verhalten sich verschieden, und in 17 hängt es zusätzlich am Schalter `allowAdbWifiReconnect` im Quelltext [DM17].
Ergebnisse darum je Telefon mit Android-Fassung und Sicherheitsstand eintragen, ohne Modell und Kennung.

Mit der Eigentümerin am entsperrten Telefon, Rechner am Kabel. `ADB` steht für `adb -s KENNUNG`, `PORT` für eine
zufällige fünfstellige Zahl. Ausgaben mit Kennungen nicht ins Repository. Wer gerade über WLAN oder VPN mit dem Telefon
arbeitet, verliert ab Nummer 5 die Verbindung: vorher absprechen.

**Zuerst nur lesen**

1. **Ausgangslage.** `ADB shell getprop ro.build.version.release`, dasselbe mit `ro.build.version.security_patch`,
   `service.adb.tcp.port` und `persist.adb.tcp.port`; dann `ADB shell settings get global adb_enabled` und
   `… adb_wifi_enabled`. *Erwartet:* Sicherheitsstand ab 2026-05-01, Ports leer oder 0. *Zurück:* nichts geändert. Werte
   aufschreiben. **Steht dort ein Port über 0, ist er schon offen:** anhalten und klären, wer ihn braucht.
2. **Was lauscht?** `ADB shell ss -ltn`. *Erwartet:* mit reinem USB-Debugging kein Port von adbd. *Zurück:* nichts.
3. **Darf eine App die Eigenschaft lesen?** Wegwerf-App ruft `getprop service.adb.tcp.port` auf. *Erwartet:* gleicher
   Wert wie in 1. *Zurück:* App löschen, sobald alles gemessen ist.
4. **Samsung-Schalter ansehen.** Einstellungen, Sicherheit: „Auto Blocker“ und „USB-Verbindungen blockieren, solange
   gesperrt“. *Erwartet:* Auto Blocker aus, weil USB-Debugging geht. *Zurück:* nur ansehen, nichts umstellen.

**Dann mit Abriss oder Neustart von adbd**

5. **Hotspot.** Testtelefon in den Hotspot eines zweiten Telefons, drahtloses Debugging am Telefon einschalten, einmal
   „immer erlauben“. Hotspot aus und an, am nächsten Tag wiederholen: `ADB shell settings get global adb_wifi_enabled`.
   *Erwartet:* Android 17: 1 und keine neue Frage. Android 16: neue Frage, falls die Senderkennung wechselt. *Zurück:*
   drahtloses Debugging wie in 1, Hotspot-Netz am Telefon löschen.
6. **TLS am alten Port.** Voraussetzung: Der Schlüssel der Probe ist schon berechtigt. Flugmodus an, damit kein Netz den
   Port sieht. `ADB tcpip PORT`, kurz warten, `ADB forward tcp:PORT tcp:PORT`, dann die rustls-Probe gegen
   `127.0.0.1:PORT` am Rechner: `CNXN`, `AUTH` empfangen, `STLS`, TLS 1.3, `CNXN`, harmloser Befehl. *Erwartet:* gelingt
   ohne Fenster am Telefon. *Gegenprobe:* unberechtigter Schlüssel wird abgewiesen, auch ohne Fenster. *Zurück:*
   `ADB forward --remove tcp:PORT`, `ADB usb`, dann `ADB shell getprop service.adb.tcp.port`: 0; Flugmodus aus. War in 1
   ein Port gesetzt: `ADB tcpip ALTER_PORT`.
7. **Einschalten ohne WLAN.** `ADB tcpip PORT`, Kabel ab, WLAN aus, mobile Daten an. Wegwerf-App setzt beide Schalter
   auf 0 und prüft `127.0.0.1:PORT`: zu. Dann nur `adb_wifi_enabled` auf 1: offen? Wenn nicht: zurück auf 0,
   `adb_enabled` auf 1. Jeweils auch gesperrt und mit Harw-VPN. Das Recht dafür gibt einmal vorher
   `ADB shell pm grant WEGWERF_APP android.permission.WRITE_SECURE_SETTINGS`; es endet mit dem Löschen der App.
   *Erwartet:* Android 17 schon beim ersten Versuch, Android 16 erst beim zweiten. Danach der Abriss: Kabel an, WLAN und
   drahtloses Debugging an, TLS-Verbindung wie in 6 offen halten, WLAN aus. *Erwartet:* Sie reißt ab, neu verbinden
   geht. *Zurück:* Telefon neu starten, Schalter auf die Werte aus 1.
8. **Ende und Neustart.** Aus Lage 7 beide Schalter auf 0. *Erwartet:* Port zu. Einen Schalter von Hand an: Port wieder
   offen. Neustart: `ADB shell getprop service.adb.tcp.port` leer. *Zurück:* wie 7.
9. **Wer kommt von außen heran?** Nur im eigenen Netz und vom eigenen Rechner. `ADB tcpip PORT`, im WLAN dann
   `nc -vz ADRESSE PORT`; danach mit VPN und „Ohne VPN blockieren“; danach an der eigenen mobilen IPv6-Adresse.
   *Erwartet:* WLAN offen, Mobilfunk zu; VPN unbekannt. Mit einem unbekannten Schlüssel `adb connect ADRESSE:PORT`:
   Erscheint das Fenster auch bei gesperrtem Telefon? **Abbrechen tippen.** *Zurück:* `adb disconnect ADRESSE:PORT`,
   `ADB usb`, Adresse nicht notieren.

**Nur falls b) doch gewünscht ist:** Telefone mit USB-C verbinden und am Testtelefon „USB wird gesteuert von“ ablesen:
Wer ist Host, wer lädt? Nach mehr als einer Stunde Sperre neu anstecken. *Erwartet:* nur Laden. *Zurück:* Kabel ab,
Autorisierung des anderen Telefons aufheben.

## 8. Fragen an die Eigentümerin

Die Fragen 1 bis 3 ergänzen **Entscheidung 3** im Anfrage-Entwurf (Abschnitt 11: „Soll es auch unterwegs ohne WLAN
gehen?“, Empfehlung nein). Für die erste Fassung bleibt es beim Nein. Neu sind der Hotspot und vermutlich TLS am alten
Port. Deine Antwort hier gilt für beide Dokumente.

1. **Willst du unterwegs ohne WLAN testen, und reicht dafür der Hotspot eines zweiten Telefons?** Empfehlung: erst den
   Hotspot probieren. Den offenen Port nur bauen, wenn das im Alltag stört.
2. **Falls wir den Port bauen: Soll das Vorbereiten nur während einer laufenden Freigabe gehen?** Empfehlung: ja, so
   bleibt deine Regel „nur auf Anfrage“ ganz. Die Alternative wäre eine Ausnahme: Du könntest jederzeit selbst
   vorbereiten, und die App öffnete dafür ohne Anfrage kurz einen Kanal nur für `tcpip:` und `usb:`.
3. **Falls wir den Port bauen: Ist es in Ordnung, dass er während einer Freigabe in jedem Netz offen ist?** Empfehlung:
   ja, aber nur mit TLS, aktuellem Sicherheitsstand und Abschalten nach jeder Freigabe.
4. **Dürfen wir „ein Telefon am Kabel steuert das andere“ streichen?** Empfehlung: ja. Ein Rechner am Kabel reicht.

**Vorschlag für die älteren Entwürfe, noch nicht geändert:** Im Kanal-Entwurf bei Weg C (Abschnitt 3) und im
Anfrage-Entwurf bei Entscheidung 3 je ein Satz: „Neuer Stand zu Hotspot, TLS und Ablauf:
adb-usb-debugging-over-onion.md, 3a, 3e und 8.“ Wird a) gebaut, kommt im Anfrage-Entwurf 3.1 die Ausnahme für `tcpip:`
und `usb:` dazu.

## 9. Quellen

Gelesen am 2026-12-26. „adb/“ steht für
`https://android.googlesource.com/platform/packages/modules/adb/+/refs/heads/android17-release/`, „fw17/“ und „fw16/“
für `https://android.googlesource.com/platform/frameworks/base/+/refs/heads/android17-release/` und
`…/android16-release/`. Die für a) wichtigen adb-Dateien haben wir auch in `android17-qpr2-release` verglichen: gleiches
Verhalten. Was Samsung ändert, sieht man dort nicht.

- [MAIN] adb/daemon/main.cpp · [SERVICES-CPP] adb/daemon/services.cpp · [RESTART] adb/daemon/restart_service.cpp
- [WIFI-CPP] adb/daemon/adb_wifi.cpp · [MDNS] adb/daemon/mdns.cpp · [LISTEN] adb/daemon/transport_socket_server.cpp
- [AUTH] adb/daemon/auth.cpp · [ADB-CPP] adb/adb.cpp · [TRANSPORT] adb/transport.cpp · [SOCKET] adb/socket_spec.cpp
- [USB-CPP] adb/daemon/usb.cpp · [ADBD-RC] adb/apex/adbd.rc · [PROTO] adb/docs/dev/protocol.md
- [ROOT-MD] adb/docs/dev/root.md · [WIFI-MD] adb/docs/dev/adb_wifi.md · [WIFI2] adb_wifi_2.md, Zweig `android17-qpr2-release`
- [INADDR]
  https://android.googlesource.com/platform/system/core/+/refs/heads/android17-release/libcutils/socket_inaddr_any_server_unix.cpp
- [SEPOLICY] https://android.googlesource.com/platform/system/sepolicy/+/refs/heads/android17-release/private/ mit
  `adbd.te`, `app.te`, `property.te`, `property_contexts`
- [SVC17] fw17/services/core/java/com/android/server/adb/AdbService.java · [DM17], [DM16] daneben
  `AdbDebuggingManager.java` in fw17/ und fw16/ · [NETMON] daneben `AdbWifiNetworkMonitor.java` und [KEYSTORE17]
  `AdbKeyStore.java`, beide in fw17/
- [USB-HOSTMGR] fw17/services/usb/java/com/android/server/usb/UsbHostManager.java · [MANIFEST17]
  fw17/core/res/AndroidManifest.xml
- [BC17] https://developer.android.com/about/versions/17/behavior-changes-all
- [ADB] https://developer.android.com/tools/adb · [USB-HOST] https://developer.android.com/develop/connectivity/usb/host
- [BULLETIN] https://source.android.com/docs/security/bulletin/2026/2026-05-01 (CVE-2026-0073)
- [SAMSUNG-USB] https://www.samsung.com/us/support/troubleshoot/TSG10013048/ · [SAMSUNG-AB]
  https://www.samsung.com/uk/support/mobile-devices/protect-your-galaxy-device-with-the-new-auto-blocker-feature/
- [SAMSUNG-FORUM] https://forum.developer.samsung.com/t/s24-ultra-developer-option-usb-debugging-greyed-out/29526
  (Nutzerberichte, nur über die Suche gelesen)
- [TANGO] https://github.com/yume-chan/ya-webadb · [TERMUX-ADB] https://github.com/nohajc/termux-adb
- [WLAN0] https://kitsumed.github.io/blog/posts/android-may-soon-restrict-on-device-adb/ (keine offizielle Quelle)
