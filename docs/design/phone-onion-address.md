# Eigene Adresse für das Handy: Vergleich, Zielbild und Arbeitspakete

> Status: Entwurf, nichts Neues davon ist gebaut · Stand: 2026-12-26 · Codebasis: `fab72b5b`

„Eigene Adresse“ heißt hier: eine eigene Onion-Adresse des Handys im Tor-Netz. „Hub“ ist der Server mit Gateway und
Geräteliste. **[neu]** markiert neue Fachregeln und Zahlen. Sie sind Vorschläge und brauchen vor dem Bauen Zustimmung.
Bestehende Regeln ändert dieser Entwurf nicht. „Ungemessen“ heißt: Es gibt keinen Messwert. „Ungeprüft“ heißt: nicht belegt.
Quellen stehen in Abschnitt 10. Kürzel für lange Pfade: `K/` = `mobile/android/app/src/main/kotlin/dev/harw/mobile/`, `R/` =
`mobile/rust/src/`.

## 1. Kurz für die Eigentümerin

**Was es schon gibt.** Dein Handy ruft den Server über dessen Onion-Adresse an. Dafür braucht das Handy keine eigene Adresse.
Ist die Verbindung da, gehen Nachrichten in beide Richtungen. Eine eigene Adresse am Handy gibt es heute nur für einen
Sonderfall: wenn das Handy selbst Hub werden soll.

**Was besser ist.** Für dich und deinen Server ist „nur anrufen“ die bessere Wahl. Eine eigene Adresse macht diese Verbindung
nicht schneller und nicht stabiler. Sie kostet zusätzlich Akku. Und sie weckt ein schlafendes Handy nicht auf.

**Wann eine eigene Adresse hilft.** Wenn ein anderes deiner Geräte das Handy erreichen soll, während der Server aus ist. Oder
wenn das Handy selbst Hub werden soll.

**Was sich ändert.**
1. Zuerst wird die Verbindung zum Server zuverlässiger. Heute gibt die App nach einem Abriss im Hintergrund irgendwann auf.
2. Danach bekommt die App einen Schalter „Eigene Adresse“. **Ab Werk ist er aus.** Wer ihn nie anfasst, merkt nichts davon.
3. Der Hub zeigt für jedes Gerät, wofür es da ist, was es darf und ob es gerade erreichbar ist.

**Was du einstellen kannst.**

| Einstellung | Auswahl | Ab Werk |
| --- | --- | --- |
| Eigene Adresse | aus · nur bei offener App · zeitweise · dauerhaft | aus |
| Wofür ist dieses Gerät da? | nur Bedienung, dazu auf Wunsch weitere Aufgaben (Abschnitt 6) | nur Bedienung |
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
| Nach einem Abriss höchstens 8 Versuche, beim ersten Verbinden 2 zusätzliche | `R/core.rs:115-117`, `3338-3355` | gebaut, Test vorhanden (`R/core.rs:7083`) |
| Wartezeit 250 ms, verdoppelt bis 30 s, 20 % Streuung | `harw-session-remote/src/reconnect.rs:25-33` | gebaut |
| Tote Verbindung erkennen: alle 10 s prüfen, nach 60 s Stille gilt sie als tot | `R/core.rs:95-98`, `3445-3475` | gebaut |
| Netz wieder da: Wartezeit abbrechen oder nach Fehler neu starten | `R/core.rs:256-268`, `816-842` | gebaut, Tests vorhanden (`R/core.rs:7015-7080`) |
| Dienst im Vordergrund mit Meldung | `K/HarwConnectionService.kt:271-278` | gebaut |
| Wiederkommen nach Neustart des Handys und nach Update der App | `K/ConnectionBootReceiver.kt:13-36` | gebaut |
| Bei offener App nach einem Fehler alle 20 s neu versuchen | `K/MainActivity.kt:1369-1383` | gebaut |
| Alle 30 Minuten nachsehen, wenn keine Verbindung steht, nur für bestimmte Hinweise | `K/AccessRequestCheckJob.kt:26-30`, `73-84` | gebaut |
| Abnahme am echten Handy: 10 Kaltstarts und 5 Netzwechsel | `docs/planning/101-onion-edge-adapter/ANDROID-TOR-GATEWAY-RECOVERY.md`, Phase D | **nur geplant**, kein Beleg gefunden |

**Der Server erreicht das Handy schon heute**, solange die Verbindung steht. Beispiel: Bei der Ferndiagnose holt sich das
Handy Aufträge über seine eigene Verbindung ab (`R/core/endpoint.rs`, `harw-node-listener/src/endpoint.rs:1-4`).

### 2.2 Das Handy als Hub-Kandidat

