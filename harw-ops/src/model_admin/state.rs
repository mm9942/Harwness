//! Frischer Stand von der Platte.
//!
//! Jede Vorschau und jedes Anwenden liest alles neu; der Live-Stand der
//! Sitzung ([`crate::live_config`]) ist hier nie die Quelle. Gelesen werden
//! dieselben Ebenen wie zur Laufzeit, also auch ein freigegebenes Projekt:
//! sonst bliebe eine Rolle von dort unbemerkt.
//!
//! Fehlertexte nennen den Pfad, nie den Inhalt oder den Text eines
//! TOML-Fehlers.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use harw_config::{
    ConfigError, FIELD_TABLE, MODEL_PREFS_FILE, ModelPrefs, ModelRef, ProviderPrefs, ProviderToml,
    ResolvedConfig, RoleLayers, preset_key_allowed,
};
use harw_home::ResolvedHomeContext;
use harw_operations::{OpContext, OpError};

/// Eine gelesene Datei.
pub(super) struct RawFile {
    pub(super) path: PathBuf,
    /// `None`: es gibt keine Datei. Das ist etwas anderes als eine leere.
    pub(super) text: Option<String>,
    /// `false` bei einem Symlink oder einer Nicht-Datei: das atomare Schreiben
    /// würde den Eintrag ersetzen.
    pub(super) replaceable: bool,
}

/// Eine `model-prefs.toml` mit ihrem Inhalt; ohne Datei die Vorgabe.
pub(super) struct PrefsFile {
    pub(super) file: RawFile,
    pub(super) parsed: ModelPrefs,
}

/// Wo die wirksame Datei eines Anbieters liegt.
pub(super) enum ProviderFile {
    /// Im aktiven Profil.
    Profile { path: PathBuf, text: String },
    /// Außerhalb des Profils oder ohne eigene Datei.
    Elsewhere(Option<PathBuf>),
    /// Im Profil, aber keine gewöhnliche Datei.
    NotRegular(PathBuf),
}

/// Die Ebenen in aufsteigender Präzedenz.
struct Layers {
    trusted: Vec<PathBuf>,
    restricted_repo: Option<PathBuf>,
    project_settings: Option<PathBuf>,
}

/// Der gelesene Stand.
pub(super) struct State {
    home: PathBuf,
    profile_dir: PathBuf,
    layers: Layers,
    pub(super) config: ResolvedConfig,
    pub(super) home_config: RawFile,
    pub(super) profile_config: RawFile,
    /// Nur die Rollenschlüssel des freigegebenen Projekts.
    pub(super) project_roles: Option<String>,
    pub(super) home_prefs: PrefsFile,
    pub(super) profile_prefs: PrefsFile,
}

impl State {
    pub(super) fn load(ctx: &OpContext) -> Result<Self, OpError> {
        let home = crate::config_util::bound_home(ctx)?;
        let layers = layers(home)?;
        let config = harw_config::discover_config_with_restricted_and_project_settings(
            &layers.trusted,
            layers.restricted_repo.as_deref(),
            layers.project_settings.as_deref(),
        )
        .map_err(|_| unreadable(&home.home))?;
        Ok(Self {
            home: home.home.clone(),
            profile_dir: home.profile_dir.clone(),
            home_config: read_raw(home.home.join("config.toml"))?,
            profile_config: read_raw(home.profile_dir.join("config.toml"))?,
            project_roles: project_roles(&layers)?,
            home_prefs: read_prefs(&home.home),
            profile_prefs: read_prefs(&home.profile_dir),
            layers,
            config,
        })
    }

    /// Der Anbieter `name`.
    ///
    /// # Errors
    /// [`OpError::InvalidArguments`], wenn es ihn nicht gibt.
    pub(super) fn provider(&self, name: &str) -> Result<&ProviderToml, OpError> {
        self.config
            .providers
            .get(name)
            .ok_or_else(|| OpError::InvalidArguments(format!("Unbekannter Anbieter '{name}'")))
    }

    /// Ob das Modell eine Datei hat oder in der Zulassungsliste steht.
    pub(super) fn knows(&self, target: &ModelRef) -> bool {
        self.config.find_model(target).is_some()
            || self
                .config
                .providers
                .get(&target.provider)
                .is_some_and(|provider| provider.models.contains(&target.id))
    }

    /// Prüft, ob `target` bekannt ist.
    ///
    /// # Errors
    /// [`OpError::InvalidArguments`] bei unbekanntem Anbieter oder Modell.
    pub(super) fn require_known(&self, target: &ModelRef) -> Result<(), OpError> {
        self.provider(&target.provider)?;
        if self.knows(target) {
            return Ok(());
        }
        Err(OpError::InvalidArguments(format!(
            "Unbekanntes Modell '{}' bei Anbieter '{}'",
            target.id.escape_debug(),
            target.provider
        )))
    }

