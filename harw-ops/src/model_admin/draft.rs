//! Eine Änderung in Arbeit: sammelt Dateiänderungen, Hinweise und Gründe und
//! macht daraus die Vorschau.
//!
//! Hier wird nichts geschrieben. Ob eine Datei änderbar ist, entscheidet sich
//! beim ersten Griff danach; ist sie es nicht, entsteht ein [`Blocked`] und die
//! Datei taucht nicht unter den Änderungen auf.

use std::path::{Path, PathBuf};

use harw_config::{
    ModelPrefs, ModelRef, ModelToml, ModelUsage, ProviderPrefs, ProviderToml, RoleEffect,
};
use harw_model_catalog::lifecycle::{OffsetDateTime, enforce_explicit, lifecycle_vendor};
use harw_operations::OpError;
use harw_types::ContentDigest;
use toml::Value;

use super::document::{Document, EditError, text_list};
use super::state::{ProviderFile, RawFile, State, is_regular};
use super::types::{
    Blocked, ChangePlan, ModelChange, PlanStep, ScanReport, StepAction, model_text,
};
use super::uses::{Sources, implied, stored};

/// Anfang einer neuen `model-prefs.toml`.
const NEW_PREFS: &str = "version = 1\n";
/// Längster Name einer neuen Modelldatei. Gängige Dateisysteme nehmen 255 Bytes
/// an; 15 davon braucht der Schreiber für `.lock` und `.bak.<nummer>` daneben.
const MAX_FILE_NAME_BYTES: usize = 240;

/// Ob der Name der Modelldatei von `target` kurz genug ist.
pub(super) fn file_name_fits(target: &ModelRef) -> bool {
    harw_config::model_file_name(target).len() <= MAX_FILE_NAME_BYTES
}

/// Was eine Datei ist; bestimmt Prüfung und Reihenfolge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum FileKind {
    Config,
    Provider(String),
    Model(ModelRef),
    Prefs,
}

/// Eine Dateiänderung mit vollständigem Text vorher und nachher.
#[derive(Clone, PartialEq, Eq)]
pub(super) struct FileEdit {
    pub(super) path: PathBuf,
    /// `None`: die Datei gibt es noch nicht.
    pub(super) before: Option<String>,
    /// `None`: die Datei wird gelöscht.
    pub(super) after: Option<String>,
    pub(super) kind: FileKind,
}

/// Vorschau und die Änderungen dahinter, in Speicherreihenfolge.
pub(super) struct Prepared {
    pub(super) plan: ChangePlan,
    pub(super) edits: Vec<FileEdit>,
    /// `config.toml` des Profils; wird immer gesperrt.
    pub(super) config_path: PathBuf,
}

/// Ein geöffnetes Dokument mit den Texten für die Vorschau.
pub(super) struct Open {
    path: PathBuf,
    before: Option<String>,
    pub(super) doc: Document,
    pub(super) details: Vec<String>,
    kind: FileKind,
}

impl Open {
    fn new(
        path: PathBuf,
        before: Option<String>,
        start: &str,
        kind: FileKind,
    ) -> Result<Self, OpError> {
        let doc = Document::parse(start).map_err(|error| edit_error(&path, error))?;
        Ok(Self {
            path,
            before,
            doc,
            details: Vec::new(),
            kind,
        })
    }

    /// Führt eine Bearbeitung aus und vermerkt sie in der Vorschau.
    pub(super) fn edit(
        &mut self,
        detail: impl Into<String>,
        change: impl FnOnce(&mut Document) -> Result<(), EditError>,
    ) -> Result<(), OpError> {
        change(&mut self.doc).map_err(|error| edit_error(&self.path, error))?;
        self.details.push(detail.into());
        Ok(())
    }

    /// Der geprüfte Text nach allen Bearbeitungen.
    pub(super) fn text(&self) -> Result<String, OpError> {
        self.doc
            .text()
            .map_err(|error| edit_error(&self.path, error))
    }

    /// Schritt und Änderung; `None`, wenn sich nichts ändert.
    fn finish(self) -> Result<Option<(PlanStep, FileEdit)>, OpError> {
        if self.details.is_empty() {
            return Ok(None);
        }
        let after = self.text()?;
        if self.before.as_ref() == Some(&after) {
            return Ok(None);
        }
        let action = if self.before.is_some() {
            StepAction::Change
        } else {
            StepAction::Create
        };
        Ok(Some((
            PlanStep {
                path: self.path.clone(),
                action,
                details: self.details,
            },
            FileEdit {
                path: self.path,
                before: self.before,
                after: Some(after),
                kind: self.kind,
            },
        )))
    }
}