| Teil | Fundstelle | Stand |
| --- | --- | --- |
| Im App-Paket enthalten: `android-vpn`, `fleet-hub-publisher` | `mobile/scripts/build-native:20`, `mobile/rust/Cargo.toml:34` | gebaut |
| Dienst binden und starten | `R/fleet_hub_publisher.rs:62-138` | gebaut |
| Eigene Onion-Adresse anlegen, merken und wiederfinden | `R/fleet_hub_publisher/local_identity.rs:95-201` | gebaut, Tests vorhanden |
| Eigene Schlüssel der Rolle, getrennt vom Geräteschlüssel | `R/fleet_hub_custody.rs:171-215`, `K/PlatformKeystore.kt:68-142` | gebaut, Tests vorhanden |
| Adresse signiert wechseln, alte läuft 10 Minuten aus | `R/fleet_hub_publisher/rotation.rs`, `owner/address.rs:34` | gebaut, Tests vorhanden |
| Start nur aus der sichtbaren App, kein eigener Neustart nach Prozessende oder Reboot | `K/FleetHubRoleService.kt:74-86`, `248-275` | gebaut, Test vorhanden (`FleetRoleLaunchGateTest.kt`) |
| Netzwechsel beendet die Veröffentlichung, danach neu starten | `R/fleet_hub_publisher/owner.rs:1233-1251` | so gewollt |

**Was die Rolle voraussetzt:**
- **Harw-VPN muss nicht laufen.** Nur die Baufunktion `android-vpn` muss im Paket sein. Der Dienst nutzt das normale geprüfte
  Netz oder, wenn das VPN läuft, dessen geschützten Weg (`R/fleet_hub_publisher/network.rs:16-26`).
- Vorbereitete Rollenschlüssel und ein Ursprungsdokument des bisherigen Hubs (`owner.rs:110-179`).
- Eine Bestätigung der Eigentümerin am Handy (`owner.rs:868-947`) und eine gültige Rolle vom bisherigen Hub. Fehlt sie oder
  wird sie entzogen, endet der Dienst (`owner.rs:1267-1307`).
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
| Stufen `observer`, `operator`, `maintainer`, `owner` | `harw-types/src/principal.rs:42` | gebaut |
| Ende einer Rolle, in eigener Datei neben der Geräteliste | `harw-node-listener/src/identity/role_terms.rs:1-27` | gebaut |
| Anfrage stellen, ansehen, mit Prüfsumme entscheiden | `harw-protocol/src/device_access.rs:151`, `450-501` | gebaut |
| Fleet-Rollen `Worker` und `HubCandidate` mit eigener Knotenadresse | `harw-cloud/harw-cloud-gateway/src/fleet/machine.rs:64-140` | gebaut, nur im Fleet |
| Offene Verbindungen mit Gerät und Beginn | `harw-protocol/src/session_wire.rs:1844-1857` | gebaut |
| Erreichbarkeit eines Diagnose-Endpunkts | `harw-protocol/src/endpoint.rs:219-237`, `517-535` | gebaut, nur Diagnose |
| Adresse eines normalen Geräts, Aufgaben eines Geräts | – | **fehlt** |

## 3. Vergleich

### 3.1 Die vier Wege

- **A Nur anrufen (heute).** Das Handy wählt die Onion-Adresse des Servers.
- **B Eigene Adresse am Handy.** Zusätzlich zu A. Der Server oder ein eigenes Gerät kann das Handy anwählen.
- **C Handy zu Handy ohne Server.** Beide Handys haben B und wählen sich gegenseitig an.
- **D Alles über den Hub.** Jedes Handy nutzt nur A. Der Hub reicht Nachrichten zwischen ihnen weiter.

| Merkmal | A Nur anrufen | B Eigene Adresse | C Ohne Server | D Über den Hub |
| --- | --- | --- | --- | --- |
| Zuverlässigkeit | hängt an einem Server, der immer an ist | dazu muss das Handy wach und im Netz sein | beide Handys müssen gleichzeitig wach sein | wie A; der Hub kann für ein schlafendes Handy aufheben (Nachrichten: geplant, N12) |
| Zeit bis zur Verbindung | ungemessen; die Fristen aus 2.1 ergeben zusammen höchstens 330 s je Versuch | ungemessen; dazu kommt das Veröffentlichen | ungemessen; wie B auf beiden Seiten | wie A; steht die Verbindung schon, entfällt die Anwahl |
| Akku | ein Tor-Client, ungemessen | mehr: der Dienst hält eigene Wege ins Tor-Netz offen [TOR-HS], ungemessen | wie B auf beiden Handys | wie A |
| Android im Hintergrund | Verbindung kann im Schlaf abreißen, das Handy meldet sich danach selbst | Anrufe scheitern im Schlaf, niemand kann es wecken | wie B, doppelt | wie A |
| Angriffsfläche | kein Eingang am Handy | ein Eingang; jeder mit der Adresse kann anklopfen | ein Eingang auf beiden Seiten | kein Eingang am Handy |
| Was andere erfahren | der Server sieht über Onion keine IP-Adresse, auf dem direkten Weg schon | wer die Adresse kennt, sieht online und offline [TOR-OPSEC] | die Handys sehen sich gegenseitig online | der Hub sieht, wer wem wann schreibt |
| Bedienaufwand | einmal koppeln | koppeln, einschalten, bestätigen | dazu die Anrufer wählen | einmal koppeln |