    /// Alle bekannten Modell-IDs eines Anbieters.
    pub(super) fn known_ids(&self, provider: &str) -> BTreeSet<String> {
        let mut ids: BTreeSet<String> = self
            .config
            .models_of(provider)
            .into_iter()
            .map(|model| model.id.clone())
            .collect();
        if let Some(provider) = self.config.providers.get(provider) {
            ids.extend(provider.models.iter().cloned());
        }
        ids
    }

    /// Wirksame Listenregeln aus Home und Profil. Listen des Profils ersetzen
    /// die aus Home ganz; wer eine schreibt, muss deshalb hiervon ausgehen.
    pub(super) fn rules(&self, provider: &str) -> ProviderPrefs {
        self.config
            .model_prefs
            .provider(provider)
            .cloned()
            .unwrap_or_else(|| ProviderPrefs {
                name: provider.to_owned(),
                ..ProviderPrefs::default()
            })
    }

    /// Ob das Modell früher von Hand entfernt wurde: ein Eintrag im Profil
    /// ohne eigene Werte.
    pub(super) fn is_marked_removed(&self, target: &ModelRef) -> bool {
        self.profile_prefs
            .parsed
            .model(target)
            .is_some_and(|own| own.own_fields().is_empty())
    }

    /// Warum `model-prefs.toml` nicht geschrieben werden darf. Auch eine
    /// defekte Home-Datei zählt: ihre Listen fehlen im wirksamen Stand und
    /// gingen beim Schreiben des Profils verloren.
    pub(super) fn prefs_locked(&self) -> Option<String> {
        if let Some(broken) = self.config.model_prefs_broken.first() {
            return Some(broken.path.display().to_string());
        }
        (!self.profile_prefs.file.replaceable)
            .then(|| self.profile_prefs.file.path.display().to_string())
    }

    /// Texte der Rollenebenen mit `profile` als `config.toml` des Profils.
    pub(super) fn role_layers<'a>(&'a self, profile: &'a str) -> RoleLayers<'a> {
        RoleLayers {
            home: self.home_config.text.as_deref().unwrap_or_default(),
            profile,
            project: self.project_roles.as_deref(),
        }
    }

    /// Text der `config.toml` des Profils; ohne Datei leer.
    pub(super) fn profile_text(&self) -> &str {
        self.profile_config.text.as_deref().unwrap_or_default()
    }

    /// Löst die Konfiguration mit `document` als `config.toml` des Profils auf
    /// und prüft sie.
    ///
    /// # Errors
    /// [`OpError::Execution`], wenn die Konfiguration damit ungültig wäre.
    pub(super) fn candidate(&self, document: &str) -> Result<ResolvedConfig, OpError> {
        harw_config::discover_config_with_override(
            &self.layers.trusted,
            self.layers.restricted_repo.as_deref(),
            self.layers.project_settings.as_deref(),
            &self.profile_config.path,
            document,
        )
        .and_then(|config| config.validate().map(|()| config))
        .map_err(|_| {
            OpError::Execution(format!(
                "Die Konfiguration wäre mit dieser Änderung an '{}' ungültig; nichts geändert",
                self.profile_config.path.display()
            ))
        })
    }

    /// Sucht die wirksame Datei des Anbieters. Der Dateiname sagt nichts aus,
    /// es zählt das Feld `name`; bei mehreren gewinnt die letzte.
    ///
    /// # Errors
    /// [`OpError::Execution`], wenn ein Verzeichnis nicht lesbar ist.
    pub(super) fn provider_file(&self, name: &str) -> Result<ProviderFile, OpError> {
        for layer in self.layers.trusted.iter().skip(2).rev() {
            if *layer == self.profile_dir {
                continue;
            }
            if let Some((path, _)) = find_provider_file(layer, name)? {
                return Ok(ProviderFile::Elsewhere(Some(path)));
            }
        }
        if let Some((path, text)) = find_provider_file(&self.profile_dir, name)? {
            let regular = is_regular(&path) && is_real_dir(&self.profile_dir.join("providers"));
            return Ok(if regular {
                ProviderFile::Profile { path, text }
            } else {
                ProviderFile::NotRegular(path)
            });
        }
        let home = find_provider_file(&self.home, name)?;
        Ok(ProviderFile::Elsewhere(home.map(|(path, _)| path)))
    }

    /// Verzeichnis der Modelldateien des Profils.
    pub(super) fn models_dir(&self) -> PathBuf {
        self.profile_dir.join("models")
    }

    /// Warum die Modelldatei `path` nie geändert oder gelöscht wird; `None`
    /// bei einer gewöhnlichen Datei des aktiven Profils.
    pub(super) fn foreign_file(&self, path: &Path) -> Option<&'static str> {
        let models = self.models_dir();
        if path.parent() != Some(models.as_path()) {
            return Some("liegt außerhalb des aktiven Profils");
        }
        if !is_real_dir(&models) {
            return Some("das Verzeichnis der Modelle ist kein gewöhnliches Verzeichnis");
        }
        (!is_regular(path)).then_some("ist keine gewöhnliche Datei")
    }
}

