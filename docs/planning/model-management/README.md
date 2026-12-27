# Modellverwaltung je Anbieter

> Status: Entwurf, nichts davon ist umgesetzt.
> Grundlage: Code auf `fab72b5b`, Version 0.11.0. Nur gelesen, nicht ausgeführt.
> "Unbestätigt" heißt: im Code nicht nachgewiesen, vor der Umsetzung prüfen.

## Kurzfassung

- Modelle lassen sich je Anbieter hinzufügen, bearbeiten und entfernen. Eigene Werte überleben jeden Scan und wirken auch in der gesendeten Anfrage.
- Sichtbarkeit wird eine eigene Einstellung. Ausblenden löscht und sperrt nichts.
- Eigene Werte, Sichtbarkeit, Testmodell und Zusammenstellungen stehen in **einer neuen Datei** je Profil: `model-prefs.toml`. Die alten Dateien behalten ihr Format.
- Ein Modell wird immer durch **Anbieter und Modell-ID** bestimmt.
- Lesen und Prüfen liegt in `harw-config`, Ändern in `harw-ops`. CLI, TUI, Web und die Gateway-Ansicht der App rufen dasselbe auf. Die **lokalen** Modelle der App bleiben bei ihrer eigenen Verwaltung.
- Zuerst kommen Löschschutz und Scan, danach die Oberflächen.

## 1. Was heute stört

| Nr. | Problem | Beleg |
|---|---|---|
| 1 | Zwei Listen: `provider list` zählt `models` in `providers/<name>.toml`, `model list` zählt die Dateien in `models/`. Ein Scan füllt nur die zweite. Daher 5 gegen 18. | `harw-cli/src/settings.rs:369`, `harw-cli/src/models.rs:361`, `:426` |
| 2 | Entfernen löscht `models/<id>.toml` nur nach ID. Es prüft weder Anbieter noch Benutzung. Der Fehler steht an **zwei** Stellen. | `harw-cli/src/models.rs:806`, `harw-ops/src/models.rs:1837` |
| 3 | Dasselbe Modell bei zwei Anbietern kollidiert im Dateinamen **und** im Speicher. | `harw-cli/src/models.rs:1173`, `harw-config/src/discovery.rs:1766` |
| 4 | Ein Scan schreibt die Datei neu. Name, Alias, Denkstufe, Bild-Angabe, `rate_limit`, `prompt_caching` und `stream` gehen verloren. Erhalten bleiben nur ein engeres `max_tokens` sowie Kontext und Werkzeug-Angabe, wenn der Anbieter dazu nichts meldet. | `harw-cli/src/models.rs:1099-1165` |
| 5 | `scan --free-only --prune` hält bezahlte Modelle für verschwunden und kann sie entfernen. | `harw-cli/src/models.rs:475-496` |
| 6 | Meldet ein Anbieter null Modelle, schreibt der Scan Katalogmodelle in die Zulassungsliste. Bewusst entfernte Modelle kommen so zurück. | `harw-cli/src/models.rs:492`, `:740` |
| 7 | Von Hand anlegen und bearbeiten geht nicht. Hinzufügen verlangt einen vorhandenen Katalogeintrag. | `harw-ops/src/models.rs:1766` |
| 8 | `provider remove` löscht die Anbieterdatei ohne Prüfung der Benutzung. Fehlt der Anbieter von `default_provider`, nimmt der Start das alphabetisch erste nutzbare Modell und meldet das nur im Log. | `harw-cli/src/settings.rs:557`, `harw-ops/src/provider.rs:2872`, `harw-runtime/src/model.rs:211`, `:658` |
| 9 | Eine Warnzeile je fehlender Modelldatei, auch für ausgeschaltete Anbieter. | `harw-config/src/discovery.rs:280`, `harw-runtime/src/config.rs:389` |
| 10 | Abkündigungen gelten nur für den Anbieternamen `anthropic`, nicht für `claude-api`. | `harw-model-catalog/src/lifecycle.rs:375` |
| 11 | `harw model` lehnt `--json` ab. | `harw-cli/src/lib.rs:1010` |
| 12 | `harw model default <id>` setzt nur `default_model`. Der alte `default_provider` bleibt stehen. | `harw-cli/src/models.rs:1406` |
| 13 | Im Verlauf stehen `provider_id` und `model_id` als `null`, wenn die Sitzung keine ausdrückliche Wahl trägt. | `harw-core/src/turn_loop/mod.rs:4681`; genauer Weg unbestätigt |

**Wichtig:** `models` in der Anbieterdatei hat zwei weitere Wirkungen. Sie darf deshalb **nicht** zur Sichtbarkeitsliste werden.

- Sie ist die Zulassungsliste für Worker. **Leer heißt "alles erlaubt"** (`harw-runtime/src/deployment/network/worker/model.rs:60`, `harw-cli/src/gateway/embedded/worker_launch.rs:238`).
- Ihr erster Eintrag ist das Vorgabemodell des Clients für jeden Anbieter außer dem Standardanbieter (`harw-provider-http/src/lib.rs:899-917`). Wie oft es ohne eigene Modellwahl benutzt wird, ist unbestätigt.

## 2. Datenmodell

### 2.1 Vier getrennte Dinge

| Frage | Ort | Wer schreibt |
|---|---|---|
| Was meldet der Anbieter? | `models/*.toml` (wie heute) | Scan, Einrichtung |
| Was dürfen Worker benutzen? | `models` in `providers/<name>.toml` (wie heute) | Einrichtung, Hinzufügen, Entfernen, `scan --prune` |
| Was habe ich selbst festgelegt? | `model-prefs.toml` (neu) | Bearbeiten, Zeigen, Ausblenden |
| Welche Rolle nutzt welches Modell? | `config.toml` (wie heute) | Rollenwahl, Zusammenstellung |

### 2.2 Neue Datei `profiles/<profil>/model-prefs.toml`

