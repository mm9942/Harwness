# Modelle verwalten

Sie verwalten Modelle je Anbieter im Chat (`/models`) oder in der Kommandozeile (`harw
model`, auch `harw models`). Änderungen gelten nur im aktiven Profil. Modelldateien im
Home-Ordner bleiben unangetastet, weil alle Profile sie nutzen.

## Modelle anzeigen und hinzufügen

```bash
harw model list
harw model add claude-api/claude-haiku-5-5
```

Ohne Angabe bei `add` öffnet sich die Auswahl. Sonst geben Sie Anbieter und genaue ID
an, auch wenn ein Scan das Modell nicht meldet. Im Chat sehen und ergänzen Sie Modelle so:

```text
/models manage
/models add claude-api/claude-haiku-5-5
```

## Eigene Werte ändern

Eigene Werte haben Vorrang vor dem, was der Anbieter meldet. Ein Scan ändert sie nicht.

```text
/models manage edit claude-api/claude-opus-5-5 --name Opus%20fuer%20den%20Alltag --context 400000
/models manage edit claude-api/claude-opus-5-5 --image auto --confirm <prüfsumme>
```

Freien Text wie bei `--name` schreiben Sie prozentkodiert (`%20` für ein Leerzeichen).
`--image`, `--tools` und `--reasoning` nehmen `yes`, `no` oder `auto` (Ihr Wert entfällt).

## Vorschau und Bestätigung

`/models manage …` und `/models remove` ändern nicht sofort. Die **Vorschau** nennt jede
betroffene Datei, jeden Hinderungsgrund und eine Prüfsumme. Erst `/models manage …` mit
`--confirm <prüfsumme>` ändert etwas. Stimmt die Prüfsumme nicht mehr, wird nichts
geändert. `/models remove` nennt den Befehl zum Anwenden. `/models add` wirkt ohne
Vorschau.

## Die Ansicht `/models manage`

`/models manage` öffnet die Modellverwaltung im Terminal. Solange sie offen ist, gehen alle
Tasten an diese Ansicht. Eingereihte Befehle warten, solange eine Ansicht offen ist. Es läuft
immer nur eine Anfrage. Während sie läuft, steht „Warte auf die Antwort…“ unten, und neue
Aktionen werden nicht angenommen.

Die Liste:

- `↑` und `↓` (oder `k` und `j`) wählen ein Modell. `Bild↑` und `Bild↓` blättern. `Pos1`
  und `Ende` springen an den Anfang und das Ende.
- `←` und `→` wechseln den Anbieter. Ab 120 Spalten Breite wechselt `Tab` zwischen
  Anbieter- und Modellliste.
- `/` startet die Suche. `Enter` beendet das Tippen und behält den Filter. `Esc` löscht
  die Suche. Ohne Suche schließt `Esc` die Ansicht.
- `Enter` öffnet das Formular für das gewählte Modell. `n` legt ein neues Modell beim
  gewählten Anbieter an.
- `Leertaste` blendet ein Modell aus oder wieder ein. `f` setzt oder löscht den Favoriten.
- `Umschalt`+`↑` und `Umschalt`+`↓` verschieben das Modell in seiner Gruppe (Favoriten
  oder übrige).
- `g` markiert die neuen Modelle eines Anbieters als gesehen. Gibt es keine, passiert
  nichts.
- `v` wechselt die Sichtbarkeitsregel des Anbieters. `T` setzt das Testmodell des
  Anbieters.
- `t` testet das gewählte Modell. Siehe unten.
- `Entf` fragt die Vorschau zum Entfernen an. Wird das Modell noch verwendet, zeigt die
  Ansicht stattdessen die Verwendungen.
- `p` öffnet die Zusammenstellungen.
- `F5` lädt die Liste neu.

