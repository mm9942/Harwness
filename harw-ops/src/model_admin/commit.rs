//! Eine Vorschau anwenden.
//!
//! # Ablauf
//! 1. Neu berechnen und mit dem Digest der Vorschau vergleichen.
//! 2. Alle beteiligten Dateien in fester Reihenfolge sperren; die
//!    `config.toml` des Profils immer, auch wenn sie sich nicht ändert.
//! 3. Unter den Sperren noch einmal lesen und berechnen. Nur dieses Ergebnis
//!    wird geschrieben.
//! 4. Alles vor dem ersten Speichern prüfen.
//! 5. Speichern: Rollen, Zulassungsliste, Modelldateien, zuletzt
//!    `model-prefs.toml`. Eine Rolle zeigt so nie auf ein schon gelöschtes
//!    Modell.
//!
//! Jede Datei wird für sich atomar geschrieben, alle zusammen nicht. Scheitert
//! eine spätere, nennt der Fehler, was gespeichert ist. Zurückgerollt oder
//! wiederholt wird nie von selbst; dieselbe Änderung lässt sich neu planen und
//! führt dann zu Ende.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use harw_config::{ConfigSaveOutcome, ConfigWriter, ModelRef, ModelToml, ResolvedConfig};
use harw_operations::{OpContext, OpError, OpOutput};
use serde_json::json;

use super::document::{same_values, transfer};
use super::draft::{FileEdit, FileKind, Prepared};
use super::prepare;
use super::state::{State, is_regular, write_error};
use super::types::{Blocked, ChangePlan};

const STILL_RUNNING: &str =
    "Gespeichert, aber die laufende Ansicht konnte nicht aktualisiert werden";

/// Eine einzelne Dateiänderung beim Speichern.
pub(super) enum Commit<'c> {
    Save {
        path: &'c Path,
        writer: &'c ConfigWriter,
    },
    Delete {
        path: &'c Path,
        before: &'c str,
        target: &'c ModelRef,
    },
}

impl Commit<'_> {
    /// Schreibt oder löscht. `Ok` trägt eine Warnung, wenn die Änderung da
    /// ist, aber einen Absturz vielleicht nicht übersteht.
    pub(super) fn run(&self) -> Result<Option<String>, String> {
        match self {
            Self::Save { path, writer } => match writer.save_with_outcome() {
                Ok(ConfigSaveOutcome::Committed) => Ok(None),
                Ok(ConfigSaveOutcome::DurabilityUncertain(_)) => Ok(Some(format!(
                    "'{}' ist gespeichert, übersteht einen Absturz aber vielleicht nicht",
                    path.display()
                ))),
                Err(error) => Err(write_error(&error)),
            },
            Self::Delete {
                path,
                before,
                target,
            } => {
                if !is_expected_model(path, before, target) {
                    return Err("die Datei ist nicht mehr die geplante".to_owned());
                }
                fs::remove_file(path)
                    .map(|()| None)
                    .map_err(|_| "Löschen fehlgeschlagen".to_owned())
            }
        }
    }
}

/// Führt einen [`Commit`] aus. Tests setzen hier Fehler ein.
pub(super) type Committer<'f> = dyn FnMut(&Commit<'_>) -> Result<Option<String>, String> + 'f;

/// Ob `path` noch genau die geplante Datei dieses Modells ist.
fn is_expected_model(path: &Path, before: &str, target: &ModelRef) -> bool {
    is_regular(path)
        && fs::read_to_string(path).is_ok_and(|text| {
            text == before
                && toml::from_str::<ModelToml>(&text)
                    .is_ok_and(|model| model.provider == target.provider && model.id == target.id)
        })
}

pub(super) fn apply_with(
    ctx: &OpContext,
    plan: &ChangePlan,
    commit: &mut Committer<'_>,
) -> Result<OpOutput, OpError> {
    if !plan.blocked_by.is_empty() {
        return Err(blocked(&plan.blocked_by));
    }
    let first = prepare(ctx, &plan.change)?;
    if first.plan.digest != plan.digest {
        return Err(stale());
    }
    if first.edits.is_empty() {
        return Ok(output("unchanged", "Unverändert.", &first.plan, &[], &[]));
    }

    let writers = lock(&first)?;
    if matches!(
        &plan.change,
        super::ModelChange::Remove { .. }
            | super::ModelChange::Hide { .. }
            | super::ModelChange::Scan { prune: true, .. }
    ) {
        let home = crate::config_util::bound_home(ctx)?;
        let _base = ConfigWriter::open_locked(&home.home.join("config.toml"))
            .map_err(|_| stale())?;
        return super::with_stable_uses(
            ctx.service::<super::SharedModelUseSource>(),
            home,
            || apply_locked(ctx, plan, commit, &first, writers),
        );
    }
    apply_locked(ctx, plan, commit, &first, writers)
}