### 3.2 Was Android vorgibt

| Thema | Regel laut Android-Doku | Folge |
| --- | --- | --- |
| Schlaf (Doze) | Ohne Strom, still und mit dunklem Bildschirm: kein Netz für Apps, Wake Locks wirken nicht. Dazwischen kurze Wartungsfenster, immer seltener [DOZE] | Eine eigene Adresse ist im Schlaf nicht verlässlich erreichbar. Ob ein Vordergrunddienst ausgenommen ist, sagt die Seite nicht: messen |
| Akku-Ausnahme | Ausgenommene Apps dürfen auch im Schlaf ins Netz. Direkt danach fragen darf eine App laut Play-Regeln nur in engen Fällen [DOZE] | Wir öffnen nur die Einstellungen |
| Vordergrunddienst | `specialUse` ist für Zwecke ohne eigene Art, der Zweck muss angegeben sein [FGS-TYP]. 6 Stunden Höchstzeit nennt die Doku nur für `dataSync` und `mediaProcessing` [FGS-ZEIT] | „Dauerhaft“ ist möglich |
| Neustart | Danach darf eine App einen Vordergrunddienst starten [FGS-BG]. `specialUse` steht nicht auf der Liste der verbotenen Arten [A15] | „Dauerhaft“ kann wiederkommen |
| Stopp-Knopf | Ab Android 13 beendet er die ganze App, ohne ihr Bescheid zu geben [FGS-STOPP] | Der Hub erfährt davon nichts |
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

### 3.4 Empfehlung

| Du willst … | Nimm |
| --- | --- |
| dein Handy mit deinem Server nutzen | **A**. Das ist die Vorgabe und bleibt immer dabei |
| Nachrichten zwischen deinen Geräten | **D**. Der Hub hebt sie auf, wenn ein Handy gerade schläft (geplant, N12) |
| ein Handy erreichen, während der Server aus ist | **B** oder **C**, zeitweise |
| das Handy selbst als Hub benutzen | die vorhandene Rolle Hub-Kandidat |

## 4. Zielbild: die eigene Adresse

### 4.1 Grundregeln, alle **[neu]**

1. **Ab Werk aus.** Kein Update, kein Hub und kein anderes Gerät kann sie einschalten. Das geht nur am Handy selbst.
2. **Der Server geht vor.** Baut die App gerade die Verbindung zum Server auf, startet die eigene Adresse erst danach,
   spätestens nach 3 Minuten. Fehler der eigenen Adresse beenden nie die Verbindung zum Server.
3. **Eine Adresse ist kein Recht.** Jeder Anruf durchläuft alle Prüfungen aus 4.5.
4. **Eine Adresse je Hub.** Gleichzeitig aktiv ist höchstens eine, dazu wie bisher die Adresse eines Hub-Kandidaten.
5. **Kein ADB, keine Shell, keine Dateien** über diese Adresse. Was dort geht, steht in Abschnitt 6.

### 4.2 Schlüssel und Ablage

| Was | Regel |
| --- | --- |
| Onion-Schlüssel | je Hub ein eigener. Bleibt im Tor-Verzeichnis, wird nie ausgelesen (`harw-onion/src/lib.rs:18-19`) |
| Anrufschlüssel **[neu]** | je Hub ein eigener ML-DSA-65-Schlüssel. Er weist das Handy beim Anruf aus und muss vom Geräteschlüssel verschieden sein, wie bei der Hub-Rolle (`fleet_hub_custody.rs:205-213`) |
| Kennung **[neu]** | `phone-addr-` und 32 Hex-Zeichen aus dem Anrufschlüssel. Kein Gerätename |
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
unterschreibt den Wechsel mit seinem Anrufschlüssel und einer höheren Nummer. Bleibt der Anrufschlüssel gleich, sehen die
Besitzergeräte nur einen Hinweis. Ein neuer Anrufschlüssel braucht eine neue Bestätigung. Die alte Adresse läuft 10 Minuten
aus, wie beim Hub-Kandidaten. „Alte sofort abschalten“ ist wählbar.

### 4.4 Laufzeiten, alle **[neu]**

