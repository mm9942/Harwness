# Eigene Adresse für das Handy: Vergleich, Zielbild und Arbeitspakete

> Status: Entwurf, nichts Neues davon ist gebaut · Stand: 2026-12-26 · Codebasis: `fab72b5b`, Begriffe abgeglichen mit `75cf25d7`

„Eigene Adresse“ heißt hier: eine eigene Onion-Adresse des Handys im Tor-Netz. „Hub“ ist der Server mit Gateway und
Geräteliste. **[neu]** markiert neue Fachregeln und Zahlen. Sie sind Vorschläge und brauchen vor dem Bauen Zustimmung.
Bestehende Regeln ändert dieser Entwurf nicht. „Ungemessen“ heißt: Es gibt keinen Messwert. „Ungeprüft“ heißt: nicht belegt.
**Begriffe:** „Stufe“ ist das vorhandene `PermissionTier` eines Geräts (`observer` bis `owner`, im Befehl `DeviceTier`).
„Fleet-Rolle“ ist `Worker` oder `HubCandidate`. „Aufgabe“ ist nur eine Auswahl am Gerät: keine Stufe, keine Fleet-Rolle, kein
Recht. Für Kennungen gilt Abschnitt 3 von `docs/planning/65-cloud-sessions/CLOUD-HOME-HUB-PROFILES-V2.md`, kurz „Hub-Profile“.
Quellen stehen in Abschnitt 10. Kürzel für lange Pfade: `K/` = `mobile/android/app/src/main/kotlin/dev/harw/mobile/`, `R/` =
`mobile/rust/src/`.

## 1. Kurz für die Eigentümerin

**Was es schon gibt.** Dein Handy ruft den Server über dessen Onion-Adresse an. Dafür braucht das Handy keine eigene Adresse.
Ist die Verbindung da, gehen Nachrichten in beide Richtungen. Eine eigene Adresse am Handy gibt es heute nur für einen
Sonderfall: wenn das Handy selbst Hub werden soll.

**Was besser ist.** Für dich und deinen Server ist „nur anrufen“ die bessere Wahl. Eine eigene Adresse macht diese Verbindung
nicht schneller und nicht stabiler. Sie kostet zusätzlich Akku. Und sie weckt ein schlafendes Handy nicht auf.

**Wann eine eigene Adresse hilft.** Wenn ein anderes deiner Geräte das Handy erreichen soll, während der Server aus ist. Oder
wenn das Handy selbst Hub werden soll. Für den ersten Fall fehlt noch die Aufgabe selbst: Nachrichten von Gerät zu Gerät gibt
es heute nicht. Bis sie gebaut sind, zeigt die App den Schalter nicht.

**Was sich ändert.**
1. Zuerst wird die Verbindung zum Server zuverlässiger. Heute gibt die App nach einem Abriss im Hintergrund auf,
   nach einem Neustart des Handys sogar schon nach drei Anläufen.
2. Danach bekommt die App einen Schalter „Eigene Adresse“. **Ab Werk ist er aus.** Wer ihn nie anfasst, merkt nichts davon.
3. Der Hub zeigt für jedes Gerät, wofür es da ist, was es darf und ob es gerade erreichbar ist.

**Was du einstellen kannst.**

| Einstellung | Auswahl | Ab Werk |
| --- | --- | --- |
| Eigene Adresse | aus · nur bei offener App · zeitweise · dauerhaft | aus |
| Wofür ist dieses Gerät da? | Server bedienen (immer), dazu auf Wunsch weitere Aufgaben (Abschnitt 6) | Server bedienen |
| Wer darf anrufen? | einzelne eigene Geräte | niemand |

**Was du wissen solltest.** Eine Adresse gibt nie Rechte. Wer sie kennt, kommt ohne passenden Schlüssel und Freigabe nicht
hinein. Er kann aber merken, ob das Handy gerade online ist. Deshalb zeigt der Hub sie nur Geräten, die anrufen dürfen.

## 2. Bestandsaufnahme

Gelesen im Quelltext. Für diesen Entwurf wurde nichts gebaut und kein Test ausgeführt. „Test vorhanden“ heißt: Der Test steht
im Repository.

### 2.1 Vom Handy zum Server

| Teil | Fundstelle | Stand |
| --- | --- | --- |
| Weg wählen: Onion, direkt oder automatisch. „Nur Onion“ fällt nie still auf direkt zurück | `R/core/route.rs:46-70` | gebaut |
| Fristen: Tor-Start 120 s, Anwahl 120 s, Schlüsselprüfung 30 s, Begrüßung 60 s | `R/core/route.rs:35-40` | gebaut |
| Nach einem Abriss höchstens 8 Versuche, beim ersten Verbinden 2 zusätzliche, und die nur über Onion | `R/core.rs:115-117`, `3338-3355` | gebaut, Test vorhanden (`R/core.rs:7083`) |
| Wartezeit 250 ms, verdoppelt bis 30 s, 20 % Streuung | `harw-session-remote/src/reconnect.rs:25-33` | gebaut |
| Tote Verbindung erkennen: alle 10 s prüfen, nach 60 s Stille gilt sie als tot | `R/core.rs:95-98`, `3445-3475` | gebaut |
| Netz wieder da: Wartezeit abbrechen oder nach Fehler neu starten | `R/core.rs:256-268`, `816-842` | gebaut, Tests vorhanden (`R/core.rs:7015-7080`) |
| Dienst im Vordergrund mit Meldung | `K/HarwConnectionService.kt:271-278` | gebaut |
| Wiederkommen nach Neustart des Handys und nach Update der App | `K/ConnectionBootReceiver.kt:13-36` | gebaut |
| Bei offener App nach einem Fehler alle 20 s neu versuchen | `K/MainActivity.kt:1369-1383` | gebaut |
| Alle 30 Minuten nachsehen, wenn keine Verbindung steht, nur für bestimmte Hinweise | `K/AccessRequestCheckJob.kt:26-30`, `73-84` | gebaut |
| Weckhinweis über Google (`dod_wake`). Zeigt nur eine Meldung und darf keine Verbindung starten | `K/HarwPush.kt:22-31`, `K/DodWakeDelivery.kt:35-36`, `62-100` | gebaut, ab Werk aus (`mobile/dod-relay/README.md`) |
| Abnahme am echten Handy: 10 Kaltstarts und 5 Netzwechsel | `docs/planning/101-onion-edge-adapter/ANDROID-TOR-GATEWAY-RECOVERY.md`, Phase D | **nur geplant**, kein Beleg gefunden |

**Der Server erreicht das Handy schon heute**, solange die Verbindung steht. Beispiel: Bei der Ferndiagnose holt sich das
Handy Aufträge über seine eigene Verbindung ab (`R/core/endpoint.rs`, `harw-node-listener/src/endpoint.rs:1-4`).

### 2.2 Das Handy als Hub-Kandidat

| Teil | Fundstelle | Stand |
| --- | --- | --- |
| Im App-Paket enthalten: `android-vpn`, `fleet-hub-publisher` | `mobile/scripts/build-native:20`, `mobile/rust/Cargo.toml:34` | gebaut |
| Dienst binden und starten | `R/fleet_hub_publisher.rs:62-138` | gebaut |
| Eigene Onion-Adresse anlegen, merken und wiederfinden | `R/fleet_hub_publisher/local_identity.rs:95-201` | gebaut, Tests vorhanden |
| Eigene Schlüssel der Fleet-Rolle, getrennt vom Geräteschlüssel | `R/fleet_hub_custody.rs:171-215`, `K/PlatformKeystore.kt:68-142` | gebaut, Tests vorhanden |
| Adresse signiert wechseln, alte läuft 10 Minuten aus | `R/fleet_hub_publisher/rotation.rs`, `owner/address.rs:34` | gebaut, Tests vorhanden |
| Start nur aus der sichtbaren App, kein eigener Neustart nach Prozessende oder Reboot | `K/FleetHubRoleService.kt:74-86`, `248-275` | gebaut, Test vorhanden (`FleetRoleLaunchGateTest.kt`) |
| Netzwechsel beendet die Veröffentlichung, danach neu starten | `R/fleet_hub_publisher/owner.rs:1233-1251` | so gewollt |

**Was diese Fleet-Rolle voraussetzt:**
- **Harw-VPN muss nicht laufen.** Nur die Baufunktion `android-vpn` muss im Paket sein. Der Dienst nutzt das normale geprüfte
  Netz oder, wenn das VPN läuft, dessen geschützten Weg (`R/fleet_hub_publisher/network.rs:16-26`).
- Vorbereitete Rollenschlüssel und ein Ursprungsdokument des bisherigen Hubs (`owner.rs:110-179`).
- Eine Bestätigung der Eigentümerin am Handy (`owner.rs:868-947`) und eine gültige Fleet-Rolle vom bisherigen Hub. Fehlt sie
  oder wird sie entzogen, endet der Dienst (`owner.rs:1267-1307`).