```toml
version = 1

[[provider]]
name = "claude-api"
visibility = "except"               # all | only | except
models = ["claude-opus-4-6"]        # Liste zur Regel "only" oder "except"
favorites = ["claude-opus-5-5"]     # stehen zuerst, in dieser Reihenfolge
order = ["claude-sonnet-5"]         # danach diese, der Rest alphabetisch
new = ["claude-haiku-5-5"]          # vom Scan neu gefunden, noch nicht angesehen
test_model = "claude-haiku-4-5"

# Nur selbst gesetzte Felder. Was fehlt, kommt aus Scan oder Katalog.
[[model]]
provider = "claude-api"
id = "claude-opus-5-5"
name = "Opus für den Alltag"
aliases = ["opus"]
context_window = 400000
max_tokens = 32000
image_input = true
tool_calling = true
reasoning = true
default_reasoning_effort = "high"

[[preset]]
name = "test"
label = "Test"

[preset.values]
default_provider = "claude-api"
default_model = "claude-haiku-4-5"
"internal_models.explorer" = { provider = "claude-api", model = "claude-haiku-4-5" }
"uia_worker_models.uia_writer" = "claude-api/claude-haiku-4-5"
```

Zusammenstellungen:

- Rollen entstehen aus Home, Profil und freigegebenem Projekt. Gespeichert wird der wirksame Stand aus **Home und Profil**. Geerbte Home-Werte werden also mitgespeichert. Projektwerte nicht, sie gelten nur in diesem Projekt.
- Umschalten schreibt nur in die `config.toml` des Profils. Ein in der Zusammenstellung fehlender Schlüssel wird dort entfernt. Danach gilt ein Home-Wert, sonst die Vorgabe. Bei eingerichtetem OpenRouter kann das für interne Stellen dessen Standardmodell sein (`harw-config/src/internal_models.rs:414`).
- Speichern und Umschalten zeigen deshalb vorher **je Rolle das wirksame Modell und seine Herkunft**: Zusammenstellung, Home, Projekt oder Vorgabe. Überdeckt das aktuelle Projekt einen Wert, steht das dabei.
- Erlaubt sind nur: `default_provider`, `default_model`, `uia_provider`, `uia_model`, `uia_worker_model`, `uia_worker_models.*`, `internal_models.*`, `session.title_model`, `reasoning.*`. Alles andere wird abgelehnt.
- Nicht umgeschaltet werden `[dod.triage]`, Modelle in Agentendefinitionen und Routen persönlicher UIAs. Sie sind Freigaben oder Agentenverträge, keine Rollenwahl. Die Ausgabe nennt sie, damit kein teures Modell unbemerkt aktiv bleibt.

### 2.3 Vorrang der Werte

1. eigener Wert
2. gemeldeter Wert aus der Modelldatei
3. eingebauter Katalog
4. unbekannt

- Fähigkeiten sind in der Anzeige dreiwertig: ja, nein, **unbekannt**.
- Ein altes `false` bei `reasoning`, `vision`, `streaming`, `tool_use`, `json_mode` gilt als unbekannt. Nur `tool_calling = false` und `image_input = false` gelten als echtes Nein. So wirkt es heute schon.
- Unbekannt wird nie als Nein gespeichert.

### 2.4 Wann ist ein Modell sichtbar?

```text
sichtbar = Regel erlaubt es  ODER  es wird benutzt  ODER  es ist gerade aktiv
```

- Ein sichtbares Modell, das die Regel eigentlich ausblendet, trägt den Vermerk "sichtbar, weil benutzt".
- Neue Modelle folgen der Regel und tragen zusätzlich "neu". Bei `only` bleiben sie ausgeblendet und werden gezählt: "3 neue".
- "Neu" verschwindet, sobald das Modell bearbeitet, gezeigt, ausgeblendet oder als Favorit gesetzt wird, oder ausdrücklich mit `harw model seen` oder Taste `g`. Bloßes Anzeigen ändert nichts.
- Sichtbarkeit wirkt nur auf Listen und Auswahlfenster. Die Namensauflösung kennt sie nicht. Ein ausgeblendetes Modell bleibt mit genauem Namen nutzbar.

### 2.5 Dateinamen

- Neue Dateien heißen `<anbieter>@<modell>.toml`. Beide Teile werden wie heute kodiert. Das Zeichen `@` wird darin zu `%40`, der Trenner ist also eindeutig.
- Alte Dateien `<id>.toml` und die Namen der App werden weiter gelesen und nicht umbenannt.
- Wem eine Datei gehört, entscheiden immer die Felder `provider` und `id` darin, nie der Dateiname.

### 2.6 Abwärtsverträglichkeit

- **Ohne `model-prefs.toml` bleibt alles sichtbar, wie heute.**
- `ModelToml`, `ProviderToml` und `config.toml` bekommen keine neuen Felder. Sie lehnen Unbekanntes ab, eine ältere Version könnte sonst nicht mehr starten.
- Ältere Versionen lesen die neue Datei nicht. Dort fehlen dann eigene Werte und Sichtbarkeit, der Rest läuft. Dass sie die unbekannte Datei folgenlos übergehen, ist aus der Ladelogik geschlossen und noch zu testen.
- Die Datei wird nur aus Home und aktivem Profil gelesen, nie aus einem Repository.
- Ist sie defekt, startet harw trotzdem mit einer Warnung. Schreiben wird dann abgelehnt, damit nichts verloren geht.
- Ein Scan ändert in alten Dateien nur noch Kontext, Ausgabegrenze und Werkzeug-Angabe, und zwar nach den heutigen Regeln: Gemeldeter Kontext und gemeldete Werkzeug-Angabe gelten, bei der Ausgabegrenze gilt die kleinere Zahl. Der Scan nennt jede geänderte Zahl. Wer dauerhaft abweichen will, setzt einen eigenen Wert.

## 3. Gemeinsame Logik

### 3.1 `harw-config`: laden, zusammenführen, prüfen