| Laufzeit | Verhalten | Meldung |
| --- | --- | --- |
| Nur bei offener App | endet 60 Sekunden, nachdem die App nicht mehr sichtbar ist | keine |
| Zeitweise | 1 Stunde · 8 Stunden · eigene Zeit bis 24 Stunden. Endet auch beim Neustart des Handys | „Erreichbar bis 18:30“ mit „Stopp“ |
| Dauerhaft | bis du sie ausschaltest. Kommt nach einem Neustart wieder | „Eigene Adresse aktiv“ mit „Stopp“ |

„Dauerhaft“ zeigt vorher ehrlich an: „Dein Handy kann im Schlaf trotzdem unerreichbar sein.“ Daneben steht ein Knopf zu den
Akku-Einstellungen von Android. Die App fragt nicht direkt nach der Ausnahme.

### 4.5 Jeder Anruf wird geprüft

In dieser Reihenfolge. Scheitert ein Schritt, schließt das Handy die Verbindung ohne Begründung. Am Handy steht nur eine Zahl
abgewiesener Anrufe, keine Adresse.

1. **Schlüssel:** Geräte weisen sich mit ihrem Geräteschlüssel aus, der Hub mit seinem gekoppelten Serverschlüssel. Er muss
   in der Liste stehen. Unbekannte werden abgewiesen, bevor das Handy selbst unterschreibt
   (`harw-node-transport/src/identity.rs:111-118`).
2. **Gerät:** nicht widerrufen, gleicher Mandant, vom Besitzergerät als Anrufer ausgewählt.
3. **Rolle:** noch nicht beendet und hoch genug für die Aufgabe (Abschnitt 6).
4. **Freigabe:** Die Aufgabe ist am Handy eingeschaltet **und** im Hub bestätigt.
5. **Frische [neu]:** Die Liste vom Hub ist höchstens 24 Stunden alt. Danach weist das Handy alle ab, bis es wieder Kontakt
   zum Hub hatte. So wirkt ein Widerruf spätestens nach einem Tag, auch ohne Server.

**Grenzen für den Eingang [neu]:** 4 Verbindungswege, 2 Ströme je Weg, 4 Ströme insgesamt. Der Server erlaubt 64, 8 und 64
(`harw-onion/src/server/mod.rs:75-85`). Nach 10 abgewiesenen Anrufen in 10 Minuten macht der Eingang 10 Minuten Pause.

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
| Neustart des Handys | „dauerhaft“ kommt wieder, sobald das Handy einmal entsperrt ist. Andere Laufzeiten sind beendet |
| Netzwechsel | der Dienst endet und startet im neuen Netz selbst neu **[neu]**. Die Adresse bleibt gleich. Wartezeiten 5 s, dann verdoppelt bis 5 Minuten |
| Flugmodus, kein Netz | „Pausiert: kein Netz“. Weiter, sobald das Netz wieder da ist |
| Harw-VPN geht an oder aus | wie Netzwechsel. Der Dienst nutzt den geschützten Weg des VPN |
| Anderes VPN aktiv | „Pausiert: Ein anderes VPN ist aktiv“. Die Netzbeobachtung lässt nur echte Netze zu (`K/FleetPublisherNetworks.kt:100-103`) |
| Handy schläft | Anrufe scheitern. Der Hub zeigt „zuletzt erreicht um …“, nie „offline“ als Tatsache |
| App vom Menschen gestoppt | alles endet, auch „dauerhaft“. Beim nächsten Öffnen fragt die App, ob es weitergehen soll |
| Ende nicht bestätigt | „Neustart der App nötig“ (`TEARDOWN`). Kein zweiter Dienst mit derselben Adresse |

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
  Anrufschlüssel unterschreibt Hub, Mandant, Gerät, Adresse, Nummer und eine frische Zufallszahl des Hubs.
- **Probeanruf:** Der Hub wählt die Adresse und prüft den Anrufschlüssel. Er tut das bei der Meldung, auf Knopfdruck und
  höchstens alle 10 Minuten **[neu]**. Er fragt nicht dauernd nach, das kostet Akku.
- **Bestätigen** darf nur ein Gerät der Stufe `owner`. Das Handy bestätigt sich nicht selbst. Gibt es nur dieses eine
  Besitzergerät, bestätigst du mit `harw device address confirm` am Server.
- Der Hub kann Aufgaben **einschränken, nie hinzufügen**. Mehr geht nur mit einer neuen Meldung vom Handy.

### 5.2 Eigene Methode, eigene Datei

- Neue Methode `device.address_v1` mit Funktion `device_address_v1` in `harw-protocol/src/device_address.rs`. Die Typen von
  `device.access_v1` lehnen unbekannte Felder ab. Eine Erweiterung dort würde ältere Geräte stören.