- Überholt ist die Aussage in `docs/architecture/onion-fleet-bottom-up-analysis-2026-11-30.md`, die Veröffentlichung auf
  Android fehle.

**Was wir für eine einfache eigene Adresse übernehmen:**

| Übernehmen | Nicht übernehmen |
| --- | --- |
| Geschützter Dienst `ProtectedOnionPublisher` (`harw-onion/src/server/protected.rs:328-344`) mit bestätigtem Ende | Journal und Übergabe des Hubs |
| Muster „reservieren, anlegen, merken“ (`local_identity.rs:150-201`) | Übergabeschlüssel ML-DSA-87 |
| Muster der Schlüsselablage (`WrappedKeyDomain.kt`, `PlatformKeystore.kt`) | Ursprungsdokument des alten Hubs |
| Netzbeobachtung (`FleetPublisherNetworks.kt`, `network.rs`) | die eine Netzbelegung für nur einen Nutzer (`network.rs:75-81`); sie muss teilbar werden |

### 2.3 Was der Hub je Gerät kennt

| Wissen | Fundstelle | Stand |
| --- | --- | --- |
| Knotenkennung, Gerät, Mandant, Stufe, Widerruf, Name, Zusatzrecht `approve` | `harw-node-listener/src/identity.rs:133-150` | gebaut |
| Stufen `observer`, `operator`, `maintainer`, `owner` | `harw-types/src/principal.rs:42`; Befehl `harw-cli/src/cli/node.rs:26-39` | gebaut |
| Ende einer Stufe, in eigener Datei neben der Geräteliste | `harw-node-listener/src/identity/role_terms.rs:1-27` | gebaut |
| Anfrage stellen, ansehen, mit Prüfsumme entscheiden | `harw-protocol/src/device_access.rs:151`, `450-501` | gebaut |
| Fleet-Rollen `Worker` und `HubCandidate` mit eigener Knotenadresse | `harw-cloud/harw-cloud-gateway/src/fleet/machine.rs:64-140` | gebaut, nur im Fleet |
| Fleet-Mitglieder: Kennung, Schlüsselabdruck und Onion-Adresse (`PeerBinding`), aktiver Hub (`HubBinding`) | `harw-cloud/harw-cloud-gateway/src/fleet/machine.rs:64-80`, `121-168`, `471` | gebaut, nur für Fleet-Rollen |
| Adressen und Zustand von Knoten im NetSec-Dienst (`NodeRecord`, `NodeState`) | `harw-netsec/src/model.rs:157-180`, `state_machine.rs:45` | gebaut, nur Netzplan, ohne Anrufer und Bestätigung |
| Offene Verbindungen mit Gerät und Beginn | `harw-protocol/src/session_wire.rs:1844-1857` | gebaut |
| Erreichbarkeit eines Diagnose-Endpunkts | `harw-protocol/src/endpoint.rs:216-235`, `517-535` | gebaut, nur Diagnose; die Zustände nutzen wir weiter (6.1) |
| Eigene Adresse eines normalen Geräts mit erlaubten Anrufern, Aufgaben eines Geräts | – | **fehlt** |

## 3. Vergleich

### 3.1 Die vier Wege

- **A Nur anrufen (heute).** Das Handy wählt die Onion-Adresse des Servers.
- **B Eigene Adresse am Handy.** Zusätzlich zu A. Der Server oder ein eigenes Gerät kann das Handy anwählen.
- **C Handy zu Handy ohne Server.** Beide Handys haben B und wählen sich gegenseitig an.
- **D Alles über den Hub.** Jedes Handy nutzt nur A. Der Hub reicht Nachrichten zwischen ihnen weiter.

| Merkmal | A Nur anrufen | B Eigene Adresse | C Ohne Server | D Über den Hub |
| --- | --- | --- | --- | --- |
| Zuverlässigkeit | hängt an einem Server, der immer an ist | dazu muss das Handy wach und im Netz sein | beide Handys müssen gleichzeitig wach sein | wie A; der Hub kann für ein schlafendes Handy aufheben (Nachrichten: noch zu bauen, H7a) |
| Zeit bis zur Verbindung | ungemessen; die Fristen aus 2.1 ergeben zusammen höchstens 330 s je Versuch | ungemessen; dazu kommt das Veröffentlichen | ungemessen; wie B auf beiden Seiten | wie A; steht die Verbindung schon, entfällt die Anwahl |
| Akku | ein Tor-Client, ungemessen | mehr: der Dienst hält eigene Wege ins Tor-Netz offen [TOR-HS], ungemessen | wie B auf beiden Handys | wie A |
| Android im Hintergrund | Verbindung kann im Schlaf abreißen, das Handy meldet sich danach selbst | Anrufe scheitern im Schlaf. Die Adresse selbst weckt das Handy nicht | wie B, doppelt | wie A |
| Angriffsfläche | kein Eingang am Handy | ein Eingang; jeder mit der Adresse kann anklopfen | ein Eingang auf beiden Seiten | kein Eingang am Handy |
| Was andere erfahren | der Server sieht über Onion keine IP-Adresse, auf dem direkten Weg schon | wer die Adresse kennt, sieht online und offline [TOR-OPSEC] | die Handys sehen sich gegenseitig online | der Hub sieht, wer wem wann schreibt |
| Bedienaufwand | einmal koppeln | koppeln, einschalten, bestätigen | dazu die Anrufer wählen | einmal koppeln |

**Wecken über Google** wäre möglich: Firebase stellt auch im Schlaf zu und gibt der App kurz Netz [DOZE]. Das ist hier **nicht
geplant**. Google erführe den Zeitpunkt, und der Server müsste laufen. Läuft er, braucht es die eigene Adresse meist nicht.

### 3.2 Was Android vorgibt

| Thema | Regel laut Android-Doku | Folge |
| --- | --- | --- |
| Schlaf (Doze) | Ohne Strom, still und mit dunklem Bildschirm: kein Netz für Apps, Wake Locks wirken nicht. Dazwischen kurze Wartungsfenster, immer seltener [DOZE] | Eine eigene Adresse ist im Schlaf nicht verlässlich erreichbar. Für Vordergrunddienste ist die Doku uneindeutig: nach App-Zustand „No restrictions“, im Schlaf „Restricted“ [ENERGIE]. Also messen |
| Akku-Ausnahme | Ausgenommene Apps dürfen auch im Schlaf ins Netz. Direkt danach fragen darf eine App laut Play-Regeln nur in engen Fällen [DOZE] | Wir öffnen nur die Einstellungen |
| Vordergrunddienst | `specialUse` ist für Zwecke ohne eigene Art, der Zweck muss angegeben sein [FGS-TYP]. 6 Stunden Höchstzeit nennt die Doku nur für `dataSync` und `mediaProcessing` [FGS-ZEIT] | „Dauerhaft“ ist möglich |
| Neustart | Danach darf eine App einen Vordergrunddienst starten [FGS-BG]. `specialUse` steht nicht auf der Liste der verbotenen Arten [A15] | „Dauerhaft“ kann wiederkommen |
| Stopp-Knopf | Ab Android 13 beendet er die ganze App, ohne ihr Bescheid zu geben. Geplante Jobs laufen weiter [FGS-STOPP] | Der Hub erfährt davon nichts. Die App muss beim nächsten Start selbst nachsehen (4.7) |
| Netzwechsel | Verbindungen im alten Netz beendet Android irgendwann danach [NETZ] | Wir müssen selbst neu verbinden |

### 3.3 Und eine gewöhnliche Domain?

Mit „eigener Domain“ könnte auch ein Name wie `handy.example.org` gemeint sein. Das wäre etwas anderes:

- Der Name zeigt nur auf eine IP-Adresse, und das Handy müsste dort von außen erreichbar sein. Viele Anbieter setzen dafür
  ein gemeinsames NAT (CGN) ein, mit eigenem reserviertem Adressbereich [RFC6598]. Dann braucht es einen Zwischenserver. Wie
  es bei deinem Anbieter ist: ungeprüft.
- Der Name müsste bei jedem Netzwechsel neu gesetzt werden, etwa über DNS UPDATE [RFC2136]. Wer ihn abfragt, sieht die
  IP-Adresse des Handys. Öffentliche Zertifikate stehen meist zusätzlich in öffentlichen Listen [CT].
- Eine Onion-Adresse braucht das nicht: Der Dienst baut nur ausgehende Verbindungen auf und verbirgt seine IP [TOR-HS].
- **Empfehlung:** Für das Handy keine gewöhnliche Domain.

### 3.4 Empfehlung, vorläufig