fn apply_locked(
    ctx: &OpContext,
    plan: &ChangePlan,
    commit: &mut Committer<'_>,
    first: &Prepared,
    mut writers: BTreeMap<PathBuf, ConfigWriter>,
) -> Result<OpOutput, OpError> {
    let current = prepare(ctx, &plan.change)?;
    if current.plan.digest != plan.digest
        || !current.plan.blocked_by.is_empty()
        || !same_files(&first.edits, &current.edits)
    {
        return Err(stale());
    }
    load(&mut writers, &current.edits)?;

    let mut saved: Vec<PathBuf> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut failure = None;
    for edit in &current.edits {
        match save(edit, &writers, commit) {
            Ok(warning) => {
                saved.push(edit.path.clone());
                warnings.extend(warning);
            }
            Err(reason) => {
                failure = Some((edit.path.clone(), reason));
                break;
            }
        }
    }
    if !saved.is_empty() && refresh_live(ctx, &current.edits[..saved.len()]).is_err() {
        warnings.push(STILL_RUNNING.to_owned());
    }
    if let Some((path, reason)) = failure {
        return Err(partial(&current.edits, saved.len(), &path, &reason));
    }
    Ok(output(
        "applied",
        "Gespeichert.",
        &current.plan,
        &saved,
        &warnings,
    ))
}

fn stale() -> OpError {
    OpError::Execution(crate::settings::STALE_CHANGE.to_owned())
}

fn blocked(reasons: &[Blocked]) -> OpError {
    let reasons: Vec<String> = reasons.iter().map(Blocked::text).collect();
    OpError::Execution(format!("Nichts geändert. {}", reasons.join("; ")))
}

fn same_files(left: &[FileEdit], right: &[FileEdit]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| left == right)
}

/// Sperrt die `config.toml` des Profils und jede vorhandene Datei, die sich
/// ändert. Die Änderungen stehen schon in der festen Reihenfolge. Eine neue
/// Modelldatei wird erst beim Schreiben geöffnet, sonst entstünden Reste.
fn lock(prepared: &Prepared) -> Result<BTreeMap<PathBuf, ConfigWriter>, OpError> {
    let mut writers = BTreeMap::new();
    let config = std::iter::once(&prepared.config_path);
    let others = prepared
        .edits
        .iter()
        .filter(|edit| edit.kind != FileKind::Config)
        .filter(|edit| edit.before.is_some() || edit.kind == FileKind::Prefs)
        .map(|edit| &edit.path);
    for path in config.chain(others) {
        let writer = ConfigWriter::open_locked(path).map_err(|error| {
            OpError::Execution(format!(
                "'{}': {}; nichts geändert",
                path.display(),
                write_error(&error)
            ))
        })?;
        writers.insert(path.clone(), writer);
    }
    Ok(writers)
}

/// Überträgt alle neuen Inhalte in die gesperrten Schreiber und vergleicht den
/// Ausgangsstand. Danach kann nur noch das Speichern selbst scheitern.
fn load(writers: &mut BTreeMap<PathBuf, ConfigWriter>, edits: &[FileEdit]) -> Result<(), OpError> {
    for edit in edits {
        let on_disk = match fs::read_to_string(&edit.path) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(_) => return Err(stale()),
        };
        if on_disk != edit.before {
            return Err(stale());
        }
        let Some(writer) = writers.get_mut(&edit.path) else {
            if edit.before.is_some() || fs::symlink_metadata(&edit.path).is_ok() {
                return Err(stale());
            }
            continue;
        };
        if !same_values(
            &writer.document(),
            edit.before.as_deref().unwrap_or_default(),
        ) {
            return Err(stale());
        }
        if let Some(after) = &edit.after {
            transfer(writer, after).map_err(|_| {
                OpError::Execution(format!(
                    "'{}' lässt sich nicht sicher ändern; nichts geändert",
                    edit.path.display()
                ))
            })?;
        }
    }
    Ok(())
}