- Befehle: `report`, `withdraw`, `list`, `review`, `decide`, `restrict`, `remove`, `probe`, `callers`.
- Datei `device-addresses-v1.json` neben `device-access-v1.json` (`harw-cli/src/device_access/ledger.rs:34`). Die Geräteliste
  `node-devices.conf` bleibt unverändert. Ältere Gateways lesen sie weiter.
- Fehlt die Datei oder ist sie beschädigt, gilt: keine Adresse, keine Aufgabe. Anmelden und Rollen gehen normal weiter.
- **Felder je Gerät:** `device` und `device_key` (Abdruck aus der Geräteliste), `address`, `call_key`, `generation`,
  `offered` und `confirmed` (Aufgaben), `callers` (höchstens 16 **[neu]**), `state` (`waiting`, `active`, `off`, `stale`),
  `reported_at`, `verified_at`.
- **Feste Fehlercodes [neu]:** `NOT_CONFIRMED`, `OWNER_REQUIRED`, `CHANGED`, `OLD_GENERATION`, `BAD_PROOF`, `TOO_MANY`,
  `STALE`, `NO_NETWORK`, `OTHER_VPN`, `KEY_LOST`, `TEARDOWN`, `BUSY`. Eigener Fehlertyp je Crate, ohne freien Text. Adressen
  stehen in keinem Protokoll, höchstens gekürzt über `OnionLocator::redacted`.

### 5.3 Ändern, widerrufen, verlieren

| Lage | Was geschieht |
| --- | --- |
| Aufgaben oder Anrufer ändern | ansehen, mit Prüfsumme bestätigen. Hat sich etwas geändert, kommt `CHANGED` und nichts passiert |
| Gerät widerrufen (`harw device revoke`) | der Eintrag wird im selben Schritt entfernt. Das Gerät verschwindet auch als Anrufer bei allen anderen |
| Handy verloren | Gerät widerrufen. Andere Geräte erfahren es beim nächsten Abgleich, spätestens nach 24 Stunden gilt ihre Liste nicht mehr |
| Gerät neu angemeldet | anderer Schlüssel, also alter Eintrag ungültig. Neu melden, neu bestätigen |
| Veraltet **[neu]** | 7 Tage weder Meldung noch gelungene Probe: `stale`. Der Hub gibt die Adresse nicht mehr heraus. Die nächste Meldung macht sie wieder gültig |
| Profil am Handy gelöscht | Schlüssel und Adresse dieses Hubs werden gelöscht. Vorher ein Versuch, sich abzumelden |

### 5.4 Zwei Hubs

Je Hub gibt es eigenen Onion-Schlüssel, Anrufschlüssel, Kennung und Verzeichnis. Keiner erfährt die Adresse beim anderen.

- **Das reicht allein nicht.** Heute hat die App eine Geräteidentität für alle Profile (`K/DeviceStore.kt:60`,
  `R/identity.rs:63`). Zwei Hubs, die sich absprechen, erkennen das Handy daran. Erst H9 gibt jedem neuen Hub eine eigene.
- **Was auch dann bleibt:** Gehen zwei Adressen immer zugleich an und aus, verraten das die Zeiten. Deshalb ist nur eine zur
  selben Zeit aktiv. Ein sicherer Schutz gegen zusammenarbeitende Hubs ist das nicht.

## 6. Wofür ist dieses Gerät da?

### 6.1 Drei Fragen, drei Antworten

| Frage | Wer antwortet | Beispiel |
| --- | --- | --- |
| **Was kann es?** | das Gerät selbst, je nach App-Fassung | „Nachrichten empfangen“ |
| **Was darf es?** | der Hub, aus Rolle, Ende und Freigabe | „bis 12. Januar“ |
| **Ist es gerade erreichbar?** | der Hub, nur aus eigener Beobachtung | „verbunden seit 09:12“ |

Die drei Angaben stehen immer getrennt. Keine wird aus einer anderen geraten. Fehlt eine, steht dort „unbekannt“.

### 6.2 Auswahl und vorhandene Rechte

| Aufgabe | Bedeutet | Vorhandenes Recht | Braucht eigene Adresse | Stand |
| --- | --- | --- | --- | --- |
| Nur Bedienung | Du bedienst von hier aus den Server | Stufe des Geräts (`PermissionTier`) | nein | gebaut |
| Erreichbar für Nachrichten | Ausgewählte Geräte schicken Texte, auch ohne Server | Anrufer mindestens `operator` **[neu]** | ja | geplant, H7 |
| Erreichbar für meine anderen Geräte | Ausgewählte Geräte sehen Stand und Diagnose | Anrufer `owner` und stehende Freigabe `StandingGrant` (`harw-protocol/src/endpoint.rs:406`) | nur ohne Server | über den Hub gebaut; direkt ist nicht Teil dieser Pakete |
| Aufgaben ausführen | Der Hub darf dem Gerät Arbeit geben | Fleet-Rolle `Worker` | eigene der Rolle | am Handy **nicht** gebaut; ausgegraut |
| Hub-Kandidat | Das Gerät kann den Hub übernehmen | Fleet-Rolle `HubCandidate` | eigene der Rolle | gebaut, bleibt im Bildschirm „Fleet-Hub“ |