Sie folgt aus dem Aufbau, nicht aus Messungen. Nach S1, H5 und dem Vergleich aus 3.5 prüfen wir sie noch einmal.

| Du willst … | Nimm |
| --- | --- |
| dein Handy mit deinem Server nutzen | **A**. Das ist die Vorgabe und bleibt immer dabei |
| Nachrichten zwischen deinen Geräten | **D**. Der Hub hebt sie auf, wenn ein Handy gerade schläft (noch zu bauen, H7a) |
| ein Handy erreichen, während der Server aus ist | **B** oder **C**, zeitweise (noch zu bauen, H7b) |
| das Handy selbst als Hub benutzen | die vorhandene Fleet-Rolle Hub-Kandidat |

### 3.5 Vergleich mit einem zweiten Programm

Gewünscht ist auch der Vergleich mit einem anderen Programm, in dem sich zwei Handys direkt anrufen, jedes mit eigener
Onion-Adresse (Weg C). Er entsteht getrennt, außerhalb dieses Repositorys. Den Namen nennen wir hier erst, wenn die
Eigentümerin zustimmt. Zwischenstand von dort:

- Der direkte Weg ist dort gebaut, aber auf echten Handys und im echten Tor-Netz **noch nicht erprobt**.
- Er kommt ohne Server aus. Dafür müssen beide Handys gleichzeitig wach sein. Ein Hub kann dagegen
  aufheben, bis das andere Handy wach ist (Weg D, bei uns noch zu bauen).
- „Besser“ ist also noch nicht gemessen. Offen und mit denselben Handys zu messen: Zeit bis zur Verbindung, Akku über Nacht,
  Ankunft bei schlafendem Handy, Verhalten beim Netzwechsel.

## 4. Zielbild: die eigene Adresse

### 4.1 Grundregeln, alle **[neu]** außer Regel 3

1. **Ab Werk aus.** Kein Update, kein Hub und kein anderes Gerät kann sie einschalten. Das geht nur am Handy selbst.
2. **Der Server geht vor.** Baut die App gerade die Verbindung zum Server auf, startet die eigene Adresse erst danach,
   spätestens nach 3 Minuten. Ein normaler Fehler der eigenen Adresse beendet die Verbindung zum Server nicht. **Eine Ausnahme
   bleibt:** arti kann den ganzen App-Prozess beenden, wenn diese Fassung für das Tor-Netz zu alt ist
   (`harw-onion/src/lib.rs:13-16`). Über Onion gibt es das Risiko heute schon. Wer direkt verbunden ist, bekommt es erst durch
   die eigene Adresse. H5 prüft, ob ein eigener Prozess dagegen hilft.
3. **Eine Adresse ist kein Recht.** Das ist eine bestehende Regel (Hub-Profile, Abschnitt 3). Jeder Anruf durchläuft alle
   Prüfungen aus 4.5.
4. **Eine Adresse je Hub, aktiv nur beim aktiven Server** (5.4). Dazu kommt wie bisher die Adresse eines Hub-Kandidaten.
5. **Kein ADB, keine Shell, keine Dateien** über diese Adresse. Was dort geht, steht in Abschnitt 6.
6. **Ohne Aufgabe keine Adresse.** Ist keine Aufgabe gewählt, die eine Adresse braucht, startet sie nicht.

### 4.2 Schlüssel und Ablage

| Was | Regel |
| --- | --- |
| Onion-Schlüssel | je Hub ein eigener. Bleibt im Tor-Verzeichnis, wird nie ausgelesen (`harw-onion/src/lib.rs:18-19`) |
| Anrufschlüssel **[neu]** | je Hub ein eigener ML-DSA-65-Schlüssel. Er weist das Handy beim Anruf aus und muss vom Geräteschlüssel verschieden sein, wie bei der Hub-Rolle (`fleet_hub_custody.rs:205-213`) |
| Getrennt halten | Schlüssel, Kennung und Onion-Adresse sind andere als beim Hub-Kandidaten, Schlüssel und Kennung auch andere als beim Gerät selbst. Die Regeln gibt es im Fleet schon: `PeerBinding::overlaps` und `Member::independent_of` (`harw-cloud/harw-cloud-gateway/src/fleet/machine.rs:75-79`, `105-107`). Neu ist nur, dass sie auch hier gelten |
| Kennung | eine normale `NodeId`, keine neue Art. Gebaut wie beim Hub-Kandidaten (`fleet_hub_custody.rs:494-496`): Vorsilbe `phone-addr-` **[neu]** und 32 Hex-Zeichen aus dem Abdruck des Anrufschlüssels. Kein Gerätename |
| Ablage | Anrufschlüssel: `noBackupFilesDir/device-address-v1/<Profilkennung>/`, verschlüsselt über den Android-Keystore wie `WrappedKeyDomain.FleetHub`. Onion-Schlüssel: daneben im Verzeichnis von arti, im privaten App-Speicher, wie bei der Hub-Rolle |
| Verlorener Schlüssel | keine stille Neuanlage. Meldung `KEY_LOST`, dann neu einrichten und neu bestätigen |

### 4.3 Einschalten, ausschalten, erneuern

**Einschalten.** Einstellungen → „Dieses Gerät“ → „Eigene Adresse“. Die App erklärt in drei Sätzen Nutzen, Akku und
Sichtbarkeit. Du wählst die Laufzeit, vorausgewählt ist „Nur bei offener App“. Die App legt Schlüssel und Adresse an,
veröffentlicht sie und meldet sie dem Hub. Bis zur Bestätigung steht da „Wartet auf Bestätigung“, und das Handy nimmt nur die
Probe des Hubs an.

**Ausschalten.** Wirkt am Handy sofort, auch ohne Netz: nichts Neues annehmen, offene Anrufe beenden, Dienst zurückziehen.
Der Hub bekommt „aus“ und gibt die Adresse nicht mehr heraus. Ist er nicht erreichbar, holt das Handy das beim nächsten
Verbinden nach. Schlüssel und Adresse bleiben gespeichert. „Adresse löschen“ entfernt beides.

**Erneuern [neu].** Nötig, wenn die Adresse in falsche Hände geraten ist. Das Handy legt eine neue Onion-Adresse an und
meldet sie wie in 5.1 mit der nächsten Nummer. Nummer und Prüfung gibt es schon: `LocatorGeneration` und
`validate_rotation_candidate` (`harw-onion/src/rotation.rs:40`, `109`). Den signierten Adresswechsel aus
`harw-protocol/src/onion_rollover.rs` brauchen wir hier nicht, denn Anrufer erfahren die neue Adresse nur vom Hub. Bleibt der
Anrufschlüssel gleich, sehen die Besitzergeräte nur einen Hinweis. Ein neuer Anrufschlüssel braucht eine neue Bestätigung.
Die alte Adresse läuft 10 Minuten aus, wie beim Hub-Kandidaten. „Alte sofort abschalten“ ist wählbar. Wird ein Gerät
widerrufen, das die Adresse kannte, schlägt die App das Erneuern vor und wählt „Alte sofort abschalten“ vor.

### 4.4 Laufzeiten, alle **[neu]**

| Laufzeit | Verhalten | Meldung |
| --- | --- | --- |
| Nur bei offener App | endet 60 Sekunden, nachdem die App nicht mehr sichtbar ist | keine |
| Zeitweise | 1 Stunde · 8 Stunden · eigene Zeit bis 24 Stunden. Endet auch beim Neustart des Handys | „Erreichbar bis 18:30“ mit „Stopp“ |
| Dauerhaft | bis du sie ausschaltest, solange dieser Server der aktive ist. Kommt nach Neustart und App-Update wieder | „Eigene Adresse aktiv“ mit „Stopp“ |

„Dauerhaft“ zeigt vorher ehrlich an: „Dein Handy kann im Schlaf trotzdem unerreichbar sein.“ Daneben steht ein Knopf zu den
Akku-Einstellungen von Android. Die App fragt nicht direkt nach der Ausnahme.

### 4.5 Jeder Anruf wird geprüft

In dieser Reihenfolge. Scheitert ein Schritt, schließt das Handy die Verbindung ohne Begründung. Am Handy steht nur eine Zahl
abgewiesener Anrufe, keine Adresse.

1. **Schlüssel:** Geräte weisen sich mit ihrem Geräteschlüssel aus, der Hub mit seinem gekoppelten Serverschlüssel. Er muss
   in der Liste stehen. Unbekannte werden abgewiesen, bevor das Handy selbst unterschreibt
   (`harw-node-transport/src/identity.rs:111-118`).