**Änderungen prüfen.** Eine Änderung zeigt zuerst den Plan unter „Änderung prüfen“. Sie
lesen ihn mit `↑`, `↓`, `Bild↑`, `Bild↓` und `Pos1`. `Enter` wendet ihn erst an, wenn Sie
das Ende des Plans gesehen haben. `Esc` verwirft den Plan, dann ändert sich nichts. Ein
blockierter Plan lässt sich nicht anwenden.

Direkte Änderungen wenden ohne Rückfrage an: `Leertaste`, `f`, `Umschalt`+Pfeile und `g`.
Das gilt nur, wenn die Vorschau nichts blockiert. Blockiert sie, zeigt die Ansicht den
Plan, und er lässt sich nicht anwenden. Alle anderen Änderungen zeigen den Plan zuerst.

**Formular** (`Enter` auf einem Modell oder `n`): `Tab` und `↓` gehen zum nächsten Feld,
`↑` und `Umschalt`+`Tab` zum vorigen. Bei Feldern mit Auswahl wählen `←`, `→` oder
`Leertaste`. Ein unverändertes Feld wird nicht geschickt. Ein geleertes Feld und `auto`
setzen den eigenen Wert zurück. `Enter` prüft die Eingaben und zeigt den Plan. `Esc`
verlässt das Formular. Ein Plan, der noch unterwegs ist, wird verworfen.

**Modell testen** (`t`): Die Ansicht fragt zuerst „Modell testen“. `y` oder `Enter` schickt
eine kurze Testanfrage. `n` oder `Esc` bricht ab. Ein Test kann Geld kosten, darum fragt
die Ansicht vorher. Das Ergebnis steht in einem eigenen Fenster. `Esc` oder `Enter` schließt es.

**Zusammenstellungen** (`p`): `↑` und `↓` wählen eine Zusammenstellung. `Enter` oder `u`
verwendet sie. `s` speichert den aktuellen Stand unter einem Namen. `Tab` wechselt zur
Bezeichnung, `Enter` legt sie an. `d` oder `Entf` löscht. `y` bestätigt das Löschen, `n`
oder `Esc` bricht ab. `q` oder `Esc` bringt Sie zur Modellliste zurück. Ist `model-prefs.toml`
nicht lesbar, lässt sich nichts verwenden, speichern oder löschen. Eine einzelne abgelehnte
oder unbrauchbare Zusammenstellung lässt sich nicht verwenden.

Hat eine Änderung keine klare Antwort, sendet harw sie nicht noch einmal. Die Ansicht lädt
dann nur den aktuellen Stand neu. Gespeicherte Änderungen gelten ab der nächsten Sitzung.

## Ausblenden oder entfernen

- **Ausblenden** verbirgt das Modell in Listen und Auswahlfenstern. Es ändert nur
  `model-prefs.toml`. Mit dem genauen Namen bleibt es nutzbar. Ein benutztes Modell lässt
  sich ausblenden. Es bleibt dann sichtbar, und die Übersicht markiert es als „benutzt“.
- **Entfernen** löscht die Modelldatei und die eigenen Werte. Der Eintrag in der Liste des
  Anbieters fällt weg.

```text
/models manage hide claude-api/claude-opus-4-6 --confirm <prüfsumme>
/models manage show claude-api/claude-opus-4-6 --confirm <prüfsumme>
```

`hide` blendet aus, `show` zeigt das Modell wieder. Entfernen:

```bash
harw model remove claude-api/claude-opus-4-6
```

Die Kommandozeile zeigt bei `remove` die Vorschau und fragt `Entfernen? [j/N]`. Mit
`--dry-run` bleibt es bei der Vorschau, mit `--yes` entfällt die Frage. Ohne Terminal und
ohne `--yes` wird nichts entfernt.

## Benutzte Modelle

Ein Modell, das eine Rolle, eine interne Stelle, eine Zusammenstellung, das Testmodell
oder einen Agenten nutzt, lässt sich nicht entfernen. Das gilt auch mit `--confirm`. Die
Vorschau nennt die Verwendungen. Wählen Sie dort ein anderes Modell, etwa mit
`/models set`, oder blenden Sie das Modell aus. Mit `--replace` nennen Sie ein
Ersatzmodell. Harw schreibt dann nur die Rollen im Profil um. Bleibt eine Verwendung,
bleibt das Modell.