fn save(
    edit: &FileEdit,
    writers: &BTreeMap<PathBuf, ConfigWriter>,
    commit: &mut Committer<'_>,
) -> Result<Option<String>, String> {
    let path = edit.path.as_path();
    match (&edit.after, &edit.before, &edit.kind) {
        (None, Some(before), FileKind::Model(target)) => commit(&Commit::Delete {
            path,
            before,
            target,
        }),
        (None, _, _) => Err("nur Modelldateien werden gelöscht".to_owned()),
        (Some(after), _, _) => {
            if let Some(writer) = writers.get(path) {
                return commit(&Commit::Save { path, writer });
            }
            if fs::symlink_metadata(path).is_ok() {
                return Err("der Pfad ist inzwischen belegt".to_owned());
            }
            let mut writer =
                ConfigWriter::open_locked(path).map_err(|error| write_error(&error))?;
            if !writer.document().is_empty() {
                return Err("der Pfad ist inzwischen belegt".to_owned());
            }
            transfer(&mut writer, after)
                .map_err(|_| "der Inhalt lässt sich nicht übertragen".to_owned())?;
            commit(&Commit::Save {
                path,
                writer: &writer,
            })
        }
    }
}

/// Fehler nach dem ersten Versuch zu speichern: nennt jede Datei.
fn partial(edits: &[FileEdit], saved: usize, failed: &Path, reason: &str) -> OpError {
    let names = |edits: &[FileEdit]| {
        if edits.is_empty() {
            return "keine".to_owned();
        }
        let names: Vec<String> = edits
            .iter()
            .map(|edit| format!("'{}'", edit.path.display()))
            .collect();
        names.join(", ")
    };
    OpError::Execution(format!(
        "Nicht vollständig gespeichert. Gespeichert: {}. Fehlgeschlagen: '{}' ({reason}). \
         Nicht begonnen: {}. Dieselbe Änderung kann wiederholt werden.",
        names(&edits[..saved]),
        failed.display(),
        names(edits.get(saved + 1..).unwrap_or_default()),
    ))
}

fn output(
    status: &str,
    headline: &str,
    plan: &ChangePlan,
    saved: &[PathBuf],
    warnings: &[String],
) -> OpOutput {
    let mut lines = vec![headline.to_owned(), plan.to_text()];
    lines.extend(warnings.iter().map(|warning| format!("Hinweis: {warning}")));
    OpOutput {
        text: lines.join("\n"),
        data: Some(json!({
            "status": status,
            "saved": saved,
            "save_warnings": warnings,
            "plan": plan.to_json(),
        })),
    }
}

/// Überträgt den gespeicherten Stand in die laufende Ansicht, aber nur die
/// Felder, die diese Änderung betrifft: der Rest kann Startvorgaben enthalten,
/// die in keiner Datei stehen.
fn refresh_live(ctx: &OpContext, saved: &[FileEdit]) -> Result<(), OpError> {
    if ctx
        .service::<crate::live_config::SharedLiveConfig>()
        .is_none()
    {
        return Ok(());
    }
    let fresh = State::load(ctx)?.config;
    let roles = saved.iter().any(|edit| edit.kind == FileKind::Config);
    let providers: Vec<&str> = saved
        .iter()
        .filter_map(|edit| match &edit.kind {
            FileKind::Provider(name) => Some(name.as_str()),
            FileKind::Config | FileKind::Model(_) | FileKind::Prefs => None,
        })
        .collect();
    crate::live_config::mirror(ctx, |live| merge(live, fresh, roles, &providers));
    Ok(())
}

fn merge(live: &mut ResolvedConfig, fresh: ResolvedConfig, roles: bool, providers: &[&str]) {
    for name in providers {
        if let (Some(live), Some(fresh)) =
            (live.providers.get_mut(*name), fresh.providers.get(*name))
        {
            live.models.clone_from(&fresh.models);
        }
    }
    live.models = fresh.models;
    live.model_index = fresh.model_index;
    live.model_files = fresh.model_files;
    live.model_prefs = fresh.model_prefs;
    live.model_prefs_broken = fresh.model_prefs_broken;
    if roles {
        let (live, fresh) = (&mut live.harness, fresh.harness);
        live.default_provider = fresh.default_provider;
        live.default_model = fresh.default_model;
        live.uia_provider = fresh.uia_provider;
        live.uia_model = fresh.uia_model;
        live.uia_worker_model = fresh.uia_worker_model;
        live.uia_worker_models = fresh.uia_worker_models;
        live.internal_models = fresh.internal_models;
        live.session.title_model = fresh.session.title_model;
        live.reasoning = fresh.reasoning;
    }
    live.diagnostics = live.compute_diagnostics();
}