2. **Gerät:** nicht widerrufen, gleicher Mandant, vom Besitzergerät als Anrufer ausgewählt.
3. **Stufe:** noch nicht beendet und hoch genug für die Aufgabe (Abschnitt 6).
4. **Freigabe:** Die Aufgabe ist am Handy eingeschaltet **und** im Hub bestätigt.
5. **Frische [neu]:** Die Liste vom Hub ist höchstens 24 Stunden alt. Danach zieht das Handy die Adresse zurück, bis es
   wieder Kontakt zum Hub hatte. So wirkt ein Widerruf spätestens nach einem Tag, auch ohne Server.

**Auch laufende Anrufe werden geprüft [neu].** Vor jeder Nachricht gelten die Schritte 2 bis 5 erneut. Jede neue Liste,
jedes Ende einer Stufe und der Ablauf der 24 Stunden trennt sofort alle Anrufe, die nicht mehr passen. So hält es der Server
bei sich schon heute (`harw-node-listener/src/lib.rs:387-402`, `587`). Hier muss es eigens gebaut werden, weil H5 dessen
Annahme nicht benutzt.

**So kommt die Liste aufs Handy [neu]:** bei jedem Verbinden, bei jeder Änderung sofort vom Hub, und zur Sicherheit fragt das
Handy alle 5 Minuten nach. Gefragt wird nur, solange es verbunden und die Adresse an ist.

**Grenzen für den Eingang [neu]:**
- 8 Verbindungswege, 2 Ströme je Weg. Der Server erlaubt 64 und 8 (`harw-onion/src/server/mod.rs:77-85`).
- Höchstens 4 Wege dürfen ohne geprüftes Gerät sein. Die übrigen 4 bleiben für geprüfte frei.
- Wer nach 20 Sekunden keinen gültigen Schlüssel gezeigt hat, wird getrennt. Der Wert wird in H5 gemessen.
- **Keine Pause für alle.** Der Eingang kann Anklopfende nicht unterscheiden. Eine Pause würde auch erlaubte Geräte
  aussperren.
- arti kann die Einstiegspunkte im Tor-Netz bremsen lassen (`rate_limit_at_intro`,
  `tor-hsservice-0.48.0/src/config.rs:46-56`). Harwness setzt das heute nicht. Auch diese Bremse trifft alle, also höchstens
  mit weitem Wert. H5 prüft es.
- Ab 50 Abweisungen in einer Stunde schlägt die App „Adresse erneuern“ vor.

**Was bleibt:** Wer die 4 ungeprüften Plätze dauernd belegt, kann neue Anrufe aufhalten. Laufende bleiben bestehen. Dagegen
hilft nur eine neue Adresse. Der Hub gibt sie nur an erlaubte Geräte.

### 4.6 Nur für bekannte Schlüssel auffindbar?

Tor kann eine Adresse so veröffentlichen, dass nur bekannte Schlüssel sie finden („restricted discovery“, früher „client
authorization“) [TOR-CA]. Das Repository nutzt arti 2.8.0 (`harw-onion/Cargo.toml:34-39`) und schaltet es nicht ein
(`harw-onion/src/server/mod.rs:721`).

- Für den **Dienst** gilt die Funktion seit arti 1.7.0 nicht mehr als experimentell [ARTI]. Im Paket `arti-client` 0.48.0 ist
  sie es weiter (`Cargo.toml:186-190`), ebenso die Funktionen, mit denen ein **Anrufer** seinen Schlüssel hinterlegt
  (`experimental-api`, `src/client.rs:383-527`).
- Die Doku im Paket sagt selbst: Das hilft gegen Überlastung und ersetzt keine Zugangskontrolle. Einen entfernten Anrufer
  schließt es nicht sicher aus (`tor-hsservice-0.48.0/src/config/restricted_discovery.rs:52-62`).
- **Entscheidung:** nicht in der ersten Fassung. Paket H10 prüft es nach einem arti-Update neu. Die Prüfungen aus 4.5 bleiben
  auch dann vollständig.

### 4.7 Verhalten im Alltag

| Lage | Verhalten |
| --- | --- |
| Neustart des Handys, Update der App | „dauerhaft“ kommt beim aktiven Server wieder, nach einem Neustart erst nach dem ersten Entsperren. Andere Laufzeiten sind beendet |
| Netzwechsel | der Dienst endet und startet im neuen Netz selbst neu **[neu]**. Die Adresse bleibt gleich. Wartezeiten 5 s, dann verdoppelt bis 5 Minuten |
| Flugmodus, kein Netz | „Pausiert: kein Netz“. Weiter, sobald das Netz wieder da ist |
| Harw-VPN geht an oder aus | wie Netzwechsel. Der Dienst nutzt den geschützten Weg des VPN |
| Anderes VPN aktiv | „Pausiert: Ein anderes VPN ist aktiv“. Die Netzbeobachtung lässt nur echte Netze zu (`K/FleetPublisherNetworks.kt:100-103`) |
| Handy schläft | Anrufe scheitern. Der Hub zeigt „zuletzt erreicht um …“, nie „offline“ als Tatsache |
| App vom Menschen gestoppt **[neu]** | alles endet, auch „dauerhaft“. Weiter geht es erst, wenn du in der App zustimmst, auch nach Neustart oder Update. Die App erkennt es beim nächsten Start an `REASON_USER_REQUESTED` [EXIT] |
| Liste vom Hub älter als 24 Stunden **[neu]** | „Pausiert: kein Kontakt zum Server“, nie „aktiv“. Der Dienst ist zurückgezogen und kostet keinen Akku. Nach dem nächsten Abgleich geht es weiter |
| Anderer Server wird aktiv **[neu]** | die Adresse des alten endet (5.4) |
| Dieses Handy wurde widerrufen **[neu]** | Dienst sofort zurückziehen, Laufzeit auf „aus“, kein Neustart. Ohne Kontakt zum Hub greift die Grenze von 24 Stunden. Ein verändertes Handy könnte weiter veröffentlichen, aber der Hub gibt seine Adresse nicht mehr heraus |
| Ende nicht bestätigt | `TEARDOWN`: Nur die eigene Adresse ist gesperrt, bis die App ohnehin neu startet. Die App drängt nicht dazu, die Serververbindung läuft weiter. Kein zweiter Dienst mit derselben Adresse |

`REASON_USER_REQUESTED` ist nicht eindeutig: Android meldet es auch, wenn du die App aus der Übersicht wischst, und vor
Android 14 nach einem Update [EXIT]. Ein Update erkennt die App selbst (`MY_PACKAGE_REPLACED`). In den übrigen Fällen fragt
sie lieber einmal zu viel. Ob der Eintrag einen Neustart des Handys übersteht, ist ungeprüft und gehört in den Test von H6.

Zustände am Handy: `off`, `starting`, `published`, `verified`, `paused` mit Grund, `failed` mit Code. **`published` heißt
nur, dass Tor die Adresse angenommen hat** (`harw-onion/src/server/protected.rs:305-306`). „Erreichbar“ zeigt die App erst
nach einer gelungenen Probe des Hubs.

## 5. Im Hub registrieren

### 5.1 Ablauf

```
Handy                               Hub                              Besitzergerät
  │ 1 melden: Adresse, Anruf-        │                                     │
  │   schlüssel, Nummer, Aufgaben ──▶│ 2 prüfen, „wartet“ speichern         │
  │                                  │ 3 Hinweis ─────────────────────────▶│
  │◀── 4 Probeanruf ─────────────────│                                     │
  │                                  │◀── 5 ansehen, Anrufer wählen,       │
  │                                  │      mit Prüfsumme bestätigen ──────│
  │◀── 6 Liste der Anrufer ──────────│                                     │
```

- **Meldung:** nur über die angemeldete Verbindung des Handys. Gerät und Mandant nimmt der Hub aus der Verbindung. Der
  Anrufschlüssel unterschreibt Hub, Mandant, Gerät, Adresse, Nummer und eine frische Zufallszahl des Hubs. Das beweist nur
  seinen Besitz, wie beim Anmelden eines Geräts (`enrollment_proof_message`, `harw-node-transport/src/identity.rs:69-77`),
  mit eigener Kennzeichnung. Einen Adresswechsel gegenüber anderen Geräten unterschreibt er nie: Dafür verlangt Harwness
  einen eigenen Schlüssel, nie den Verbindungsschlüssel (`harw-protocol/src/onion_rollover.rs:81-82`).
- **Probeanruf:** Der Hub wählt die Adresse und prüft den Anrufschlüssel. Er tut das bei der Meldung, auf Knopfdruck und
  höchstens alle 10 Minuten **[neu]**. Er fragt nicht dauernd nach, das kostet Akku.
- **Bestätigen** darf nur ein Gerät mit Stufe `owner` **und** dem Recht `approve`. Das ist die bestehende Regel für
  Geräteanfragen, geprüft mit derselben Funktion `may_decide` (`harw-session-host/src/host/device_access.rs:87-89`). Das
  Handy bestätigt sich nicht selbst. Gibt es kein anderes solches Gerät, bestätigst du mit `harw device address confirm` am
  Server.