```rust
// model_prefs.rs (neu)
pub struct ModelRef { pub provider: String, pub id: String }
pub struct ModelPrefs { /* provider, model, preset */ }
impl ModelPrefs {
    pub fn parse(document: &str) -> ConfigResult<Self>;
    pub fn validate(&self) -> ConfigResult<()>;
}
pub fn is_visible(rule: &ProviderPrefs, id: &str, used: bool, active: bool) -> bool;

// model_index.rs (neu)
pub struct ModelEntry {
    pub effective: ModelToml,       // mit eigenen Werten
    pub reported: ModelToml,        // wie in der Datei
    pub own_fields: BTreeSet<ModelField>,
    pub file: Option<PathBuf>,
}
impl ResolvedConfig {
    pub fn find_model(&self, target: &ModelRef) -> Option<&ModelToml>;
    pub fn models_of(&self, provider: &str) -> Vec<&ModelToml>;
}
pub fn model_file_name(target: &ModelRef) -> String;

// model_usage.rs (neu)
pub enum ModelUse {
    Role(ModelRole), UiaWorker(String), DodTriage, FastModel, Agent(String),
    ProviderList(String), Preset(String), TestModel, PersonalUia, LiveSession,
}
/// Verweise, die `harw-config` nicht selbst kennt.
pub struct ExternalUse { pub usage: ModelUse, pub provider: Option<String>, pub model: String }
pub fn model_uses(config: &ResolvedConfig, external: &[ExternalUse], target: &ModelRef) -> Vec<ModelUse>;

// role_presets.rs (neu)
pub struct RoleLayers<'a> { pub home: &'a str, pub profile: &'a str }  // config.toml-Inhalte
pub fn capture_preset(layers: RoleLayers<'_>, name: &str, label: Option<&str>) -> ConfigResult<RolePreset>;
pub fn preset_effect(config: &ResolvedConfig, layers: RoleLayers<'_>, preset: &RolePreset) -> ConfigResult<Vec<RoleEffect>>;
pub fn write_preset(writer: &mut ConfigWriter, preset: &RolePreset) -> ConfigResult<()>;
```

- `ResolvedConfig` bekommt `model_index: BTreeMap<ModelRef, ModelEntry>` und `model_prefs: ModelPrefs`. Damit sind Zusammenstellungen und Testmodelle für `model_uses` sichtbar.
- **Eigene Werte werden schon beim Laden auch in die alte Map `models` eingerechnet.** Client, Budgets und Laufzeit lesen diese Map. So wirken `image_input`, `tool_calling`, Alias, Kontext und Denkstufe sofort. Schlüssel und Format bleiben gleich, und bei gleicher ID gewinnt dort weiter der zuletzt gelesene Eintrag.
- Nur der Fall "zwei Anbieter, eine ID" braucht den Index. Dafür stellen die Pakete 2, 4, 6, 12, 15 und 16 ihre Stellen auf `find_model` und `models_of` um. Beide fallen auf `models` mit passendem Anbieter zurück. Das hilft Tests, die nur die alte Map füllen.
- `external` füllt `harw-ops`: Agentendefinitionen (`[models]` mit `provider`, `model`, `fallbacks`) über `ConfigAgents::from_config` (`harw-registry-defaults/src/config_agents.rs:360`), die laufende Auswahl aus `SharedSessionController`. `harw-config` kennt beides nicht (`harw-config/src/discovery.rs:74`).
- Routen persönlicher UIAs (`harw-session-host/src/uia_catalog.rs:113`) kennt auch `harw-ops` nicht. `harw-cli` meldet einen Dienst `ModelUseSource` im `OpContext` an. Wie dieser alle Einträge aufzählt, ist unbestätigt.
- Lässt sich eine Quelle nicht lesen, wird nicht gelöscht, sondern der Grund genannt.
- Bei Verweisen ohne Anbieter (Agenten, alte Einträge) zählt im Zweifel **jedes** Modell mit dieser ID oder diesem Alias als benutzt.

### 3.2 `harw-ops`: planen und anwenden

```rust
// model_admin/mod.rs (neu)
pub enum ModelChange {
    Add { target: ModelRef, values: OwnValues },
    Edit { target: ModelRef, values: OwnValues, reset: BTreeSet<ModelField> },
    Remove { target: ModelRef },
    Show { provider: String, models: Vec<String> },
    Hide { provider: String, models: Vec<String> },
    MarkSeen { provider: String, models: Vec<String> },   // leer: alle
    SetRule { provider: String, rule: VisibilityRule },
    Favorite { target: ModelRef, on: bool },
    Move { target: ModelRef, position: usize },
    SetTestModel { target: ModelRef },
    Scan { provider: String, reported: Vec<DiscoveredModel>, prune: bool },
    SavePreset { name: String, label: Option<String> },
    UsePreset { name: String },
    DeletePreset { name: String },
}
pub enum Blocked {
    Used(ModelUse), LastAllowed, HomeLayer, NotLoggedIn(String), Unreadable(String),
}
pub struct ChangePlan {
    pub change: ModelChange,
    pub steps: Vec<PlanStep>,       // was sich ändert, je Datei
    pub blocked_by: Vec<Blocked>,   // nicht leer: Anwenden verboten
    pub warnings: Vec<String>,
    pub digest: String,
}
pub fn view(ctx: &OpContext, provider: Option<&str>, all: bool) -> Result<AdminView, OpError>;
pub fn plan(ctx: &OpContext, change: ModelChange) -> Result<ChangePlan, OpError>;
pub fn apply(ctx: &OpContext, plan: &ChangePlan) -> Result<OpOutput, OpError>;
pub fn provider_uses(ctx: &OpContext, provider: &str) -> Result<Vec<ModelUse>, OpError>;
pub async fn test_model(ctx: &OpContext, target: &ModelRef) -> Result<ModelTestResult, OpError>;
```

`apply` läuft immer gleich ab (Vorbild: `apply_profile_uia_change`, `harw-ops/src/models.rs:1427`):

