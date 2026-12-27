//! Modelle und Zusammenstellungen verwalten: ansehen, planen, anwenden.
//!
//! Plan: `docs/planning/model-management/README.md`, Paket 3.
//!
//! # Regel
//! - Jede Änderung wird erst vollständig geplant ([`plan`]) und dann
//!   angewendet ([`apply`]). Die Vorschau nennt jede Datei, die geändert oder
//!   gelöscht wird, und jeden Grund, der die Änderung verhindert. Sie schreibt
//!   nichts, auch keine Sperrdatei.
//! - [`apply`] rechnet unter den Dateisperren neu und lehnt ab, sobald sich
//!   seit der Vorschau etwas geändert hat.
//! - Ein benutztes Modell wird nicht entfernt, solange der Aufrufer keinen
//!   Ersatz nennt. Einen Schalter zum Übergehen gibt es nicht. Ausblenden geht;
//!   das Modell bleibt dann sichtbar, bis es niemand mehr benutzt.
//! - Geschrieben wird allein im aktiven Profil. Dateien aus Home gehören allen
//!   Profilen und der Handy-App; sie werden genannt, nie geändert.
//!
//! # Wer das aufrufen darf
//! Dieses Modul registriert keine Operation und hat keine Fläche für das
//! Sprachmodell. Zusätzlich lehnt jede öffentliche Funktion einen Aufrufer der
//! Art „Modell“ oder „Operation“ ab. Wer eine Fläche anbindet, muss selbst
//! prüfen, ob sie ändern darf; Fernzugriff ist hier nirgends freigeschaltet.
//!
//! # Fehlertexte
//! Sie nennen Pfade und Schlüssel, nie Dateiinhalte oder die Texte fremder
//! Fehler: eine Anbieterdatei kann einen Schlüssel im Klartext enthalten.

mod change;
mod commit;
mod document;
mod draft;
mod line;
mod preset;
mod preset_view;
mod scan;
mod state;
mod test_call;
#[cfg(test)]
mod tests;
mod types;
mod uses;
mod view;
mod web;

use harw_operations::{OpContext, OpError, OpOutput};
use harw_types::{Principal, PrincipalKind};

pub use line::manage_line;
pub use preset_view::{PresetView, PresetViewState, PresetsView, presets_view};
pub use test_call::{
    ExactModelTest, ModelTestBackend, ModelTestCall, ModelTestFailure, ModelTestFuture,
    ModelTestReply, ModelTestResult, ModelTestUsage, SharedModelTestBackend, test_model,
    test_target,
};
pub use types::{
    Blocked, ChangePlan, ModelChange, OwnValues, PlanStep, ProviderUses, ScanCoverage, ScanReport,
    ScanUpdate, StepAction, VisibilityRule, usage_json,
};
pub use uses::{ModelUseSource, SharedModelUseSource};
pub use view::{ModelView, ModelsView, ProviderView, view};

use draft::{Draft, Prepared};
use state::State;
use uses::Sources;
pub(crate) use uses::with_stable_uses;

/// Plant eine Änderung, ohne etwas zu schreiben.
///
/// Ein Grund, der die Änderung verhindert, ist kein Fehler: er steht in
/// [`ChangePlan::blocked_by`].
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein gebundenes Home, oder der Aufrufer ist das
///   Sprachmodell.
/// - [`OpError::InvalidArguments`]: unbekannter Anbieter, unbekanntes Modell
///   oder unzulässige Werte.
/// - [`OpError::Execution`]: die Konfiguration ist nicht lesbar oder wäre nach
///   der Änderung ungültig.
pub fn plan(ctx: &OpContext, change: &ModelChange) -> Result<ChangePlan, OpError> {
    refuse_model(ctx)?;
    prepare(ctx, change).map(|prepared| prepared.plan)
}

/// Wendet eine Vorschau an.
///
/// # Errors
/// - Wie [`plan`].
/// - [`OpError::Execution`]: die Vorschau ist blockiert oder veraltet, eine
///   Datei ist gerade gesperrt, oder das Speichern scheitert. Sind dann schon
///   Dateien gespeichert, nennt der Text jede davon.
pub fn apply(ctx: &OpContext, plan: &ChangePlan) -> Result<OpOutput, OpError> {
    refuse_model(ctx)?;
    commit::apply_with(ctx, plan, &mut |step: &commit::Commit<'_>| step.run())
}

/// Alles, was den Anbieter `name` benutzt, ohne sein eigenes Testmodell.
///
/// # Errors
/// Wie [`plan`].
pub fn provider_uses(ctx: &OpContext, name: &str) -> Result<ProviderUses, OpError> {
    refuse_model(ctx)?;
    let state = State::load(ctx)?;
    state.provider(name)?;
    Sources::collect(ctx, &state).of_provider(&state, name)
}

/// Berechnet Vorschau und Dateiänderungen aus dem Stand auf der Platte.
fn prepare(ctx: &OpContext, change: &ModelChange) -> Result<Prepared, OpError> {
    let state = State::load(ctx)?;
    let sources = Sources::collect(ctx, &state);
    let mut draft = Draft::new(&state, &sources)?;
    let work = &mut draft;
    let result = match change {
        ModelChange::Add { target, values } => change::add(work, target, values),
        ModelChange::Edit {
            target,
            values,
            reset,
        } => change::edit(work, target, values, reset),
        ModelChange::Remove {
            target,
            replacement,
        } => change::remove(work, target, replacement.as_ref()),
        ModelChange::Show { provider, models } => change::show(work, provider, models),
        ModelChange::Hide {
            provider,
            models,
            replacement,
        } => change::hide(work, provider, models, replacement.as_ref()),
        ModelChange::MarkSeen { provider, models } => change::mark_seen(work, provider, models),
        ModelChange::SetRule { provider, rule } => change::set_rule(work, provider, rule),
        ModelChange::Favorite { target, on } => change::favorite(work, target, *on),
        ModelChange::Move { target, position } => change::move_to(work, target, *position),
        ModelChange::SetTestModel { target } => change::set_test_model(work, target),
        ModelChange::Scan {
            provider,
            reported,
            coverage,
            free_only,
            prune,
        } => scan::scan(
            work,
            &scan::Request {
                provider,
                reported,
                coverage: *coverage,
                free_only: *free_only,
                prune: *prune,
            },
        ),
        ModelChange::SavePreset { name, label } => preset::save(work, name, label.as_deref()),
        ModelChange::UsePreset { name } => preset::activate(work, name),
        ModelChange::DeletePreset { name } => preset::delete(work, name),
    };
    result?;
    draft.finish(change)
}

/// Das Sprachmodell verwaltet seine eigenen Modelle nie, auch nicht über eine
/// Operation, die es ausgelöst hat.
fn refuse_model(ctx: &OpContext) -> Result<(), OpError> {
    match ctx.service::<Principal>().map(Principal::kind) {
        Some(PrincipalKind::Model | PrincipalKind::Operation) => Err(OpError::NotAvailable(
            "Die Modellverwaltung steht nur Menschen offen".to_owned(),
        )),
        Some(PrincipalKind::Human | PrincipalKind::Channel) | None => Ok(()),
    }
}