```text
/models manage remove claude-api/claude-opus-4-6 --replace claude-api/claude-sonnet-5
```

Das ist die Vorschau. Zum Anwenden hängen Sie `--confirm <prüfsumme>` an. Andere Profile
und laufende Prozesse prüft harw nicht sicher.

## Die leere Liste eines Anbieters

Die Liste `models` in `providers/<name>.toml` ist die Zulassungsliste.

- Eine **leere** Liste heißt: alle Modelle sind erlaubt. Deshalb schreibt harw nie eine
  leere Liste. Der letzte Eintrag bleibt immer stehen, auch mit `--prune`.
- Ist `model-prefs.toml` defekt, warnt harw und läuft weiter. Änderungen an dieser Datei
  lehnt es ab, bis sie repariert ist.

## Neue Modelle nach einem Scan

```bash
harw model scan claude-api
harw model scan claude-api --prune
```

- Neue Modelle erscheinen mit dem Vermerk **neu**. Sie folgen Ihrer Sichtbarkeitsregel.
  Bei der Regel `only` bleiben sie ausgeblendet.
- Der Vermerk verschwindet, sobald Sie das Modell bearbeiten, wieder zeigen, ausblenden
  oder als Favorit setzen. Nur ansehen ändert nichts.
- Eine leere oder gefilterte Antwort heißt nicht, dass Modelle fehlen.
- Ohne `--prune` entfernt ein Scan nichts. Mit `--prune` entfernt er nicht mehr gemeldete
  Modelle. Benutzte Modelle bleiben.

Von Hand entfernte Modelle kommen beim Scan nicht zurück. `harw model add` oder im Chat
`/models add` nimmt sie wieder auf.

## Zusammenstellungen (Presets)

Eine Zusammenstellung speichert die Modelle aller Rollen als Satz, etwa für einen
Testlauf.

```text
/models manage preset save test --label Test --confirm <prüfsumme>
/models manage preset use test --confirm <prüfsumme>
/models manage preset delete test --confirm <prüfsumme>
```

- Alle drei zeigen ohne `--confirm` nur die Vorschau, jeder mit eigener Prüfsumme.
- `preset save` speichert den aktuellen Stand aus Home und Profil.
- Nach `preset use` gelten die neuen Modelle ab der nächsten Sitzung.
- Agenten, DoD-Triage und persönliche UIAs bleiben unverändert. Die Vorschau nennt sie.

## Von einem anderen Gerät und das Sprachmodell

- Ein Entfernen von einem anderen Gerät, etwa vom Handy, wird abgelehnt. Ändern Sie die
  Modellliste am Rechner, auf dem harw läuft.
- Das Sprachmodell kann seine Modellwahl nicht verändern, auch nicht die seiner
  Unteragenten. `/models` ist nur für Sie in der Oberfläche (TUI).
- Änderungen an der Modellliste wirken ab der nächsten Sitzung.

## Ein Modell ausprobieren

```bash
harw model test claude-api/claude-haiku-5-5
```

Das schickt genau eine kurze Anfrage und kann wenig Geld kosten. Im Chat geht dasselbe mit
`/models manage test claude-api/claude-haiku-5-5`, aber nicht von einem anderen Gerät.

## Alles in der Kommandozeile

```bash
harw model info claude-api/claude-opus-5-5
harw model edit claude-api/claude-opus-5-5 --name "Opus für den Alltag"
harw model hide claude-api/claude-opus-4-6
harw model unhide claude-api/claude-opus-4-6
harw model seen claude-api
harw model visibility claude-api except claude-opus-4-6
harw model favorite claude-api/claude-opus-5-5
harw model move claude-api/claude-opus-5-5 1
harw model preset use test
```

Diese Befehle wirken sofort. `harw model list`, `info` und die Änderungen verstehen auch
`--json`.