/// Eine Änderung in Arbeit.
pub(super) struct Draft<'a> {
    pub(super) state: &'a State,
    pub(super) sources: &'a Sources,
    /// Alle Verwendungen im jetzigen Stand.
    pub(super) uses: Vec<ModelUsage>,
    now: OffsetDateTime,
    config: Option<Open>,
    provider: Option<Open>,
    prefs: Option<Open>,
    models: Vec<(PlanStep, FileEdit)>,
    kept: Vec<PlanStep>,
    blocked: Vec<Blocked>,
    implied: Vec<ModelUsage>,
    warnings: Vec<String>,
    pub(super) effects: Vec<RoleEffect>,
    pub(super) overridden_by_project: Vec<String>,
    pub(super) not_switched: Vec<ModelUsage>,
    pub(super) scan: Option<ScanReport>,
}

impl<'a> Draft<'a> {
    pub(super) fn new(state: &'a State, sources: &'a Sources) -> Result<Self, OpError> {
        Ok(Self {
            state,
            sources,
            uses: sources.all(state, &state.config, state.profile_text())?,
            now: OffsetDateTime::now_utc(),
            config: None,
            provider: None,
            prefs: None,
            models: Vec::new(),
            kept: Vec::new(),
            blocked: Vec::new(),
            implied: Vec::new(),
            warnings: Vec::new(),
            effects: Vec::new(),
            overridden_by_project: Vec::new(),
            not_switched: Vec::new(),
            scan: None,
        })
    }

    pub(super) fn block(&mut self, reason: Blocked) {
        if !self.blocked.contains(&reason) {
            self.blocked.push(reason);
        }
    }

    pub(super) fn warn(&mut self, text: impl Into<String>) {
        let text = text.into();
        if !self.warnings.contains(&text) {
            self.warnings.push(text);
        }
    }

    /// Trennt die Verwendungen von `target`: gespeicherte verhindern die
    /// Änderung, abgeleitete werden nur genannt.
    pub(super) fn block_uses(&mut self, uses: &[ModelUsage], target: &ModelRef) {
        for usage in stored(uses, target) {
            self.block(Blocked::Used(usage));
        }
        for usage in implied(uses, target) {
            if !self.implied.contains(&usage) {
                self.implied.push(usage);
            }
        }
    }

    /// Lehnt ab, solange nicht alle Quellen lesbar sind.
    pub(super) fn block_unreadable(&mut self) {
        let sources = self.sources;
        for source in &sources.unreadable {
            self.block(Blocked::Unreadable(source.clone()));
        }
    }

    /// Lebenszyklus eines Angebots: `Err` mit dem Grund, wenn es abgeschaltet
    /// ist, sonst eine Warnung, falls es abgekündigt ist.
    pub(super) fn lifecycle(
        &self,
        provider: &ProviderToml,
        id: &str,
    ) -> Result<Option<String>, Blocked> {
        lifecycle_at(provider, id, self.now)
    }

    /// Lehnt ein abgeschaltetes Modell ab und warnt bei einem abgekündigten.
    pub(super) fn refuse_retired(&mut self, provider: &ProviderToml, id: &str) {
        match self.lifecycle(provider, id) {
            Ok(Some(warning)) => self.warn(warning),
            Ok(None) => {}
            Err(blocked) => self.block(blocked),
        }
    }

    /// Die `config.toml` des Profils zum Bearbeiten.
    pub(super) fn config(&mut self) -> Result<Option<&mut Open>, OpError> {
        if self.config.is_none() {
            let file = &self.state.profile_config;
            if !file.replaceable {
                self.block(Blocked::Unreadable(file.path.display().to_string()));
                return Ok(None);
            }
            self.config = Some(Open::new(
                file.path.clone(),
                file.text.clone(),
                self.state.profile_text(),
                FileKind::Config,
            )?);
        }
        Ok(self.config.as_mut())
    }