- Der Hub kann Aufgaben **einschränken, nie hinzufügen**. Mehr geht nur mit einer neuen Meldung vom Handy.

### 5.2 Eigene Methode, eigene Datei

- Neue Methode `device.address_v1` mit Funktion `device_address_v1` in `harw-protocol/src/device_address.rs`. Die Typen von
  `device.access_v1` lehnen unbekannte Felder ab. Eine Erweiterung dort würde ältere Geräte stören.
- Befehle: `report`, `withdraw`, `list`, `review`, `decide`, `restrict`, `remove`, `probe`, `callers`.
- **Wer darf was:** `report`, `withdraw` und `callers` gelten nur für das eigene Gerät. `review`, `decide`, `restrict` und
  `remove` brauchen `owner` und `approve`, ebenso `probe` für ein fremdes Gerät. `list` zeigt eine Adresse nur Geräten, die
  dort anrufen dürfen.
- Datei `device-addresses-v1.json` neben `device-access-v1.json` (`harw-cli/src/device_access/ledger.rs:34`). Die Geräteliste
  `node-devices.conf` bleibt unverändert. Ältere Gateways lesen sie weiter.
- **Warum kein vorhandener Speicher passt:** Das Fleet-Buch (`FleetSnapshot`) kennt nur `Worker` und `HubCandidate`. Der
  NetSec-Dienst kennt nur den Netzplan und gibt seine Liste ganz heraus, nicht je Anrufer. Beide bleiben unverändert, und
  das neue Buch wiederholt nichts aus ihnen.
- **Die Geräteliste entscheidet immer [neu].** Bei jeder Ausgabe prüft der Hub das Buch gegen Widerruf, Geräteschlüssel und
  Ende der Stufe. Das gilt für `list`, `callers` und `probe`. Löschen im Buch ist nur Aufräumen.
- Fehlt die Datei oder ist sie beschädigt, gilt: keine Adresse, keine Aufgabe. Anmelden und Stufen gehen normal weiter.
- **Felder je Gerät:** `device` und `device_key` (Abdruck aus der Geräteliste), `node`, `call_key` und `address` (Kennung,
  Schlüssel und Adresse wie `node`, `fingerprint` und `onion` in `PeerBinding`), `generation` (`LocatorGeneration`),
  `offered` und `confirmed` (Aufgaben), `callers` (höchstens 16 **[neu]**), `state` (`waiting`, `active`, `off`),
  `reported_at`, `verified_at`. Den Mandanten liefert die Geräteliste.
- `state` gehört zum Eintrag, nicht zum Knoten. `NodeState` bleibt, wie es ist. „Veraltet“ (5.3) wird aus den beiden Zeiten
  berechnet und nicht gespeichert, denn Erreichbarkeit ist nie ein Zustand (Hub-Profile, Abschnitt 6.1).
- **Feste Fehlercodes [neu]:** `NOT_CONFIRMED`, `OWNER_REQUIRED` (Stufe oder `approve` fehlt), `CHANGED`, `OLD_GENERATION`,
  `BAD_PROOF`, `TOO_MANY`, `STALE`, `NO_NETWORK`, `OTHER_VPN`, `KEY_LOST`, `TEARDOWN`, `BUSY`. Eigener Fehlertyp je Crate,
  ohne freien Text. Adressen stehen in keinem Protokoll, höchstens gekürzt über `OnionLocator::redacted`.

### 5.3 Ändern, widerrufen, verlieren

| Lage | Was geschieht |
| --- | --- |
| Aufgaben oder Anrufer ändern | ansehen, mit Prüfsumme bestätigen. Hat sich etwas geändert, kommt `CHANGED` und nichts passiert |
| Gerät widerrufen (`harw device revoke`) | ab dann gibt der Hub weder seine Adresse noch das Gerät als Anrufer heraus, auch wenn das Buch noch nicht aufgeräumt ist (5.2). Verbundene Handys bekommen sofort die neue Liste und trennen offene Anrufe |
| Handy verloren | Gerät widerrufen. Andere Geräte erfahren es beim nächsten Abgleich, spätestens nach 24 Stunden gilt ihre Liste nicht mehr |
| Gerät neu angemeldet | anderer Schlüssel, also alter Eintrag ungültig. Neu melden, neu bestätigen |
| Veraltet **[neu]** | 7 Tage weder Meldung noch gelungene Probe: Antwort `STALE`. Der Hub gibt die Adresse nicht mehr heraus. Die nächste Meldung macht sie wieder gültig |
| Profil am Handy gelöscht | Schlüssel und Adresse dieses Hubs werden gelöscht. Vorher ein Versuch, sich abzumelden |

### 5.4 Zwei Hubs

Je Hub gibt es eigenen Onion-Schlüssel, Anrufschlüssel, Kennung und Verzeichnis. Keiner erfährt die Adresse beim anderen.

- **Die Adresse folgt dem aktiven Server [neu].** Das ist das aktive Profil der App (`readSessionProfiles().active`).
  Wechselst du, endet die Adresse des alten. Der alte Hub bekommt „aus“ oder erfährt es beim nächsten Verbinden. Die
  Laufzeit merkt sich die App je Server. „Dauerhaft“ beim alten geht also erst weiter, wenn du zurückwechselst. Nach einem
  Neustart gilt nur das aktive Profil, auch wenn beide auf „dauerhaft“ stehen.
- **Das reicht allein nicht.** Heute hat die App eine Geräteidentität für alle Profile (`K/DeviceStore.kt:60`,
  `R/identity.rs:63`). Zwei Hubs, die sich absprechen, erkennen das Handy daran. Erst H9 gibt jedem neuen Hub eine eigene.
- **Was auch dann bleibt:** Gehen zwei Adressen immer zugleich an und aus, verraten das die Zeiten. Auch
  deshalb ist nur eine zur selben Zeit aktiv. Ein sicherer Schutz gegen zusammenarbeitende Hubs ist das nicht.

### 5.5 Der Hub zieht um

Der Hub kann auf ein anderes Gerät wechseln (`docs/superpowers/specs/2026-11-30-onion-fleet-and-movable-hub-design.md`,
„Explicit hub handover“). Der neue hat eine eigene Identität. Geräteadressen gehören nicht zu dem, was dort übertragen wird.

**Entscheidung [neu]:** Das bleibt so. Für die eigene Adresse ist der neue Hub ein anderer Hub.

- Der alte Hub gibt nach der Übergabe keine Adressen und Anruferlisten mehr heraus. Das Handy zieht die alte Adresse zurück,
  sobald es von der bestätigten Übergabe weiß, spätestens wenn die Liste 24 Stunden alt ist.
- Welcher Hub gilt, sagt allein das vorhandene `HubBinding` mit seiner Nummer (`generation`). Eine eigene Umzugsnummer gibt
  es nicht.
- Dem neuen Hub vertraut das Handy erst nach bestätigter Übergabe oder neuem Koppeln, nie wegen eines Anrufs.
- Danach fragt die App einmal: „Dein Server ist umgezogen. Eigene Adresse dort wieder einrichten?“ Bei Ja gibt es neue
  Schlüssel, eine neue Adresse, eine neue Meldung und eine neue Bestätigung.
- **Das Handy wird selbst Hub:** Die eigene Adresse endet. Andere Geräte rufen dann seine Hub-Adresse an.
- Wechselt derselbe Hub nur seine Onion-Adresse, ändert sich hier nichts.

Preis: einmal neu bestätigen. Gewinn: Die Übergabe bleibt unverändert, und der alte Hub kennt die neue Adresse nicht.

## 6. Wofür ist dieses Gerät da?

### 6.1 Drei Fragen, drei Antworten

| Frage | Wer antwortet | Beispiel |
| --- | --- | --- |
| **Was kann es?** | das Gerät selbst, je nach App-Fassung | „Nachrichten empfangen“ |
| **Was darf es?** | der Hub, aus Stufe, Ende und Freigabe | „bis 12. Januar“ |
| **Ist es gerade erreichbar?** | der Hub, nur aus eigener Beobachtung | „verbunden seit 09:12“ |

Die drei Angaben stehen immer getrennt. Keine wird aus einer anderen geraten. Fehlt eine, steht dort „unbekannt“.

- „Erreichbar“ nutzt die vorhandenen Zustände `EndpointPresence` und `observed_at` aus `harw-protocol/src/endpoint.rs`. Es
  gilt dieselbe Regel: eine Beobachtung, kein Versprechen.
- „Kann“ bekommt eine eigene kurze Liste. `EndpointFeature` passt nicht: Es nennt nur Diagnose-Befehle, und ältere Geräte
  lehnen unbekannte Werte ab.