1. Alle betroffenen Dateien mit `ConfigWriter::open_locked` sperren. Feste Reihenfolge: `config.toml`, Anbieterdatei, Modelldatei, `model-prefs.toml`. Beim Löschen wird `config.toml` mitgesperrt, damit niemand das Modell in diesem Moment einer Rolle zuweist.
2. Unter der Sperre neu lesen und neu planen. Anderer `digest`: abbrechen.
3. Jeden neuen Inhalt als `ProviderToml`, `ModelToml`, `ModelPrefs` oder Gesamtkonfiguration prüfen. `ConfigWriter::save` prüft nur `[permissions]` (`harw-config/src/writer.rs:322`), das reicht nicht.
4. Speichern. Beim Löschen zuerst den Listeneintrag, dann die Modelldatei, zuletzt die eigenen Werte. Bricht es dazwischen ab, bleibt ein harmloser Rest und nie ein Verweis ins Leere.
5. `LiveConfig` aktualisieren, damit offene Ansichten den neuen Stand zeigen.

Mehrere Dateien lassen sich nicht in einem Schritt speichern. Bei einem Teilfehler nennt die Meldung, was schon gespeichert ist. Der Befehl darf wiederholt werden.

### 3.3 Verhalten im Einzelnen

- **Ebene:** Geändert wird nur das aktive Profil. Steht ein Anbieter nur in Home, gehen Bearbeiten, Ausblenden und Reihenfolge, weil sie in `model-prefs.toml` liegen. Änderungen an seiner Zulassungsliste werden wie heute abgelehnt (`harw-ops/src/models.rs:1700`). `open_locked` legt bei fehlender Datei ein leeres Dokument an, deshalb prüft `plan` das vorher.
- **Hinzufügen:** legt bei Bedarf die Modelldatei an. Hat der Anbieter eine nicht leere Zulassungsliste, kommt das Modell ans **Ende**, sonst lehnen Worker es ab. Eine leere Liste bleibt leer.
- **Entfernen:** behält die Reihenfolge der Liste. Fällt der erste Eintrag weg, nennt die Vorschau das neue Vorgabemodell des Anbieters. Der letzte Eintrag lässt sich nicht entfernen (Schutzregel 5).
- **Entfernen und Scan:** Meldet der Anbieter ein entferntes Modell weiter, nimmt ein Scan es nicht wieder auf, sondern nennt es nur. Dafür bleibt in `model-prefs.toml` ein Eintrag ohne eigene Werte stehen. Ausdrückliches Hinzufügen holt das Modell zurück. Die Vorschau sagt das.
- **Scan mit null Modellen:** ändert keine Datei. Katalogmodelle werden nur als Vorschlag genannt.
- **Standardmodell:** `harw model default` nimmt `<anbieter>/<modell>` und setzt beide Schlüssel zusammen. Eine ID allein gilt nur, wenn sie eindeutig ist, sonst kommt ein Fehler mit den möglichen Paaren.
- **Testen:** eine sehr kurze echte Anfrage mit Zeitgrenze, nur auf ausdrücklichen Befehl, sie kann Geld kosten. Ohne Angabe gilt das Testmodell des Anbieters. Ist keines gesetzt, wird nicht geraten, sondern danach gefragt.
- **Slash-Befehl:** keine neue Operation. `/models manage` öffnet in der TUI die Ansicht, `/models manage <aktion> …` führt eine Änderung aus. Ohne Zusatz zeigen `/models`, `/models list` und `/models show` weiter die **Rollen**, mit dem Hinweis "Modelle verwalten: /models manage". `/models add` und `/models remove` bleiben und rufen die neue Logik auf. Freie Texte werden als `%XX` übergeben, weil entfernte Befehlszeilen keine Anführungszeichen erlauben.

## 4. CLI

`harw model` und `harw models` bleiben gleichwertig. Alle Unterbefehle ohne Auswahlfenster können `--json`, auch `scan`, `roles`, `image`, `internal`, `default` und `catalog`.

| Befehl | Zweck |
|---|---|
| `harw model list [anbieter] [--all]` | sichtbare Modelle, mit `--all` auch ausgeblendete |
| `harw model add <a/m> [--name …] [--context …]` | hinzufügen, auch von Hand |
| `harw model edit <a/m> [--name …] [--alias …] [--context …] [--max-output …] [--image yes\|no\|auto] [--tools …] [--reasoning …] [--effort …]` | eigene Werte setzen, `auto` nimmt sie zurück |
| `harw model remove <a/m> [--yes] [--dry-run]` | Vorschau, dann entfernen |
| `harw model hide <a/m>…`, `harw model unhide <a/m>…` | ausblenden, wieder zeigen |
| `harw model seen <anbieter> [modelle…]` | "neu" zurücknehmen |
| `harw model visibility <anbieter> all\|only\|except [modelle…]` | Regel setzen |
| `harw model favorite <a/m> [--off]`, `harw model move <a/m> <platz>` | Favorit, Reihenfolge |
| `harw model test <anbieter>[/<modell>] [--set-default]` | testen, Testmodell merken |
| `harw model preset list` | Zusammenstellungen auflisten |
| `harw model preset show\|use\|delete <name>`, `… save <name> [--label …]` | Wirkung je Rolle ansehen, umschalten, löschen, speichern |

`harw model add` ohne Ziel öffnet weiter die Auswahl. Einen Befehl `harw model show` gibt es bewusst nicht, weil `/models show` die Rollen zeigt. Rollen zeigt `harw model roles`.

```text
$ harw model list claude-api
claude-api   angemeldet   16 von 18 sichtbar, 1 neu
  MODELL              NAME                 KONTEXT  BILD  DENKEN  WERKZEUGE  HINWEIS
* claude-opus-5-5     Opus für den Alltag  400k     ja    ja      ja         benutzt: Orchestrator
  claude-sonnet-5     -                    1M       ja    ja      ja
  claude-haiku-5-5    -                    1M       ja    ja      ja         neu
  ...
2 ausgeblendet. Alle zeigen: harw model list claude-api --all
```

```text
$ harw model remove claude-api/claude-opus-4-6
Vorschau: claude-api/claude-opus-4-6 entfernen
  providers/claude-api.toml   Eintrag aus "models" entfernen
  models/claude-opus-4-6.toml Datei löschen
  model-prefs.toml            eigene Werte löschen (Name, Alias)
Hinweis: Ein Scan nimmt das Modell nicht wieder auf, ausdrückliches Hinzufügen schon.
Entfernen? [j/N]
```