    /// Die Anbieterdatei im Profil zum Bearbeiten der Zulassungsliste.
    pub(super) fn provider_list(&mut self, name: &str) -> Result<Option<&mut Open>, OpError> {
        if self.provider.is_none() {
            match self.state.provider_file(name)? {
                ProviderFile::Profile { path, text } => {
                    self.provider = Some(Open::new(
                        path,
                        Some(text.clone()),
                        &text,
                        FileKind::Provider(name.to_owned()),
                    )?);
                }
                ProviderFile::Elsewhere(path) => {
                    self.block(Blocked::HomeLayer { path });
                    return Ok(None);
                }
                ProviderFile::NotRegular(path) => {
                    self.block(Blocked::Unreadable(path.display().to_string()));
                    return Ok(None);
                }
            }
        }
        Ok(self.provider.as_mut())
    }

    /// Die `model-prefs.toml` des Profils zum Bearbeiten; eine neue beginnt
    /// mit der Version.
    pub(super) fn prefs(&mut self) -> Result<Option<&mut Open>, OpError> {
        if self.prefs.is_none() {
            if let Some(source) = self.state.prefs_locked() {
                self.block(Blocked::Unreadable(source));
                return Ok(None);
            }
            let file = &self.state.profile_prefs.file;
            self.prefs = Some(Open::new(
                file.path.clone(),
                file.text.clone(),
                file.text.as_deref().unwrap_or(NEW_PREFS),
                FileKind::Prefs,
            )?);
        }
        Ok(self.prefs.as_mut())
    }

    /// Setzt oder entfernt ein Feld des Eintrags `[[provider]]`.
    pub(super) fn set_rule_field(
        &mut self,
        provider: &str,
        field: &str,
        value: Option<Value>,
        detail: String,
    ) -> Result<(), OpError> {
        let Some(open) = self.prefs()? else {
            return Ok(());
        };
        open.edit(detail, |doc| {
            let index = match (doc.entry("provider", &[("name", provider)]), &value) {
                (Some(index), _) => index,
                (None, Some(_)) => doc.push_entry(
                    "provider",
                    vec![("name", Value::String(provider.to_owned()))],
                )?,
                (None, None) => return Ok(()),
            };
            doc.set_in_entry("provider", index, field, value)?;
            if doc.entry_fields("provider", index).len() <= 1 {
                doc.remove_entry("provider", index)?;
            }
            Ok(())
        })
    }

    /// Schreibt eine der Listen `favorites`, `order`, `new`. Eine leere Liste
    /// bleibt nur stehen, wenn sie eine aus Home verdeckt.
    pub(super) fn write_list(
        &mut self,
        provider: &str,
        field: &'static str,
        list: &[String],
        detail: String,
    ) -> Result<(), OpError> {
        let in_home = self
            .state
            .home_prefs
            .parsed
            .provider(provider)
            .is_some_and(|rules| list_of(rules, field).is_some());
        let value = (!list.is_empty() || in_home).then(|| text_list(list));
        self.set_rule_field(provider, field, value, detail)
    }

    /// Nimmt `ids` aus einer der Listen, falls sie darin stehen.
    pub(super) fn drop_from_list(
        &mut self,
        provider: &str,
        field: &'static str,
        ids: &[String],
        label: &str,
    ) -> Result<(), OpError> {
        let rules = self.state.rules(provider);
        let current = list_of(&rules, field).cloned().unwrap_or_default();
        let (dropped, kept): (Vec<String>, Vec<String>) =
            current.into_iter().partition(|id| ids.contains(id));
        if dropped.is_empty() {
            return Ok(());
        }
        let detail = format!("{label}: ohne {}", dropped.join(", "));
        self.write_list(provider, field, &kept, detail)
    }

    /// Nimmt `ids` aus der Liste der neuen Modelle.
    pub(super) fn mark_seen(&mut self, provider: &str, ids: &[String]) -> Result<(), OpError> {
        self.drop_from_list(provider, "new", ids, "Neue Modelle")
    }

    /// Nimmt eine neue Modelldatei auf. `Ok(false)`, wenn der Pfad schon
    /// belegt ist; dann entsteht kein Schritt.
    ///
    /// # Errors
    /// [`OpError::InvalidArguments`], wenn der Dateiname zu lang wäre.
    pub(super) fn create_model(
        &mut self,
        target: &ModelRef,
        fields: Vec<(&str, Value)>,
        details: Vec<String>,
    ) -> Result<bool, OpError> {
        if !file_name_fits(target) {
            return Err(OpError::InvalidArguments(format!(
                "Der Name '{}' ergibt einen zu langen Dateinamen",
                model_text(target)
            )));
        }
        let path = self
            .state
            .models_dir()
            .join(harw_config::model_file_name(target));
        if std::fs::symlink_metadata(&path).is_ok() {
            return Ok(false);
        }
        let mut open = Open::new(path, None, "", FileKind::Model(target.clone()))?;
        open.edit(format!("neues Modell '{}'", model_text(target)), |doc| {
            doc.set("id", Value::String(target.id.clone()))?;
            doc.set("provider", Value::String(target.provider.clone()))?;
            for (field, value) in fields {
                doc.set(field, value)?;
            }
            Ok(())
        })?;
        open.details.extend(details);
        self.models.extend(open.finish()?);
        Ok(true)
    }