- Die Adresse steht nur im Buch aus 5.2. `EndpointDescriptorV2` enthält mit Absicht keinen Weg zum Gerät.

### 6.2 Auswahl und vorhandene Rechte

| Aufgabe | Bedeutet | Vorhandenes Recht | Braucht eigene Adresse | Stand |
| --- | --- | --- | --- | --- |
| Server bedienen, immer an | Du bedienst von hier aus den Server | Stufe des Geräts (`PermissionTier`) | nein | gebaut |
| Direkte Nachrichten | Ausgewählte Geräte schicken Texte, auch ohne Server | Anrufer mindestens `operator` **[neu]** | ja | geplant, H7b. Über den Hub geht es ohne Adresse, H7a |
| Diagnose für meine anderen Geräte | Ausgewählte Geräte sehen Stand und Diagnose, nur solange der Server läuft | Anrufer `owner` und stehende Freigabe `StandingGrant` (`harw-protocol/src/endpoint.rs:406`) | nein | gebaut. Hier nur ein Link zur vorhandenen Freigabe, kein Haken |
| Aufgaben ausführen | Der Hub darf dem Gerät Arbeit geben | Fleet-Rolle `Worker` | eigene der Fleet-Rolle | am Handy **nicht** gebaut; ausgegraut |
| Hub-Kandidat | Das Gerät kann den Hub übernehmen | Fleet-Rolle `HubCandidate` | eigene der Fleet-Rolle | gebaut, bleibt im Bildschirm „Fleet-Hub“ |

- Es gibt **kein zweites Rechtesystem**. Die Auswahl kann ein Recht nur ausblenden, nie geben. Es gilt immer das Kleinste aus
  Können, Auswahl am Handy, Bestätigung im Hub und Stufe. So rechnet Harwness auch sonst (Hub-Profile, Abschnitt 10).
- `Worker` und `HubCandidate` zeigt der Hub nur an, wenn sie im Fleet wirklich erteilt sind (`RoleGrant`, nicht widerrufen).
- Aktiver Hub und Worker dürfen nicht im selben Prozess laufen (Hub-Profile, Abschnitt 6). Wird „Aufgaben ausführen“ am
  Handy gebaut und das Handy wird selbst Hub, muss es enden oder in einem eigenen Prozess laufen.
- **Eine Nachricht ist Auskunft, nie eine Freigabe.** Das gilt wie in `phone-access-requests-and-tools.md`, Abschnitt 6.

### 6.3 In der App

Einstellungen → „Dieses Gerät“, gleich unter „Verbindung“ (`K/SettingsHub.kt:277`).

```
┌ Dieses Gerät ───────────────────────────────┐
│ Verbunden mit deinem Server   seit 09:12    │
│ Wofür ist dieses Gerät da?                  │
│  Server bedienen              immer an      │
│  [ ] Direkte Nachrichten, auch ohne Server  │
│  [–] Aufgaben ausführen  geht hier nicht    │
│ Diagnose für meine Geräte     Freigaben   > │
│   nur solange der Server läuft              │
│ Hub-Kandidat                  Fleet-Hub   > │
│ Eigene Adresse                Aus         > │
└─────────────────────────────────────────────┘
```

Schaltest du „Direkte Nachrichten“ ein und die Adresse ist aus, fragt die App: „Dafür braucht dein Handy eine eigene
Adresse. Sie kostet etwas Akku. Mit deinem Server funktioniert alles auch ohne sie.“ Knöpfe: „Nicht jetzt“ (vorausgewählt),
„Einrichten“.

Karte auf dem Besitzergerät, in der vorhandenen Liste der Anfragen: „**Tablet** möchte erreichbar sein für: direkte
Nachrichten. Probeanruf gelungen um 10:04. Wer darf anrufen? [ ] Handy [ ] Laptop“. Kein Gerät ist vorausgewählt.

Haken und Zeile „Eigene Adresse“ erscheinen erst, wenn H7b fertig ist. Vorher hätte der Schalter nur Kosten und keinen Nutzen.

### 6.4 In CLI und TUI

| Befehl **[neu]** | Wirkung |
| --- | --- |
| `harw device list` | zusätzlich drei Spalten: `kann`, `darf`, `erreichbar` |
| `harw device address list` | Meldungen mit Zustand; Adressen gekürzt, voll nur mit `--show` |
| `harw device address confirm GERÄT --caller GERÄT` | erst Vorschau mit Prüfsumme, dann mit `--confirm WERT` bestätigen |
| `harw device address check GERÄT`, `… remove GERÄT` | ein Probeanruf; Eintrag entfernen |

```
GERÄT    STUFE     KANN                  DARF         ERREICHBAR
handy    owner     Bedienung             Bedienung    verbunden seit 09:12
tablet   operator  Bedienung, Nachricht  Nachricht    zuletzt erreicht 08:40
laptop   operator  unbekannt             Bedienung    unbekannt
```

Die Vorschau mit Prüfsumme folgt dem vorhandenen `harw device approve` (`docs/cli.md`, „Approve a request in a script“). Die
TUI zeigt dieselbe Tabelle in einer neuen Ansicht `/devices`. Offene Meldungen erscheinen im vorhandenen Fragefenster
(`harw-tui/src/app/access_prompt.rs`). In `--json` bleiben alle bisherigen Felder unverändert.

## 7. Erst die Serververbindung

### 7.1 Lücken im heutigen Weg

L1 bis L5 samt L1b sind im Quelltext gelesen, nicht am Gerät nachgestellt.

| Nr. | Lücke | Fundstelle | Was du merkst |
| --- | --- | --- | --- |
| L1 | Nach einem Abriss: Nach 8 erfolglosen Versuchen endet die Verbindung und mit ihr der Dienst im Vordergrund. Die Pausen dazwischen sind zusammen nur rund 62 s, dazu kommen die Anwahlen | `R/core.rs:115`, `3338-3355`; `K/HarwConnectionService.kt:319-341` | War der Server kurz weg, bleibt das Handy im Hintergrund getrennt, bis das Netz wechselt oder du die App öffnest |
| L1b | Beim ersten Aufbau ist schon nach 3 Anläufen Schluss, auf dem direkten Weg nach einem. Das gilt auch nach Neustart des Handys, App-Update und Wiederherstellung durch Android | `R/core.rs:117`, `3181-3190`, `3348-3352`; `K/HarwConnectionService.kt:161-185`, `246-265` | Startet das Handy nachts neu und der Server ist gerade weg, bleibt es bis zum Morgen getrennt |
| L2 | Ein Netzwechsel bei stehender Verbindung löst nichts aus. Meldet sich die alte Verbindung nicht selbst ab, fällt die Stille erst nach 60 bis 70 s auf | `R/core.rs:256-268`, `3461-3463`; `K/HarwConnection.kt:115-121` | Nach dem Verlassen des WLANs kann der Chat gut eine Minute hängen |
| L3 | Ein Netzwechsel bricht eine laufende Anwahl nicht ab, er verkürzt nur Pausen | `R/core.rs:836-838` | „Verbinde …“ steht länger da als nötig |
| L4 | Fehlerstufen werden am Anfang des Fehlertextes erkannt | `R/core.rs:3357-3378` | Eine geänderte Meldung macht aus „Server nicht gefunden“ ein „unbekannt“ |
| L5 | Der Akku-Hinweis kommt nur, während schon neu verbunden wird | `K/HarwConnectionService.kt:344-350` | Wer nachts getrennt wird, erfährt den Grund nicht |
| L6 | Für die Abnahme am echten Handy fand sich kein Beleg | Recovery-Dokument, Phase D | Niemand weiß, wie oft es wirklich klappt |

### 7.2 Pakete dafür, in dieser Reihenfolge