```text
$ harw model remove claude-api/claude-opus-5-5 --yes
Nicht entfernt: claude-api/claude-opus-5-5 wird noch benutzt.
  Orchestrator (default_model)
  Zusammenstellung "alltag"
Zuerst dort ein anderes Modell wählen oder das Modell nur ausblenden.
```

```text
$ harw model remove claude-api/claude-opus-5-5 --dry-run --json
{"ok":false,"action":"remove","provider":"claude-api","model":"claude-opus-5-5",
 "applied":false,"blocked_by":[{"kind":"role","name":"orchestrator"},
 {"kind":"preset","name":"alltag"}],"steps":[]}
```

```text
$ harw model preset use test
Zusammenstellung "test" aktiv. 6 Rollen geändert, gilt ab der nächsten Sitzung.
  Sitzungstitel: lokal/klein (aus Home, nicht aus der Zusammenstellung)
Nicht umgeschaltet: DoD-Triage (claude-api/claude-opus-5-5)
Zurück: harw model preset use alltag
```

- Ohne Terminal und ohne `--yes` wird nie gelöscht. `--yes` überspringt die Frage, nicht die Schutzregeln.
- Rückgabewerte: `0` erledigt, `1` Fehler, `2` falscher Aufruf, `3` durch Schutzregel abgelehnt, `4` Datei gerade gesperrt. Ob `3` und `4` in harw schon anders belegt sind, ist zu prüfen.
- Bei `--json` steht genau ein JSON-Dokument auf stdout, Hinweise stehen auf stderr.
- `scan` meldet einen Fehler, wenn ein Anbieter scheitert. Heute endet er trotzdem mit Erfolg.
- Anbieter ohne Anmeldung stehen gesammelt am Ende: "Nicht angemeldet (3): …".

## 5. TUI

Die Modelle und Werte in den Skizzen sind Beispiele. Öffnen mit `/models manage` und über Einstellungen, "Anbieter". Die Ansicht ist ein `OverlayView` wie `harw-tui/src/model_roles_view.rs`. Suchfeld, Formular und Löschfrage sind neu.

### 80 x 24

```text
+- Modelle verwalten ----------------------------------------------------------+
  Anbieter: < claude-api >   angemeldet   Regel: alle außer 2   1 neu
  Suche: _
 ------------------------------------------------------------------------------
     Modell                       Kontext  BDW  Hinweis
 > * claude-opus-5-5                 400k  +++  benutzt: Orchestrator
   * claude-sonnet-5                   1M  +++
     claude-fable-5-1                  1M  +++
     claude-haiku-5-5                  1M  +++  neu
     claude-haiku-4-5                200k  +++  Testmodell
     claude-sonnet-4-5-20250929      200k  +++  abgeschaltet
   - claude-opus-4-6                   1M  +++  ausgeblendet
   - claude-opus-4-7                   1M  +++  ausgeblendet


 ------------------------------------------------------------------------------
  Opus für den Alltag     Alias: opus     Ausgabe: 32k     Denkstufe: hoch
  Eigene Werte: Name, Alias, Kontext, Ausgabe
 ------------------------------------------------------------------------------
  * Favorit - verborgen  B Bild  D Denken  W Werkzeuge  + ja  x nein  ? unklar
  Leer zeigen/ausblenden  Enter bearbeiten  n neu  Entf entfernen  t testen
  f Favorit  Umschalt+Pfeil ordnen  g gesehen  v Regel  p Zusammenstellung
  / suchen  F1 Hilfe  Esc zurück
+------------------------------------------------------------------------------+
```

### Breit (ab 120 Spalten)

```text
+- Modelle verwalten --------------------------------------------------------------------------------------------------+
  Anbieter              | Suche: _                       Regel: alle außer 2 | Opus für den Alltag
 -----------------------+----------------------------------------------------+-----------------------------------------
 > claude-api   16/18   |     Modell                       Kontext  BDW      | claude-api/claude-opus-5-5
   lokal         4/4    | > * claude-opus-5-5                 400k  +++      |
   openrouter   12/310  |   * claude-sonnet-5                   1M  +++      | Alias       opus            eigener Wert
                        |     claude-fable-5-1                  1M  +++      | Kontext     400k            eigener Wert
  Nicht angemeldet      |     claude-haiku-5-5                  1M  +++ neu  | Ausgabe     32k             eigener Wert
   mistral              |     claude-haiku-4-5                200k  +++ Test | Bild        ja              Katalog
   zai                  |   - claude-opus-4-6                   1M  +++      | Denken      ja, Stufe hoch  eigener Wert
                        |   - claude-opus-4-7                   1M  +++      | Werkzeuge   ja              Katalog
  Ausgeschaltet (9)     |                                                    | Status      aktuell
                        |                                                    | Benutzt von Orchestrator
                        |                                                    |             Zusammenstellung alltag
 -----------------------+----------------------------------------------------+-----------------------------------------
  Tab Spalte  Leer zeigen/ausblenden  Enter bearbeiten  n neu  Entf entfernen  t testen  p Zusammenstellung  F1 Hilfe
+---------------------------------------------------------------------------------------------------------------------+
```

| Taste | Wirkung |
|---|---|
| Pfeile, Bild auf/ab | bewegen, die Liste scrollt |
| Links, Rechts | Anbieter wechseln (schmal), `Tab` wechselt die Spalte (breit) |
| `/` | suchen; `Esc` leert zuerst die Suche |
| Leertaste | zeigen oder ausblenden, sofort gespeichert |
| `Enter` | bearbeiten |
| `n` | neu: vom Anbieter laden oder von Hand |
| `Entf` | Vorschau; bei benutzten Modellen "benutzt von" statt Löschfrage |
| `t`, `T` | testen, als Testmodell merken |
| `f`, Umschalt+Auf/Ab | Favorit, Reihenfolge ändern |
| `g` | alle neuen Modelle dieses Anbieters als gesehen markieren |
| `v` | Regel: alle, nur diese, alle außer diesen |
| `p` | Zusammenstellungen: Wirkung ansehen, umschalten, speichern mit Bezeichnung, löschen |