fn layers(home: &ResolvedHomeContext) -> Result<Layers, OpError> {
    let report = harw_home::config_layers_report_at(&home.home, &home.config_discovery_cwd)
        .map_err(|_| unreadable(&home.home))?;
    let mut trusted = vec![home.home.clone(), home.profile_dir.clone()];
    trusted.extend(report.layers.into_iter().skip(2));
    let project_settings = home
        .project_settings_path
        .is_file()
        .then(|| home.project_settings_path.clone());
    if let Some(directory) = home.project_settings_path.parent()
        && (project_settings.is_some() || directory.join("config.toml").is_file())
    {
        trusted.push(directory.to_path_buf());
    }
    Ok(Layers {
        trusted,
        restricted_repo: report.untrusted_repo,
        project_settings,
    })
}

/// Die Rollenschlüssel der freigegebenen Projektebenen in einer Tabelle, die
/// stärkere zuletzt.
fn project_roles(layers: &Layers) -> Result<Option<String>, OpError> {
    let mut merged = toml::Table::new();
    let mut found = false;
    for base in layers.trusted.iter().skip(2) {
        let path = layers
            .project_settings
            .as_ref()
            .filter(|path| path.parent() == Some(base.as_path()))
            .cloned()
            .unwrap_or_else(|| base.join("config.toml"));
        let Some(text) = read_raw(path.clone())?.text else {
            continue;
        };
        found = true;
        let table: toml::Table = toml::from_str(&text).map_err(|_| unreadable(&path))?;
        for key in FIELD_TABLE
            .iter()
            .map(|entry| entry.path)
            .filter(|path| preset_key_allowed(path))
        {
            match key.split_once('.') {
                None => {
                    if let Some(value) = table.get(key) {
                        merged.insert(key.to_owned(), value.clone());
                    }
                }
                Some((section, field)) => {
                    let Some(value) = table.get(section).and_then(|section| section.get(field))
                    else {
                        continue;
                    };
                    if let Some(fields) = merged
                        .entry(section)
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                        .as_table_mut()
                    {
                        fields.insert(field.to_owned(), value.clone());
                    }
                }
            }
        }
    }
    if !found {
        return Ok(None);
    }
    toml::to_string(&merged)
        .map(Some)
        .map_err(|_| OpError::Execution("Projektwerte sind nicht darstellbar".to_owned()))
}

/// Die letzte Datei unter `<layer>/providers`, deren Feld `name` passt.
fn find_provider_file(layer: &Path, name: &str) -> Result<Option<(PathBuf, String)>, OpError> {
    let directory = layer.join("providers");
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(unreadable(&directory)),
    };
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| unreadable(&directory))?;
    paths.retain(|path| path.extension().and_then(|ext| ext.to_str()) == Some("toml"));
    paths.sort();
    let mut found = None;
    for path in paths {
        let text = fs::read_to_string(&path).map_err(|_| unreadable(&path))?;
        let provider: ProviderToml = toml::from_str(&text).map_err(|_| unreadable(&path))?;
        if provider.name == name {
            found = Some((path, text));
        }
    }
    Ok(found)
}

/// Liest eine Datei; ein Symlink wird gelesen, gilt aber als nicht ersetzbar.
fn read_raw(path: PathBuf) -> Result<RawFile, OpError> {
    let replaceable = match fs::symlink_metadata(&path) {
        Ok(meta) => meta.file_type().is_file(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => true,
        Err(_) => return Err(unreadable(&path)),
    };
    match fs::read_to_string(&path) {
        Ok(text) => Ok(RawFile {
            path,
            text: Some(text),
            replaceable,
        }),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(RawFile {
            path,
            text: None,
            replaceable,
        }),
        Err(_) => Err(unreadable(&path)),
    }
}

/// Liest `model-prefs.toml`. Eine defekte Datei hält nichts auf; das Laden
/// meldet sie in [`ResolvedConfig::model_prefs_broken`].
fn read_prefs(layer: &Path) -> PrefsFile {
    let path = layer.join(MODEL_PREFS_FILE);
    let file = read_raw(path.clone()).unwrap_or(RawFile {
        path,
        text: None,
        replaceable: false,
    });
    let parsed = file
        .text
        .as_deref()
        .and_then(|text| ModelPrefs::parse(text).ok())
        .unwrap_or_default();
    PrefsFile { file, parsed }
}

pub(super) fn is_regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_dir())
}

pub(super) fn unreadable(path: &Path) -> OpError {
    OpError::Execution(format!(
        "Die Konfiguration unter '{}' ist nicht lesbar oder ungültig; nichts geändert",
        path.display()
    ))
}

/// Übersetzt einen Schreibfehler. Sperre und Konflikt bleiben erkennbar, alles
/// andere bekommt einen festen Satz ohne Inhalt.
pub(super) fn write_error(error: &ConfigError) -> String {
    match error {
        ConfigError::Invalid(message)
            if message == "configuration busy: another writer holds the lock; retry"
                || message == "configuration conflict: reopen the file before saving" =>
        {
            message.clone()
        }
        _ => "Schreiben fehlgeschlagen".to_owned(),
    }
}