- Es gibt **kein zweites Rechtesystem**. Die Auswahl kann ein Recht nur ausblenden, nie geben. Es gilt immer das Kleinste aus
  Können, Auswahl am Handy, Bestätigung im Hub und Rolle.
- `Worker` und `HubCandidate` zeigt der Hub nur an, wenn sie im Fleet wirklich erteilt sind.
- **Eine Nachricht ist Auskunft, nie eine Freigabe.** Das gilt wie in `phone-access-requests-and-tools.md`, Abschnitt 6.

### 6.3 In der App

Einstellungen → „Dieses Gerät“, gleich unter „Verbindung“ (`K/SettingsHub.kt:277`).

```
┌ Dieses Gerät ───────────────────────────────┐
│ Verbunden mit deinem Server   seit 09:12    │
│ Wofür ist dieses Gerät da?                  │
│  [x] Nur Bedienung            immer an      │
│  [ ] Erreichbar für Nachrichten             │
│  [ ] Erreichbar für meine anderen Geräte    │
│  [–] Aufgaben ausführen  geht hier nicht    │
│  [–] Hub-Kandidat        → Fleet-Hub        │
│ Eigene Adresse                Aus         > │
└─────────────────────────────────────────────┘
```

Schaltest du „Nachrichten“ ein und die Adresse ist aus, fragt die App: „Dafür braucht dein Handy eine eigene Adresse. Sie
kostet etwas Akku. Mit deinem Server funktioniert alles auch ohne sie.“ Knöpfe: „Nicht jetzt“ (vorausgewählt), „Einrichten“.

Karte auf dem Besitzergerät, in der vorhandenen Liste der Anfragen: „**Tablet** möchte erreichbar sein für: Nachrichten.
Probeanruf gelungen um 10:04. Wer darf anrufen? [ ] Handy [ ] Laptop“. Kein Gerät ist vorausgewählt.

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

L1 bis L5 sind im Quelltext gelesen, nicht am Gerät nachgestellt.

| Nr. | Lücke | Fundstelle | Was du merkst |
| --- | --- | --- | --- |
| L1 | Nach 8 erfolglosen Versuchen endet die Verbindung und mit ihr der Dienst im Vordergrund. Die Pausen dazwischen sind zusammen nur rund 62 s, dazu kommen die Anwahlen | `R/core.rs:115`, `3338-3355`; `K/HarwConnectionService.kt:319-341` | War der Server kurz weg, bleibt das Handy im Hintergrund getrennt, bis das Netz wechselt oder du die App öffnest |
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
| S3 Nicht aufgeben | Nach den 8 schnellen Versuchen langsam weiter: alle 5, dann alle 15 Minuten **[neu]**. Nur bei automatischer Verbindung, nie nach Widerruf oder Trennen von Hand. Meldung „Server gerade nicht erreichbar“ mit „Jetzt versuchen“ | `R/core.rs`, `K/HarwConnectionService.kt`, `K/HarwConnection.kt` | S2 | Server 20 Minuten aus, dann an: Der Chat kommt ohne Zutun zurück | dasselbe, Bildschirm aus |
| S4 Netzwechsel | Bei stehender Verbindung sofort eine Probe mit 10 s Frist **[neu]**, sonst neu verbinden. Eine Anwahl aus dem alten Netz abbrechen und neu beginnen | `R/core.rs`, `R/core/route.rs`, `K/HarwConnection.kt` | S2 | WLAN aus während eines Chats: Die nächste Nachricht geht durch und erscheint genau einmal | 5 Wechsel WLAN und Mobilfunk |
| S5 Verbindung prüfen | Seite mit Ampel: automatisch verbinden, Meldungen erlaubt, Akku-Ausnahme, letzter Kontakt, letzter Fehler | `K/ConnectionScreen.kt`, neu `K/ConnectionCheck.kt`, Texte in vier Sprachen | S2 | Akku-Sparen an: Die Seite sagt es, bevor etwas abreißt | Sparen an und aus |
| S6 Abnahme | Messung aus S1 wiederholen und vergleichen | `mobile/PHONE-TEST.md`, Recovery-Dokument | S3-S5 | – | volle Tabelle aus Phase D |