- `+` und `-` sind nur Zeichen in der Liste, keine Tasten.
- Zustände stehen immer als Zeichen oder Wort da, nie nur als Farbe.
- In Suchfeld und Formular gelten Buchstaben als Text, nicht als Befehl.
- Alle anderen Modell-Auswahlfenster nutzen dieselbe Sicht und zeigen am Ende "2 ausgeblendet, `a` zeigt alle".

## 6. Schutzregeln

1. **Löschen nur mit Anbieter und ID.** Beide müssen in der Datei stehen. Fremde Dateien und Symlinks werden nie gelöscht.
2. **Benutzte Modelle werden nicht gelöscht**, auch nicht mit `--yes`. Geprüft werden: alle Rollen, `[uia_worker_models]`, `[internal_models]`, Sitzungstitel, `[dod.triage]`, das feste Schnellmodell, Agenten samt Ersatzmodellen, Routen persönlicher UIAs, Zulassungslisten anderer Anbieter, Zusammenstellungen, Testmodell und die eigene laufende Sitzung. Aliase werden vorher aufgelöst.
3. **Grenze:** Andere laufende Prozesse und andere Profile sieht diese Prüfung nicht sicher. Die Vorschau sagt das. Modelldateien der Home-Ebene werden nicht gelöscht, weil alle Profile sie nutzen. Die App legt ihre lokalen Modelle genau dort ab (`mobile/rust/src/providers.rs:1882`) und verwaltet sie weiter selbst.
4. **Ausblenden ändert nur `model-prefs.toml`.** Nie die Zulassungsliste, nie eine Modelldatei. Ein benutztes Modell bleibt mit Vermerk sichtbar, bis es niemand mehr benutzt.
5. **Eine Zulassungsliste wird nie leer.** Leer hieße "alles erlaubt". Der letzte Eintrag wird nicht entfernt, auch nicht durch `--prune`. Die Meldung rät, erst ein anderes Modell hinzuzufügen oder den Anbieter auszuschalten.
6. **`--prune` nutzt dieselbe Prüfung.** Der Abgleich läuft immer gegen die vollständige Antwort. `--free-only` filtert nur, was neu dazukommt. Bei null gemeldeten Modellen wird nichts entfernt und nichts hinzugefügt.
7. **Ganze Anbieter:** Ein benutzter Anbieter lässt sich nicht entfernen. Ausschalten ist umkehrbar und bleibt möglich, aber erst nach einer Vorschau der betroffenen Rollen, ohne Terminal nur mit `--yes`. Fällt der Start trotzdem auf ein anderes Modell zurück, steht das sichtbar in der Sitzung und nicht nur im Log.
8. **Das Sprachmodell stellt sein Modell nie selbst um.** `/models` hat `permission = "operator"`, `visibility = "tui_only"` und kein `model_tool` (`harw-ops/src/models.rs:803`). Das bleibt so. Paket 3 prüft zuerst, dass das auf allen Wegen gilt.
9. **Umschalten prüft zuerst alles:** Modelle vorhanden, Anbieter eingeschaltet **und angemeldet** (`provider_is_logged_in`), nichts abgeschaltet. Ohne Anmeldung folgten UIA-Worker sonst still dem UIA-Modell (`harw-config/src/uia_worker_models.rs:23-26`). Dann ein einziger Speichervorgang auf `config.toml`. Passt etwas nicht, ändert sich nichts.
10. **Aus der Ferne** braucht jede Änderung die zusätzliche Bestätigung. `/models manage` nutzt dafür den vorhandenen Weg von `/models`: Einträge in `REMOTE` (`harw-ops/src/models.rs:78`) und `plan_models_change`, das `session_ops.rs` beim Vormerken und beim Bestätigen aufruft. Der Bestätigungstext enthält den `digest`, Dateilöschung und Benutzung. **Heute sind globale Änderungen aus der Ferne noch gar nicht freigeschaltet** (`REMOTE_ENABLED_SLICE`, `harw-ops/src/command_meta.rs:1485`), siehe Frage 4.
11. **Keine Geheimnisse** in Ansicht, JSON, Fehlertext oder Zusammenstellung.

## 7. Pakete

Jede Datei gehört genau einem Paket. Ausnahme sind leere neue Moduldateien: Paket 1 legt `model_usage.rs` und `role_presets.rs` an, Paket 3 legt `model_admin/web.rs` an. Danach gehören sie Paket 2 und 13. So baut jeder Zwischenstand.

### Stufe 1: ohne `harw-tui`, ohne `harw-cli/src/settings.rs`