| Paket | Inhalt | Dateien | Braucht | Test: was ein Mensch merkt, wenn es bricht | Prüfung am Handy |
| --- | --- | --- | --- | --- | --- |
| S1 Messen | Ausgangswerte mit der vorhandenen Diagnose: Dauer je Stufe, Erfolg, Akku über Nacht. Keine neue Technik | `mobile/PHONE-TEST.md` | – | – | 10 Kaltstarts, 5 Netzwechsel, eine Nacht |
| S2 Fehlerstufen | Feste Codes statt Textvergleich | `harw-session-remote/src/lib.rs` (`RemoteError`), `R/core.rs`, `R/diagnostics.rs` | – | Server aus: Die App nennt „Server nicht erreichbar“, nicht „unbekannt“ | Server stoppen, Meldung lesen |
| S3 Nicht aufgeben | Nach den schnellen Versuchen langsam weiter: alle 5, dann alle 15 Minuten **[neu]**, solange das Handy wach ist (Schlaf: 7.3). Auch beim ersten Aufbau nach Neustart, Update und Wiederherstellung. Nur bei automatischer Verbindung, nie nach Widerruf oder Trennen von Hand. Der Dienst bleibt dabei im Vordergrund. Meldung „Server gerade nicht erreichbar“ mit „Jetzt versuchen“ | `R/core.rs`, `K/HarwConnectionService.kt`, `K/HarwConnection.kt`, `K/ConnectionBootReceiver.kt`, `K/AccessRequestCheckJob.kt` | S2 | Server 20 Minuten aus, dann an: Der Chat kommt ohne Zutun zurück. Dasselbe, wenn das Handy bei ausgeschaltetem Server neu startet | drei Fälle aus 7.3 |
| S4 Netzwechsel | Bei stehender Verbindung sofort eine Probe mit 10 s Frist **[neu]**, sonst neu verbinden. Eine Anwahl aus dem alten Netz abbrechen und neu beginnen | `R/core.rs`, `R/core/route.rs`, `K/HarwConnection.kt` | S2 | WLAN aus während eines Chats: Die nächste Nachricht geht durch und erscheint genau einmal | 5 Wechsel WLAN und Mobilfunk |
| S5 Verbindung prüfen | Seite mit Ampel: automatisch verbinden, Meldungen erlaubt, Akku-Ausnahme, letzter Kontakt, letzter Fehler | `K/ConnectionScreen.kt`, neu `K/ConnectionCheck.kt`, Texte in vier Sprachen | S2 | Akku-Sparen an: Die Seite sagt es, bevor etwas abreißt | Sparen an und aus |
| S6 Abnahme | Messung aus S1 wiederholen und vergleichen | `mobile/PHONE-TEST.md`, Recovery-Dokument | S3-S5 | – | volle Tabelle aus Phase D |

**Die Pakete aus Abschnitt 8, die am Handy etwas veröffentlichen, beginnen erst nach S6.**

### 7.3 Was S3 im Schlaf leisten kann

- Die Pausen sind heute einfache Wartezeiten im Rust-Kern. Im Schlaf sperrt Android das Netz, Wake Locks wirken nicht,
  Alarme und Jobs warten [DOZE]. Der nächste Versuch kommt also **im Wartungsfenster oder beim Aufwachen**. Eine feste Zeit
  versprechen wir nicht.
- Eigene Alarme lohnen nicht. Selbst die Sorte für den Schlaf (`setAndAllowWhileIdle`) geht höchstens einmal in 9 Minuten je
  App [DOZE].
- **Zweiter Weg ist der vorhandene Job** `AccessRequestCheckJob`: alle 30 Minuten, nur mit Netz, übersteht einen Neustart.
  Heute läuft er nur für bestimmte Hinweise und schließt seine Verbindung wieder. Er bekommt den Grund „Server nicht
  erreicht“ dazu.
- Läuft der Dienst noch, stößt der Job nur den nächsten Versuch an. Läuft er nicht mehr, darf ein Job ihn nicht einfach
  starten: Jobs stehen nicht auf der Liste der Ausnahmen, eine abgeschaltete Akku-Optimierung schon [FGS-BG]. Lehnt Android
  ab, kommt die Meldung „Server wieder da. Tippen zum Verbinden“.
- Nach „Stopp“ in der App-Liste laufen Jobs weiter [FGS-STOPP]. Der Job verbindet dann **nicht**, bis du die App öffnest
  oder das Handy neu startest **[neu]**.

| Prüfung am Handy | Erwartung |
| --- | --- |
| Bildschirm aus, Handy am Strom, Server 20 Minuten aus, dann an | verbunden spätestens 15 Minuten danach, zuzüglich Aufbau |
| Erzwungener Schlaf (`dumpsys deviceidle force-idle`), Server aus und wieder an | im Schlaf wird nichts erwartet. Nach `unforce` kommt die Verbindung ohne Zutun, die Zeit wird gemessen |
| Handy neu starten, Server ist aus, nach 20 Minuten an | verbunden ohne Zutun, wie in der ersten Zeile |

## 8. Arbeitspakete für die eigene Adresse

Jedes Paket bringt seine Tests mit. Neue Crates sind nicht nötig. Eigene Fehlertypen mit festen Codes, kein `anyhow`,
`thiserror`, `unwrap` oder `panic`.

| Paket | Inhalt | Dateien | Braucht | Test: was ein Mensch merkt, wenn es bricht | Prüfung am echten Handy |
| --- | --- | --- | --- | --- | --- |
| H1 Datentypen | Befehle, Antworten, Felder, Grenzen, Beweis als feste Bytes, Prüfsumme, Codes aus 5.2 | neu `harw-protocol/src/device_address.rs`; Zeile in `lib.rs` | – | Älteres Handy an neuem Hub: Es verbindet sich weiter normal | altes App-Paket gegen neuen Hub |
| H2 Buch im Hub | Datei, Regeln aus 5 samt `may_decide` und Abgleich mit der Geräteliste, Aufräumen beim Widerruf, Schluss nach Übergabe des Hubs, Einhängen in Host und Anschlüsse, Probeanruf | neu `harw-cli/src/device_address.rs`, `device_address/{ledger,probe,tests}.rs`, `harw-session-host/src/host/device_address.rs`; Zeilen in `harw-protocol/src/session_port.rs`, `harw-session-ws/src/dispatch.rs`, `harw-session-remote/src/port.rs`, `harw-session-host/src/host.rs`, `harw-cli/src/session_serve_remote.rs` | H1 | Gerät widerrufen: Es verschwindet sofort aus Liste und Anrufern, auch wenn der Befehl vor dem Aufräumen abbricht. Besitzergerät ohne `approve`: wird abgewiesen, nichts ändert sich. Datei beschädigt: Anmelden geht weiter, Adressen stehen auf „keine“ | – |
| H3 Schlüssel am Handy | Anrufschlüssel und Onion-Adresse je Profil, Löschen mit dem Profil | neu `R/device_address/{mod,custody,identity,error}.rs`; `K/WrappedKeyDomain.kt`, `K/PlatformKeystore.kt`, `K/DeviceStore.kt` | H1 | App neu gestartet: dieselbe Adresse. Schlüssel weg: klare Meldung statt heimlich neuer Adresse | Neustart, Keystore-Eintrag löschen |
| H4 Netz teilen | Eine Netzbeobachtung für mehrere Dienste, je Dienst eigener `role_lease`. Verhalten des Hub-Kandidaten bleibt gleich | `R/fleet_hub_publisher/network.rs`, `K/FleetPublisherNetworks.kt`, `K/FleetHubRoleService.kt` | – | Hub-Kandidat und eigene Adresse zugleich: Stoppst du die eine, läuft die andere weiter | beides starten, einzeln stoppen |
| H5 Dienst am Handy | Veröffentlichen, Neustart nach Netzwechsel, Prüfungen und Grenzen aus 4.5, Zustände aus 4.7. Annahme direkt über `serve_io_fn` (`harw-node-transport/src/server.rs:363`), ohne die Gateway-Annahme. Deshalb eigenes Trennen laufender Anrufe. Klären: eigener Prozess, Bremse an den Einstiegspunkten | neu `R/device_address/{publisher,intake,supervisor}.rs`; `harw-onion/src/server/mod.rs` (Grenze für ungeprüfte Wege); `mobile/rust/Cargo.toml` (Funktion `device-address`), `mobile/scripts/build-native` | H1, H3, H4, S6 | Fremdes Gerät mit richtiger Adresse kommt nicht hinein. Netzwechsel: gleiche Adresse, wieder erreichbar. Serververbindung bleibt dabei bestehen. Tablet mitten im Anruf widerrufen, Stufe endet, Liste läuft ab: Der Anruf endet jeweils sofort. Fremder klopft pausenlos: Laufende Anrufe bleiben, die App schlägt „Adresse erneuern“ vor. Handy selbst widerrufen: Die Adresse geht aus und bleibt aus | WLAN zu Mobilfunk, Harw-VPN an und aus, anderes VPN |
| H6 App | „Dieses Gerät“, Einrichten, Laufzeiten, Meldung, Wiederkommen nach Neustart und Update, Prüfung von `REASON_USER_REQUESTED`, Wechsel und Umzug des Servers, Karte für Besitzergeräte. **Bleibt unsichtbar, bis H7b fertig ist** | neu `R/core/device_address.rs` (Befehle an den Hub), `K/DeviceAddressService.kt`, `K/DeviceScreen.kt`; `K/SettingsHub.kt`, `K/ConnectionBootReceiver.kt`, `K/AccessRequestsScreen.kt`, `AndroidManifest.xml`, Texte in vier Sprachen | H2, H5 | Schalter nie berührt: kein Dienst, keine Meldung, kein Schlüssel angelegt. „1 Stunde“ endet nach 1 Stunde. Nach Neustart kommt nur „dauerhaft“ beim aktiven Server wieder. „Stopp“, dann Neustart oder Update: Die Adresse bleibt aus, bis du zustimmst. Server gewechselt: Die alte Adresse ist aus | Neustart, Update, Stopp in der App-Liste, zwei Profile auf „dauerhaft“, eine Nacht mit `dumpsys deviceidle` [DOZE] |
| H7a Nachrichten über den Hub | Texte von Gerät zu Gerät. Den Absender setzt der Hub aus der angemeldeten Verbindung. Er hebt sie für ein schlafendes Gerät auf. Grenzen wie in N12: 4 KiB, 64 ungelesene je Gerät, 24 Stunden **[neu]**. Anzeige in der App | neu `harw-protocol/src/device_message.rs`, `harw-session-host/src/host/device_message.rs`, `K/DeviceMessages.kt` | Absprache mit N12 | Zweites Handy schläft: Es bekommt die Nachricht nach dem Aufwachen, genau einmal und mit richtigem Absender | zwei Handys, eines im Schlaf |
| H7b Nachrichten direkt | Anwählen eines eigenen Geräts. Erst über den Hub, direkt nur, wenn der Hub nicht antwortet. Gleiche Kennung auf beiden Wegen, damit nichts doppelt ankommt. Der Absender kommt aus dem geprüften Schlüssel, nie aus dem Text. Danach wird der Schalter aus H6 sichtbar | neu `R/device_address/caller.rs`, `R/device_address/intake.rs` | H5, H6, H7a | Server aus, beide Handys wach: Nachricht kommt einmal an. Server an: ebenfalls genau einmal | zwei Handys, Server stoppen |
| H8 CLI und TUI | Befehle und Spalten aus 6.4, Ansicht `/devices` | `harw-cli/src/cli/node.rs`, `harw-cli/src/device_cmd.rs`, neu `device_cmd/address.rs`; neu `harw-tui/src/devices_view.rs`, `harw-tui/src/app/access_prompt.rs`; `docs/cli.md` | H2 | Tabelle zeigt bei unbekanntem Stand „unbekannt“, nie „nein“. Vorschau ohne `--confirm` ändert nichts | – |
| H9 Identität je Hub | Neue Profile bekommen eine eigene Geräteidentität. Bestehende bleiben | `K/DeviceStore.kt`, `K/HarwConnection.kt:1278` und `5268`, `R/identity.rs` | – | Zweiter Hub sieht eine andere Kennung. Der erste kennt das Handy weiter | zwei Profile |
| H10 Nur für Bekannte | Restricted discovery neu prüfen, dann als Zusatz | `harw-onion/Cargo.toml`, `harw-onion/src/server/mod.rs`, `harw-onion/src/client/` | arti-Update, H5 | Bekanntes Gerät findet die Adresse, unbekanntes bekommt schon keine Antwort von Tor | beide Fälle |