**Die Pakete aus Abschnitt 8, die am Handy etwas veröffentlichen, beginnen erst nach S6.**

## 8. Arbeitspakete für die eigene Adresse

Jedes Paket bringt seine Tests mit. Neue Crates sind nicht nötig. Eigene Fehlertypen mit festen Codes, kein `anyhow`,
`thiserror`, `unwrap` oder `panic`.

| Paket | Inhalt | Dateien | Braucht | Test: was ein Mensch merkt, wenn es bricht | Prüfung am echten Handy |
| --- | --- | --- | --- | --- | --- |
| H1 Datentypen | Befehle, Antworten, Felder, Grenzen, Beweis als feste Bytes, Prüfsumme, Codes aus 5.2 | neu `harw-protocol/src/device_address.rs`; Zeile in `lib.rs` | – | Älteres Handy an neuem Hub: Es verbindet sich weiter normal | altes App-Paket gegen neuen Hub |
| H2 Buch im Hub | Datei, Regeln aus 5, Entfernen beim Widerruf, Einhängen in Host und Anschlüsse, Probeanruf | neu `harw-cli/src/device_address.rs`, `device_address/{ledger,probe,tests}.rs`, `harw-session-host/src/host/device_address.rs`; Zeilen in `harw-protocol/src/session_port.rs`, `harw-session-ws/src/dispatch.rs`, `harw-session-remote/src/port.rs`, `harw-session-host/src/host.rs`, `harw-cli/src/session_serve_remote.rs` | H1 | Gerät widerrufen: Es verschwindet sofort aus Liste und Anrufern. Datei beschädigt: Anmelden geht weiter, Adressen stehen auf „keine“ | – |
| H3 Schlüssel am Handy | Anrufschlüssel und Onion-Adresse je Profil, Löschen mit dem Profil | neu `R/device_address/{mod,custody,identity,error}.rs`; `K/WrappedKeyDomain.kt`, `K/PlatformKeystore.kt`, `K/DeviceStore.kt` | H1 | App neu gestartet: dieselbe Adresse. Schlüssel weg: klare Meldung statt heimlich neuer Adresse | Neustart, Keystore-Eintrag löschen |
| H4 Netz teilen | Eine Netzbeobachtung für mehrere Dienste, je Dienst eigener `role_lease`. Verhalten des Hub-Kandidaten bleibt gleich | `R/fleet_hub_publisher/network.rs`, `K/FleetPublisherNetworks.kt`, `K/FleetHubRoleService.kt` | – | Hub-Kandidat und eigene Adresse zugleich: Stoppst du die eine, läuft die andere weiter | beides starten, einzeln stoppen |
| H5 Dienst am Handy | Veröffentlichen, Neustart nach Netzwechsel, Prüfungen und Grenzen aus 4.5, Zustände aus 4.7. Annahme direkt über `serve_io_fn` (`harw-node-transport/src/server.rs:363`), ohne die Gateway-Annahme | neu `R/device_address/{publisher,intake,supervisor}.rs`; `mobile/rust/Cargo.toml` (Funktion `device-address`), `mobile/scripts/build-native` | H1, H3, H4, S6 | Fremdes Gerät mit richtiger Adresse kommt nicht hinein. Netzwechsel: gleiche Adresse, wieder erreichbar. Serververbindung bleibt dabei bestehen | WLAN zu Mobilfunk, Harw-VPN an und aus, anderes VPN |
| H6 App | „Dieses Gerät“, Einrichten, Laufzeiten, Meldung, Wiederkommen nach Neustart, Karte für Besitzergeräte | neu `R/core/device_address.rs` (Befehle an den Hub), `K/DeviceAddressService.kt`, `K/DeviceScreen.kt`; `K/SettingsHub.kt`, `K/ConnectionBootReceiver.kt`, `K/AccessRequestsScreen.kt`, `AndroidManifest.xml`, Texte in vier Sprachen | H2, H5 | Schalter nie berührt: kein Dienst, keine Meldung, kein Schlüssel angelegt. „1 Stunde“ endet nach 1 Stunde. Nach Neustart kommt nur „dauerhaft“ wieder | Neustart, Stopp in der App-Liste, eine Nacht mit `dumpsys deviceidle` [DOZE] |
| H7 Nachrichten direkt | Anwählen eines eigenen Geräts. Erst über den Hub, direkt nur, wenn der Hub nicht antwortet. Gleiche Kennung auf beiden Wegen, damit nichts doppelt ankommt | neu `R/device_address/caller.rs`; Nachrichtentyp aus N12 (`harw-protocol/src/peers.rs`) | H5, H6, N12 | Server aus, beide Handys wach: Nachricht kommt einmal an. Server an: ebenfalls genau einmal | zwei Handys, Server stoppen |
| H8 CLI und TUI | Befehle und Spalten aus 6.4, Ansicht `/devices` | `harw-cli/src/cli/node.rs`, `harw-cli/src/device_cmd.rs`, neu `device_cmd/address.rs`; neu `harw-tui/src/devices_view.rs`, `harw-tui/src/app/access_prompt.rs`; `docs/cli.md` | H2 | Tabelle zeigt bei unbekanntem Stand „unbekannt“, nie „nein“. Vorschau ohne `--confirm` ändert nichts | – |
| H9 Identität je Hub | Neue Profile bekommen eine eigene Geräteidentität. Bestehende bleiben | `K/DeviceStore.kt`, `K/HarwConnection.kt:1278` und `5268`, `R/identity.rs` | – | Zweiter Hub sieht eine andere Kennung. Der erste kennt das Handy weiter | zwei Profile |
| H10 Nur für Bekannte | Restricted discovery neu prüfen, dann als Zusatz | `harw-onion/Cargo.toml`, `harw-onion/src/server/mod.rs`, `harw-onion/src/client/` | arti-Update, H5 | Bekanntes Gerät findet die Adresse, unbekanntes bekommt schon keine Antwort von Tor | beide Fälle |