| Paket | Inhalt | Dateien | braucht |
|---|---|---|---|
| 1 Grundlage | `ModelRef`, `model-prefs.toml`, Index, eigene Werte in `models` einrechnen, Dateiname; Verweise ausgeschalteter Anbieter nicht mehr melden | `harw-config/src/`: `model_prefs.rs`, `model_index.rs`, `discovery.rs`, `lib.rs` | - |
| 2 Benutzung | "benutzt von", Zusammenstellungen; Auflösung nach Paar | `harw-config/src/`: `model_usage.rs`, `role_presets.rs`, `uia_worker_models.rs`, `internal_models.rs`, `role_models.rs` | 1 |
| 3 Verwaltung | Sicht, Plan, Anwenden, Scan, Test, Verweise aus Agenten und Sitzung | `harw-ops/src/model_admin/*` (neu), `harw-ops/src/lib.rs` | 2 |
| 4 Alte Befehle | `/models add`, `remove` und `manage` auf Paket 3, `REMOTE`, `plan_models_change`; Auflösung nach Paar; `catalog_view` erweitern; Anbieter entfernen und ausschalten absichern | `harw-ops/src/`: `models.rs`, `model.rs`, `live_model.rs`, `provider.rs` | 3, 7 |
| 5 CLI | Befehle, `--json`, Vorschau, `default` als Paar; eigenes Löschen und Schreiben ausbauen | `harw-cli/src/`: `models.rs`, `model_admin_cmd.rs` (neu), `cli/models.rs`, `lib.rs`, `onboarding.rs`, `setup_cmd/selection.rs` | 3, 7 |
| 6 Laufzeit | Suche nach Paar statt nur nach ID; Warnungen je Anbieter in einer Zeile; Rückfall beim Start sichtbar melden | `harw-runtime/src/`: `config.rs`, `model.rs`, `live_model.rs`, `assembly.rs`, `assembly/personal_uia.rs`, `children.rs`, `image_model.rs`, `uia_worker_routing.rs`, `deployment/worker_provider.rs`, `deployment/network/worker/model.rs`, `dod_watch/triage.rs`, `dod_watch/advisory.rs` | 2, 7 |
| 7 Katalog | Abkündigung nach Anbieterart; fehlende Claude-Modelle nach Prüfung der Quelle | `harw-model-catalog/src/`: `lifecycle.rs`, `vendor_anthropic.rs`, `providers.toml` | - |
| 8 Verlauf | tatsächlich benutztes Paar speichern | `harw-core/src/turn_loop/mod.rs`, `harw-session-driver/src/bridge.rs` | - |
| 9 Protokoll | neue Felder in `catalog.get`, alle mit Vorgabe; Vormerken und Bestätigen von `/models manage` | `harw-protocol/src/session_wire.rs`, `harw-cli/src/session_ops.rs`, `harw-local-host/src/operator_ops.rs`, `harw-ops/src/command_meta.rs` | 4 |
| 15 Client | Modelle je Anbieter über `models_of`; Bild, Werkzeuge, Alias, Caching, Budgets | `harw-provider-http/src/`: `lib.rs`, `budget.rs` | 1 |
| 16 CLI-Laufzeit | Suche nach Paar; Routen persönlicher UIAs als `ModelUseSource` | `harw-cli/src/`: `model_use_source.rs` (neu, Moduleintrag legt Paket 5 an), `personal_uia_capabilities.rs`, `personal_uia_cycle/execution.rs`, `personal_uia_defense/processor.rs`, `personal_uia_memory/spaces/local/service.rs`, `setup_cmd/maintenance.rs` | 3, 5 |

- **Pakete 1 bis 7, 15 und 16 gehören in dieselbe Auslieferung.** Wird nur einer der Löschwege repariert, bleibt der andere gefährlich. Ohne 6, 15 und 16 liegen zwei Dateien mit gleicher ID vor, von denen die Laufzeit nur eine sieht.
- Gleichzeitig möglich: 1, 7 und 8. Danach 2 und 15, dann 3 und 6, dann 4 und 5, zuletzt 9 und 16.
- Paket 7: Die Abfragen kennen heute nur Anbietername und Modell-ID. Neu ist eine Funktion `lifecycle_vendor(anbieter, host)`, deren Ergebnis die Aufrufer statt des Namens übergeben. Die Aufrufer liegen in Paket 4, 5 und 6. `api = "anthropic…"` allein reicht nicht, denn auch fremde Dienste sprechen dieses Format. Als Anthropic gelten der offizielle Host und wie bisher der Name `anthropic`. Sonst bleibt der Status "unbekannt".
- Pakete 2, 4, 6, 15 und 16: Zu Beginn alle Zugriffe auf `config.models` neu suchen. Die Dateilisten sind aus einer Textsuche und vielleicht nicht vollständig. Weitere Dateien nur aufnehmen, wenn kein anderes Paket sie führt.
- Paket 16: Wo der Dienst im `OpContext` angemeldet wird, ist noch zu bestimmen. Liegt die Stelle in einer Datei eines anderen Pakets, trägt dieses sie ein.
- Paket 9: Beim Bestätigen wird der Kontext heute ohne Sitzung gebaut (`harw-cli/src/session_ops.rs:782`). Die Prüfung der laufenden Auswahl muss dort trotzdem gelten.

### Stufe 2: Oberflächen

| Paket | Inhalt | Dateien | braucht |
|---|---|---|---|
| 10 Anbieterbefehle | `provider list`: sichtbar und gesamt, Anmeldung, Gruppen; `remove` und `disable` nach Schutzregel 7; `settings model default` wie Paket 5 | `harw-cli/src/settings.rs`, `harw-cli/src/provider_cmd.rs` | 3, 5 |
| 11 TUI-Ansicht | Ansicht aus Abschnitt 5 | `harw-tui/src/`: `model_admin_view.rs` (neu), `app/mod.rs`, `local_commands.rs`, `settings_view.rs`, `command_catalog.rs`, `lib.rs`, `locales/` | 4, 9 |
| 12 TUI-Auswahl | gemeinsame Sicht, Anbieter mitgeben, Suche, Scrollen | `harw-tui/src/`: `model_switch_picker.rs`, `model_picker.rs`, `app/session_overlays/mod.rs`, `app/export_capture.rs` | 4 |
| 13 Web | Route und Seite statt leerer Hülle | `webui/` (Modellseite), `harw-ops/src/model_admin/web.rs` | 3 |
| 14 App | Modellseite je Gateway-Anbieter, zuerst nur Ansicht | `mobile/rust/src/types.rs`, `CloudModelsScreen.kt` | 9 |

- Paket 10 so früh wie möglich: Bis dahin löscht `harw provider remove` weiter ungeprüft.
- Paket 11: `app/mod.rs` baut die Rollenansicht heute aus dem Live-Stand neu auf (`harw-tui/src/app/mod.rs:1456`). Ob die neue Ansicht denselben Weg zwingend braucht, ist unbestätigt.
- Vor Paket 14 klären: Die App sendet beim Modellwechsel `anbieter/modell`, der Sitzungstreiber übernimmt es als ganze Modell-ID (`harw-session-driver/src/bridge.rs:2116`). Ob später getrennt wird, ist unbestätigt.

## 8. Tests

Jeder Test wird zuerst ohne die Korrektur ausgeführt und muss dort rot sein.