    /// Ändert Felder einer vorhandenen Modelldatei des Profils.
    pub(super) fn change_model(
        &mut self,
        target: &ModelRef,
        path: &Path,
        fields: Vec<(&str, Value)>,
        details: Vec<String>,
    ) -> Result<(), OpError> {
        let text = read_model(path)?;
        let mut open = Open::new(
            path.to_path_buf(),
            Some(text.clone()),
            &text,
            FileKind::Model(target.clone()),
        )?;
        for (field, value) in fields {
            open.doc
                .set(field, value)
                .map_err(|error| edit_error(path, error))?;
        }
        open.details = details;
        self.models.extend(open.finish()?);
        Ok(())
    }

    /// Nimmt die Dateien eines Modells auf: gewöhnliche Dateien des Profils
    /// werden gelöscht, alle anderen nur genannt. Liefert die Zahl der zu
    /// löschenden und der übrigen Dateien.
    pub(super) fn delete_files(&mut self, target: &ModelRef) -> Result<(usize, usize), OpError> {
        let state = self.state;
        let mut counts = (0, 0);
        for path in state.config.model_files.get(target).into_iter().flatten() {
            if let Some(reason) = state.foreign_file(path) {
                counts.1 += 1;
                self.kept.push(PlanStep {
                    path: path.clone(),
                    action: StepAction::Keep,
                    details: vec![format!("{reason}; wird nie gelöscht")],
                });
                continue;
            }
            counts.0 += 1;
            self.models.push((
                PlanStep {
                    path: path.clone(),
                    action: StepAction::Delete,
                    details: vec![format!("Modelldatei von '{}'", model_text(target))],
                },
                FileEdit {
                    path: path.clone(),
                    before: Some(read_model(path)?),
                    after: None,
                    kind: FileKind::Model(target.clone()),
                },
            ));
        }
        Ok(counts)
    }

    /// Schließt die Vorschau ab, prüft jedes Ergebnis und bindet alles an
    /// einen Digest.
    pub(super) fn finish(mut self, change: &ModelChange) -> Result<Prepared, OpError> {
        let state = self.state;
        let mut parts = Vec::new();
        for open in [self.config.take(), self.provider.take()]
            .into_iter()
            .flatten()
        {
            parts.extend(open.finish()?);
        }
        self.models
            .sort_by(|(_, left), (_, right)| left.path.cmp(&right.path));
        parts.append(&mut self.models);
        if let Some(prefs) = self.prefs.take() {
            parts.extend(prefs.finish()?);
        }
        let (mut steps, edits): (Vec<PlanStep>, Vec<FileEdit>) = parts.into_iter().unzip();
        for edit in &edits {
            validate(state, edit)?;
        }
        self.kept.sort_by(|left, right| left.path.cmp(&right.path));
        steps.append(&mut self.kept);

        let mut plan = ChangePlan {
            change: change.clone(),
            steps,
            blocked_by: self.blocked,
            implied_uses: self.implied,
            warnings: self.warnings,
            effects: self.effects,
            overridden_by_project: self.overridden_by_project,
            not_switched: self.not_switched,
            scan: self.scan,
            digest: String::new(),
        };
        plan.digest = digest(state, &plan, &self.uses, &edits);
        Ok(Prepared {
            plan,
            edits,
            config_path: state.profile_config.path.clone(),
        })
    }
}

/// Lebenszyklus eines Angebots jetzt, siehe [`Draft::lifecycle`].
pub(super) fn lifecycle_of(provider: &ProviderToml, id: &str) -> Result<Option<String>, Blocked> {
    lifecycle_at(provider, id, OffsetDateTime::now_utc())
}