**Reihenfolge:** H1 bis H4 und H8 können neben den S-Paketen laufen, sie veröffentlichen am Handy nichts Neues. H9 ist
unabhängig und sollte vor dem ersten zweiten Hub fertig sein.

**Zu messen in H5 und H6:** Zeit bis `published`, Zeit bis zur gelungenen Probe, Akku je Stunde mit und ohne eigene Adresse,
Erreichbarkeit im Schlaf mit und ohne Akku-Ausnahme. Vorschlag **[neu]**: Kostet „dauerhaft“ über Nacht mehr als 5
Prozentpunkte zusätzlich, bieten wir es nicht an.

### 8.1 Überschneidungen

| Arbeit | Berührung | Regel |
| --- | --- | --- |
| #180 | Geräteanfragen und Endpunkt-Diagnose (`26-owner-approvals.md`, `21-unified-endpoint-control-and-diagnostics.md`) | wir hängen uns an die Liste der Anfragen, bauen keine zweite |
| #181 | Bereich „Devices“ in den einfachen Einstellungen | H6 und H8 liefern den Inhalt, #181 verlinkt ihn |
| #183 | `harw-onion/src/client/retry.rs`, `harw-cli/src/cli/settings.rs`, `harw-tui/` laut `docs/planning/pr183-coordination.md` | diese Dateien nicht ohne Absprache. H8 meldet neue TUI-Dateien vorher an |
| #182, #184 | Inhalt nicht oder nicht im Einzelnen geprüft | vor S2, S3, H2 und H6 mit dem Stand abgleichen |
| #185 | restliche Arbeit aus #180, schon in dieser Codebasis | vor jedem Paket neu zusammenführen |
| Handy-Freigabe auf Anfrage | `AccessRequestsScreen.kt` (N11), Nachrichten (N12) in `phone-access-requests-and-tools.md` | N12 zuerst, H7 nutzt dessen Typ. ADB läuft nie über die eigene Adresse |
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

## 10. Quellen, gelesen am 2026-12-26

- **Android:** [DOZE] https://developer.android.com/training/monitoring-device-state/doze-standby · [FGS-TYP] https://developer.android.com/develop/background-work/services/fgs/service-types · [FGS-BG] https://developer.android.com/develop/background-work/services/fgs/restrictions-bg-start · [FGS-ZEIT] https://developer.android.com/develop/background-work/services/fgs/timeout · [FGS-STOPP] https://developer.android.com/develop/background-work/services/fgs/handle-user-stopping · [A15] https://developer.android.com/about/versions/15/behavior-changes-15 · [NETZ] https://developer.android.com/develop/connectivity/network-ops/reading-network-state
- **Tor:** [TOR-HS] https://community.torproject.org/onion-services/overview/ · [TOR-OPSEC] https://community.torproject.org/onion-services/advanced/opsec/ · [TOR-CA] https://community.torproject.org/onion-services/advanced/client-auth/ · [ARTI] https://gitlab.torproject.org/tpo/core/arti/-/blob/main/CHANGELOG.md, Abschnitt 1.7.0. Dazu der Quelltext der Pakete `arti-client` und `tor-hsservice`, je 0.48.0, von https://crates.io
- **Gewöhnliche Domains:** [RFC6598] https://www.rfc-editor.org/rfc/rfc6598 · [RFC2136] https://www.rfc-editor.org/rfc/rfc2136 · [CT] https://letsencrypt.org/docs/ct-logs/