| Fehler | Test | Paket |
|---|---|---|
| Löschen trifft fremden Anbieter | Datei `m.toml` gehört B. `remove A/m` lässt sie unverändert. Einmal für `/models remove`, einmal für die CLI. | 4, 5 |
| Löschen trifft benutztes Modell | Je Benutzungsart ein Fall, auch `uia_worker_models`, `dod.triage`, Alias, Agent mit `fallbacks` und persönliche UIA. Alle Dateien bleiben Byte für Byte gleich. | 2, 3, 16 |
| Zulassung öffnet sich | Liste mit einem Eintrag: `remove` und `scan --prune` lassen ihn stehen. Worker dürfen danach kein weiteres Modell. | 3 |
| Scan mit null Modellen erweitert Zulassung | Anbieterdatei bleibt Byte für Byte gleich. | 5 |
| Benutzter Anbieter wird entfernt | `provider remove` lehnt ab und nennt die Rollen, in Chat und CLI. | 4, 10 |
| Zwei Anbieter, eine ID | A/m und B/m mit verschiedenem Kontext. `find_model` liefert beide richtig, die Laufzeit und der Client auch. | 1, 6, 15 |
| Eigener Wert wirkt nicht | `image_input = false` und Alias nur in `model-prefs.toml`. Der Client lehnt ein Bild ab und kennt den Alias. | 1, 15 |
| Scan überschreibt fremde Datei | Scan von B mit gleicher ID. Datei von A bleibt gleich, B bekommt eine eigene. | 3 |
| Scan verliert eigene Werte | Name, Alias, Denkstufe, Bild-Angabe und Kommentar setzen, scannen. Alles ist noch da. | 3 |
| Fähigkeit falsch auf "nein" | Scan ohne Auskunft. Die Sicht meldet "unbekannt" oder den Katalogwert, nie "nein". | 3 |
| `--free-only --prune` entfernt Bezahltes | Anbieter meldet ein freies und ein bezahltes Modell. Beide bleiben. | 3 |
| Reihenfolge geht verloren | Reihenfolge setzen, Modell hinzufügen, scannen. Reihenfolge und erster Eintrag der Zulassungsliste bleiben. | 3 |
| Standardmodell ohne Anbieter | Gleiche ID bei A und B: `default m` lehnt ab, `default B/m` setzt beide Schlüssel. | 5 |
| Gleichzeitiges Schreiben | Liste ändert sich zwischen Plan und Anwenden. Anwenden bricht ab, die fremde Änderung bleibt. | 3 |
| Warnflut | Ausgeschalteter Anbieter mit 100 fehlenden Modellen: keine Meldung. Eingeschalteter: eine Zeile. Fehlendes Rollenmodell: weiter eigene Warnung. | 1, 6 |
| Abkündigung unsichtbar | `lifecycle_vendor`: offizieller Host ja, fremder Host mit gleichem Format nein. Danach zeigt Anbieter `claude-api` den Status. | 7, 4, 5, 6 |
| `null` im Verlauf | Sitzung ohne ausdrückliche Wahl speichert das benutzte Paar. | 8 |
| `--json` abgelehnt | `list`, `scan` und `roles` liefern mit `--json` genau ein JSON-Dokument. | 5 |
| Auswahl vergisst Anbieter | Gleiche ID bei A und B. Die Wahl B wechselt zu B. Auch `/provider switch` lehnt dann nicht falsch ab. | 4, 12 |

Dazu Tests für neues Verhalten:

- Ausblenden ändert nur `model-prefs.toml`, und `anbieter/modell` funktioniert danach weiter.
- Ein benutztes, ausgeblendetes Modell bleibt in der Liste, mit Vermerk.
- "Neu" verschwindet nach `seen` und kommt beim nächsten Scan nicht wieder.
- Meldet der Anbieter einen größeren Kontext, gilt er. Ein eigener Wert bleibt stehen.
- Ohne `model-prefs.toml` ist die Sicht gleich dem heutigen Bestand.
- Eine defekte `model-prefs.toml` verhindert den Start nicht und wird nicht überschrieben.
- Ein Anbieter nur in Home: Entfernen lehnt ab, im Profil entsteht keine Anbieterdatei.
- Eine Zusammenstellung mit fehlendem Modell oder nicht angemeldetem Anbieter ändert `config.toml` nicht.
- `test`, `alltag`, `test` nacheinander ergibt wieder denselben Rollenstand, auch mit Rollen aus Home.
- Fern: ohne Bestätigung keine Änderung, bei geändertem Stand Abbruch.
- Keine neue Operation ist als Modellwerkzeug angemeldet.
- Die TUI-Ansicht passt in 80 x 24 und in 120 Spalten, auch mit langen IDs.

Ein vorhandener Test erwartet, dass eine Datei von einem anderen Anbieter überschrieben wird (`harw-cli/src/models.rs:1717`). Er muss bewusst auf das neue Verhalten geändert werden.

## 9. Entscheidungen

Stand 2026-12-27, im Auftrag der Nutzer:in getroffen und jederzeit änderbar:

1. **Am Anfang sind alle Modelle sichtbar.** Die vorhandene kurze Liste als Regel zu übernehmen, würde beim gemessenen Anbieter 13 von 18 Modellen ausblenden.
2. **Ein benutztes Modell oder ein benutzter Anbieter lässt sich nicht löschen, auch nicht erzwungen.** Erst Ersatz wählen oder das Modell ausblenden.
3. **Eine Zusammenstellung setzt alle Rollen samt Denkstufen und UIA-Workern, ab der nächsten Sitzung.** DoD-Triage, Agenten und persönliche UIAs bleiben unberührt und werden in der Ausgabe genannt.
4. **Die App zeigt Modelle zuerst nur an.** Die Freischaltung zum Ändern gilt zugleich für `/provider` und `/settings` und ist deshalb ein eigener, getrennt geprüfter Schritt.
5. **Standardmodell für Anthropic wird `claude-opus-5-6`,** sobald die Korrektur der Denkstufe (#187) geprüft im gemeinsamen Stand ist. Bis dahin bleibt `claude-opus-5-5`.