fn lifecycle_at(
    provider: &ProviderToml,
    id: &str,
    now: OffsetDateTime,
) -> Result<Option<String>, Blocked> {
    enforce_explicit(
        lifecycle_vendor(&provider.name, &provider.base_url),
        id,
        now,
    )
    .map_err(|retired| Blocked::Retired {
        target: ModelRef::new(provider.name.as_str(), id),
        replacements: retired
            .replacements
            .iter()
            .map(|model| model.as_str().to_owned())
            .collect(),
    })
}

/// Eine Liste aus den Regeln eines Anbieters.
pub(super) fn list_of<'r>(rules: &'r ProviderPrefs, field: &str) -> Option<&'r Vec<String>> {
    match field {
        "favorites" => rules.favorites.as_ref(),
        "order" => rules.order.as_ref(),
        "new" => rules.new.as_ref(),
        "models" => rules.models.as_ref(),
        _ => None,
    }
}

fn read_model(path: &Path) -> Result<String, OpError> {
    if !is_regular(path) {
        return Err(super::state::unreadable(path));
    }
    std::fs::read_to_string(path).map_err(|_| super::state::unreadable(path))
}

fn edit_error(path: &Path, error: EditError) -> OpError {
    let reason = match error {
        EditError::Syntax => "ist kein gültiges TOML",
        EditError::Shape => "hat eine Form, die sich nicht sicher ändern lässt",
        EditError::Mismatch => "enthielte nach der Änderung mehr oder weniger als geplant",
    };
    OpError::Execution(format!("'{}' {reason}; nichts geändert", path.display()))
}

/// Prüft den neuen Inhalt einer Datei mit ihrem eigenen Typ.
///
/// # Errors
/// [`OpError::Execution`] mit dem Pfad, ohne Einzelheiten aus dem Inhalt.
pub(super) fn validate(state: &State, edit: &FileEdit) -> Result<(), OpError> {
    let Some(after) = edit.after.as_deref() else {
        return Ok(());
    };
    let valid = match &edit.kind {
        FileKind::Config => return state.candidate(after).map(|_| ()),
        FileKind::Provider(name) => {
            let before = edit
                .before
                .as_deref()
                .and_then(|text| toml::from_str::<ProviderToml>(text).ok());
            toml::from_str::<ProviderToml>(after).is_ok_and(|provider| {
                provider.validate().is_ok()
                    && provider.name == *name
                    // Leer heißt „alles erlaubt“: dieser Wechsel darf nie
                    // nebenbei passieren.
                    && before
                        .is_some_and(|before| before.models.is_empty() == provider.models.is_empty())
            })
        }
        FileKind::Model(target) => toml::from_str::<ModelToml>(after).is_ok_and(|model| {
            model.validate().is_ok() && model.provider == target.provider && model.id == target.id
        }),
        FileKind::Prefs => ModelPrefs::parse(after).is_ok(),
    };
    if valid {
        Ok(())
    } else {
        Err(OpError::Execution(format!(
            "'{}' wäre nach der Änderung ungültig; nichts geändert",
            edit.path.display()
        )))
    }
}

/// Fingerabdruck über die Änderung, die Vorschau und den Inhalt aller
/// beteiligten Dateien. Nach außen geht nur der Hash.
fn digest(state: &State, plan: &ChangePlan, uses: &[ModelUsage], edits: &[FileEdit]) -> String {
    let mut text = String::from("harw-model-admin/1\n");
    text.push_str(&format!(
        "{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{:?}\n{uses:?}\n",
        plan.change,
        plan.steps,
        plan.blocked_by,
        plan.warnings,
        plan.effects,
        plan.not_switched,
        plan.scan,
    ));
    let files: [&RawFile; 4] = [
        &state.home_config,
        &state.profile_config,
        &state.home_prefs.file,
        &state.profile_prefs.file,
    ];
    for file in files {
        push_hash(&mut text, &file.path, file.text.as_deref());
    }
    text.push_str(&hash(state.project_roles.as_deref()));
    text.push('\n');
    for edit in edits {
        push_hash(&mut text, &edit.path, edit.before.as_deref());
        push_hash(&mut text, &edit.path, edit.after.as_deref());
    }
    ContentDigest::of(text.as_bytes()).to_string()
}

fn push_hash(text: &mut String, path: &Path, content: Option<&str>) {
    text.push_str(&format!("{path:?} {}\n", hash(content)));
}

fn hash(content: Option<&str>) -> String {
    content.map_or_else(
        || "absent".to_owned(),
        |content| ContentDigest::of(content.as_bytes()).to_string(),
    )
}