**Reihenfolge:** H1 bis H4, H7a und H8 können neben den S-Paketen laufen, sie veröffentlichen am Handy nichts Neues. H9 ist
unabhängig und sollte vor dem ersten zweiten Hub fertig sein.

**Zu messen in H5 und H6:** Zeit bis `published`, Zeit bis zur gelungenen Probe, Akku je Stunde mit und ohne eigene Adresse,
Speicherbedarf des zweiten Tor-Clients, Erreichbarkeit im Schlaf mit und ohne Akku-Ausnahme. Vorschlag **[neu]**: Kostet
„dauerhaft“ über Nacht mehr als 5 Prozentpunkte zusätzlich, bieten wir es nicht an.

### 8.1 Überschneidungen

| Arbeit | Berührung | Regel |
| --- | --- | --- |
| #180 | Geräteanfragen und Endpunkt-Diagnose (`26-owner-approvals.md`, `21-unified-endpoint-control-and-diagnostics.md`) | wir hängen uns an die Liste der Anfragen, bauen keine zweite. Auch **kein zweites Geräteverzeichnis**: Kommt das gemeinsame aus E2, zeigt es unsere Angaben mit an. Das Buch aus 5.2 hält nur Adresse und Bestätigung |
| #181 | Bereich „Devices“ in den einfachen Einstellungen | H6 und H8 liefern den Inhalt, #181 verlinkt ihn |
| #183 | `harw-onion/src/client/retry.rs`, `harw-cli/src/cli/settings.rs`, `harw-tui/` laut `docs/planning/pr183-coordination.md` | diese Dateien nicht ohne Absprache. H8 meldet neue TUI-Dateien vorher an |
| #182, #184 | Inhalt nicht oder nicht im Einzelnen geprüft | vor S2, S3, H2 und H6 mit dem Stand abgleichen |
| #185 | restliche Arbeit aus #180, schon in dieser Codebasis | vor jedem Paket neu zusammenführen |
| Handy-Freigabe auf Anfrage | `AccessRequestsScreen.kt` (N11), Nachrichten (N12) in `phone-access-requests-and-tools.md` | N12 reicht für H7a und H7b nicht: Stufe 1 sind Werkzeuge für Agenten, ein bestimmtes Telefon kommt erst in Stufe 2. H7a baut den Typ für Geräte. Vorher absprechen, damit Stufe 2 denselben benutzt. ADB läuft nie über die eigene Adresse |
| Werkzeugrechte | „Aufgaben ausführen“ | welche Werkzeuge ein Gerät benutzen darf, regelt nur diese Arbeit. Hier kein eigenes Verzeichnis |

## 9. Offene Entscheidungen

1. **Erst die Serververbindung (S1 bis S6), dann die eigene Adresse?** Empfehlung: ja. Preis: Die eigene Adresse kommt
   später. Gewinn: Jeder merkt die Verbesserung, auch wer den Schalter nie anfasst.
2. **Darf ein Handy ohne Server noch 24 Stunden lang Anrufe annehmen?** Empfehlung: ja, nur Nachrichten und nur von
   ausgewählten Geräten. Kürzer ist sicherer nach einem Verlust. Länger hilft bei einem langen Ausfall des Servers.
3. **Soll das Handy sich bei jedem neuen Server als anderes Gerät zeigen (H9)?** Empfehlung: ja, für neue Server. Preis: Du
   siehst je Server eine andere Kennung.
4. **Reicht „eigene Domain“ als Onion-Adresse?** Empfehlung: ja. Eine gewöhnliche Domain würde die IP-Adresse des Handys
   zeigen und in vielen Netzen nicht funktionieren (3.3).
5. **Willst du direkte Nachrichten zwischen deinen Geräten, auch wenn der Server aus ist (H7b)?** Empfehlung: ja, aber als
   Letztes. Preis: Es ist der größte Teil der Arbeit. Bei Nein hat die eigene Adresse keine Aufgabe, und wir bauen H3 bis H6
   nicht.
6. **Reicht es, die eigene Adresse nach einem Umzug des Hubs neu zu bestätigen (5.5)?** Empfehlung: ja. Ein Umzug ist selten.
7. **Darf der Name des zweiten Programms aus 3.5 hier stehen?** Bis zur Antwort steht er nicht da.

## 10. Quellen, gelesen am 2026-12-26

- **Android:** [DOZE] https://developer.android.com/training/monitoring-device-state/doze-standby · [FGS-TYP] https://developer.android.com/develop/background-work/services/fgs/service-types · [FGS-BG] https://developer.android.com/develop/background-work/services/fgs/restrictions-bg-start · [FGS-ZEIT] https://developer.android.com/develop/background-work/services/fgs/timeout · [FGS-STOPP] https://developer.android.com/develop/background-work/services/fgs/handle-user-stopping · [A15] https://developer.android.com/about/versions/15/behavior-changes-15 · [ENERGIE] https://developer.android.com/topic/performance/power/power-details · [EXIT] https://developer.android.com/reference/android/app/ApplicationExitInfo · [NETZ] https://developer.android.com/develop/connectivity/network-ops/reading-network-state
- **Tor:** [TOR-HS] https://community.torproject.org/onion-services/overview/ · [TOR-OPSEC] https://community.torproject.org/onion-services/advanced/opsec/ · [TOR-CA] https://community.torproject.org/onion-services/advanced/client-auth/ · [ARTI] https://gitlab.torproject.org/tpo/core/arti/-/blob/main/CHANGELOG.md, Abschnitt 1.7.0. Dazu der Quelltext der Pakete `arti-client` und `tor-hsservice`, je 0.48.0, von https://crates.io
- **Gewöhnliche Domains:** [RFC6598] https://www.rfc-editor.org/rfc/rfc6598 · [RFC2136] https://www.rfc-editor.org/rfc/rfc2136 · [CT] https://letsencrypt.org/docs/ct-logs/
