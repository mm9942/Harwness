//! Session-Titel per Modell (`generate_title`/`ensure_title`/`spawn_title_job`,
//! für gehostete Sessions [`HostedTitleJob`]).
//!
//! Deckt Session-Titel und Resume-Picker ab. Der Titel-Aufruf selbst
//! läuft über [`harw_core::one_shot::complete_text`] — ein einzelner
//! Modell-Aufruf ohne Werkzeuge und ohne Turn-Schleife (siehe dessen
//! Moduldoku), deshalb ist auch hier keine Freigabekette beteiligt.
//!
//! # Ablauf
//! [`generate_title`] baut aus einer [`TitleRequest`] einen kurzen
//! System-Prompt plus Nutzertext, ruft `complete_text` auf und säubert das
//! Ergebnis (erste Zeile, Anführungszeichen und Satzpunkt entfernt, auf 80
//! Zeichen gekürzt). [`ensure_title`] ist die Sidecar-Fassade darüber: sie
//! lädt/leitet [`harw_session_store::meta::load_or_derive`] ab, überspringt
//! Sessions, die bereits einen von Modell oder Nutzerin gesetzten Titel
//! tragen, und fällt sonst bei Fehler oder leerem Modell-Ergebnis auf
//! [`harw_session_store::meta::fallback_title`] zurück.
//! [`spawn_title_job`] startet `ensure_title` als eigenständigen
//! `tokio::spawn`-Task — der Aufrufer (z. B. der Turn-Loop nach der ersten
//! Antwort) wartet nie darauf; ein Fehlschlag landet nur im `tracing::warn!`.
//!
//! # Gehostete Sessions
//! [`HostedTitleJob`] ist der einmalige Titel-Versuch einer Session, die ein
//! Host führt. Anders als [`ensure_title`] schreibt er nie einen
//! Fallback-Titel: ohne Modell-Ergebnis bleibt der Chat ohne Titel. Er
//! schreibt nur über [`harw_session_store::meta::set_model_title_if_untitled`],
//! ein vorhandener Titel gewinnt also immer. Für Chats eines Projekts mit
//! eigenem Gedächtnis gilt [`hosted_title_model_selection`]: der
//! OpenRouter-Standard bekommt ihren Text nie.
//!
//! # Nebenläufigkeit
//! [`generate_title`] und [`ensure_title`] sind zustandslose `async fn`s.
//! [`spawn_title_job`] nimmt einen `Arc<dyn ModelProvider>` entgegen, damit
//! derselbe, im Root-Turn geteilte Provider (`crate::model::ModelSource`)
//! auch dem abgekoppelten Titel-Task zur Verfügung steht, ohne ihn zu klonen.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use harw_config::{
    InternalModelPoint, InternalModelSource, ResolvedConfig, ResolvedInternalModel,
    resolve_internal_model,
};
use harw_core::PinnedModelProvider;
use harw_core::model::ModelProvider;
use harw_core::one_shot::complete_text;
use harw_macros::HarwError;
use harw_session_store::{SessionMeta, SessionStoreError, TitleSource, meta};
use harw_types::{ModelId, ProviderId, SessionId};

/// Obergrenze für die vom Modell angeforderten Ausgabe-Tokens.
const TITLE_MAX_OUTPUT_TOKENS: u32 = 30;

/// Obergrenze für den in den Prompt aufgenommenen Ausschnitt der ersten
/// Nutzernachricht.
const MAX_FIRST_MESSAGE_CHARS: usize = 2000;

/// Obergrenze für den in den Prompt aufgenommenen Ausschnitt der ersten
/// Assistant-Antwort.
const MAX_REPLY_CHARS: usize = 500;

/// Obergrenze für den gesäuberten Titel.
const MAX_TITLE_CHARS: usize = 80;

/// Zeitlimit für den einen Modell-Aufruf eines [`HostedTitleJob`].
const HOSTED_TITLE_TIMEOUT: Duration = Duration::from_secs(60);

/// System-Prompt für die Titelgenerierung (siehe „Schritt 7" der Spec).
const TITLE_SYSTEM_PROMPT: &str = "Erzeuge einen Titel mit 3-6 Wörtern in der Sprache des Nutzers. Nur der Titel, keine Anführungszeichen, kein Punkt.";

/// Eingabe für [`generate_title`]: der Beginn einer Session, aus dem ein
/// Titel destilliert werden soll.
#[derive(Debug, Clone)]
pub struct TitleRequest {
    /// Session, für die ein Titel erzeugt werden soll.
    pub session_id: SessionId,
    /// Erste Nutzernachricht der Session (unbegrenzt; [`generate_title`]
    /// kürzt sie selbst auf [`MAX_FIRST_MESSAGE_CHARS`] Zeichen).
    pub first_user_message: String,
    /// Erste Assistant-Antwort der Session, falls zum Zeitpunkt des Aufrufs
    /// bereits vorhanden.
    pub first_assistant_reply: Option<String>,
}

/// Fehler von [`ensure_title`].
#[derive(Debug, HarwError)]
pub enum SessionTitleError {
    /// Der Sidecar (`<session-id>.meta.json`) konnte nicht gelesen oder
    /// geschrieben werden.
    #[from]
    Store(SessionStoreError),
}

/// Erzeugt per Modell-Aufruf einen kurzen Sitzungstitel.
///
/// # Description
/// Baut den Nutzerteil des Prompts aus `req.first_user_message` (gekürzt auf
/// [`MAX_FIRST_MESSAGE_CHARS`] Zeichen) und optional den ersten
/// [`MAX_REPLY_CHARS`] Zeichen von `req.first_assistant_reply`, ruft
/// [`complete_text`] mit [`TITLE_SYSTEM_PROMPT`] und
/// [`TITLE_MAX_OUTPUT_TOKENS`] auf und säubert das Ergebnis über
/// [`clean_title`]: nur die erste Zeile, Anführungszeichen entfernt,
/// abschließender Satzpunkt entfernt, auf [`MAX_TITLE_CHARS`] Zeichen
/// zeichensicher gekürzt.
///
/// # Returns
/// `Some(title)` bei einem nicht-leeren, gesäuberten Titel; `None`, wenn der
/// Modell-Aufruf fehlgeschlagen ist oder das gesäuberte Ergebnis leer war —
/// in beiden Fällen entscheidet der Aufrufer (siehe [`ensure_title`]) über
/// einen Fallback-Titel.
///
/// # Concurrency
/// `async fn`; führt genau den einen `.await` von [`complete_text`] aus.
pub async fn generate_title(
    provider: &dyn ModelProvider,
    model: &str,
    req: &TitleRequest,
) -> Option<String> {
    let mut user = truncate_chars(&req.first_user_message, MAX_FIRST_MESSAGE_CHARS);
    if let Some(reply) = req.first_assistant_reply.as_deref() {
        let reply_excerpt = truncate_chars(reply, MAX_REPLY_CHARS);
        if !reply_excerpt.is_empty() {
            if !user.is_empty() {
                user.push_str("\n\n");
            }
            user.push_str(&reply_excerpt);
        }
    }

    let raw = complete_text(
        provider,
        model,
        TITLE_SYSTEM_PROMPT,
        &user,
        TITLE_MAX_OUTPUT_TOKENS,
    )
    .await
    .ok()?;

    let cleaned = clean_title(&raw);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

/// Stellt sicher, dass eine Session einen Titel trägt, und liefert die
/// (ggf. aktualisierten) Metadaten.
///
/// # Description
/// Lädt/leitet den Sidecar über
/// [`harw_session_store::meta::load_or_derive`] ab. Trägt die Session
/// bereits einen Titel mit Herkunft [`TitleSource::Model`] oder
/// [`TitleSource::Manual`], wird nichts verändert. Sonst versucht diese
/// Funktion [`generate_title`]; bei Erfolg wird der Titel mit
/// [`TitleSource::Model`] gesetzt
/// ([`harw_session_store::meta::set_automatic_title_if_unresolved`]), sonst (Modell-Fehler oder
/// leeres Ergebnis) wird
/// [`harw_session_store::meta::fallback_title`] der ersten Nutzernachricht
/// mit [`TitleSource::Fallback`] gesetzt.
///
/// # Arguments
/// - `store_root` (`&Path`): Wurzel des Session-Stores (Sidecar-Verzeichnis).
/// - `id` (`&SessionId`): die zu betitelnde Session.
/// - `provider` (`&dyn ModelProvider`): Modell-Provider für [`generate_title`].
/// - `model` (`&str`): Modell-ID für den Titel-Aufruf.
///
/// # Returns
/// Die (ggf. aktualisierten) Sitzungs-Metadaten.
///
/// # Errors
/// [`SessionTitleError::Store`]: der Sidecar konnte nicht gelesen/abgeleitet
/// oder nicht geschrieben werden (siehe
/// [`harw_session_store::meta::load_or_derive`]/[`harw_session_store::meta::set_automatic_title_if_unresolved`]).
///
/// # Concurrency
/// `async fn`; die Sidecar-I/O ist synchron (kein `.await` darin), der
/// Modell-Aufruf in [`generate_title`] ist der einzige nebenläufige Schritt.
pub async fn ensure_title(
    store_root: &Path,
    id: &SessionId,
    provider: &dyn ModelProvider,
    model: &str,
) -> Result<SessionMeta, SessionTitleError> {
    let current = meta::load_or_derive(store_root, id)?;
    if matches!(
        current.title_source,
        TitleSource::Model | TitleSource::Manual
    ) {
        return Ok(current);
    }

    let first_user_message = current.first_user_message.clone().unwrap_or_default();
    // Ohne erste Nutzernachricht gibt es nichts zu betiteln; ein leerer
    // Fallback-Titel würde sonst als `title = ""` gespeichert und der Picker
    // zeigte weiter „(ohne Titel)“.
    if first_user_message.trim().is_empty() {
        return Ok(current);
    }
    let request = TitleRequest {
        session_id: id.clone(),
        first_user_message: first_user_message.clone(),
        first_assistant_reply: None,
    };

    let (title, model_generated) = match generate_title(provider, model, &request).await {
        Some(title) => (title, true),
        None => (meta::fallback_title(&first_user_message), false),
    };
    Ok(meta::set_automatic_title_if_unresolved(
        store_root,
        id,
        &title,
        model_generated,
    )?)
}

/// Wählt Provider/Modell-Pin für die Titel-Generierung nach den internen
/// Modellstellen (Addendum C, [`InternalModelPoint::SessionTitle`]).
///
/// # Description
/// Löst die Stelle über [`resolve_internal_model`] auf. Der Resolver deckt
/// das Legacy-`[session] title_model` bereits selbst als Regel (c) ab, ein
/// gesondertes Nachschlagen entfällt hier also. Ist die aufgelöste Stelle
/// das Hauptmodell ([`ResolvedInternalModel::is_main_model`](harw_config::ResolvedInternalModel::is_main_model)),
/// bleibt der Aufrufer unverändert bei seinem eigenen Modell (z. B. dem
/// aktiven Sitzungsmodell) — genau das bisherige Verhalten vor Addendum C.
///
/// # Arguments
/// - `config` (`&ResolvedConfig`): die aufgelöste Konfiguration, aus der die
///   Stelle aufgelöst wird.
///
/// # Returns
/// `Some((provider_id, model_id))`, wenn [`spawn_title_job`] den
/// Modell-Anbieter über [`PinnedModelProvider`] fest verdrahten soll (Regel
/// (a)/(d) aus Addendum C: `Explicit` oder `OpenRouterDefault`); `None` für
/// `MainModel` (Legacy-Pfad, kein Pin).
pub fn title_model_selection(config: &ResolvedConfig) -> Option<(Option<ProviderId>, ModelId)> {
    let resolved = resolve_internal_model(config, InternalModelPoint::SessionTitle);
    pin_of(&resolved)
}

/// Wie [`title_model_selection`], für eine gehostete Session.
///
/// # Description
/// Gehört der Chat zu einem Projekt mit eigenem Gedächtnis (`own_memory`),
/// zählt nur eine ausdrückliche Wahl ([`InternalModelSource::Explicit`]). Der
/// stillschweigende OpenRouter-Standard darf den Text eines solchen Chats nie
/// bekommen; der Titel kommt dann vom eigenen Modell des Chats.
///
/// # Arguments
/// - `config` (`&ResolvedConfig`): die Konfiguration, mit der die Session
///   läuft.
/// - `own_memory` (`bool`): `true` auch dann, wenn die Zuordnung der Session
///   nicht lesbar ist.
///
/// # Returns
/// Wie [`title_model_selection`].
pub fn hosted_title_model_selection(
    config: &ResolvedConfig,
    own_memory: bool,
) -> Option<(Option<ProviderId>, ModelId)> {
    let resolved = resolve_internal_model(config, InternalModelPoint::SessionTitle);
    if own_memory && resolved.source != InternalModelSource::Explicit {
        return None;
    }
    pin_of(&resolved)
}

/// Pin einer aufgelösten Stelle; `None` für das Hauptmodell.
fn pin_of(resolved: &ResolvedInternalModel) -> Option<(Option<ProviderId>, ModelId)> {
    if resolved.is_main_model() {
        return None;
    }
    let provider_id = resolved.provider.as_deref().map(ProviderId::from);
    let model_id = resolved.model.as_deref().map(ModelId::from)?;
    Some((provider_id, model_id))
}

/// Hüllt `provider` in einen [`PinnedModelProvider`] und ersetzt `model`, wenn
/// ein Pin gesetzt ist; sonst bleibt beides unverändert.
fn with_title_pin(
    provider: Arc<dyn ModelProvider>,
    model: String,
    pin: Option<(Option<ProviderId>, ModelId)>,
) -> (Arc<dyn ModelProvider>, String) {
    match pin {
        Some((provider_id, model_id)) => {
            let model = model_id.as_str().to_owned();
            let pinned = PinnedModelProvider::new(provider, provider_id, Some(model_id));
            (Arc::new(pinned), model)
        }
        None => (provider, model),
    }
}

/// Startet [`ensure_title`] als abgekoppelten `tokio::spawn`-Task.
///
/// # Description
/// Der Aufrufer wartet nie auf diesen Task: ein Fehlschlag von
/// [`ensure_title`] wird nur per `tracing::warn!` protokolliert, nie
/// zurückgegeben oder propagiert. Nimmt `Arc<dyn ModelProvider>` entgegen,
/// damit derselbe Root-Provider ohne Klon in den `'static`-Task wandert
/// (siehe Moduldoku „Nebenläufigkeit").
///
/// Ist `pin` gesetzt (siehe [`title_model_selection`]), wird `provider` vor
/// dem Aufruf in einen [`PinnedModelProvider`] gehüllt und `model` durch die
/// aufgelöste Modell-ID ersetzt — die interne Modellstelle
/// [`InternalModelPoint::SessionTitle`] gewinnt dann über das vom Aufrufer
/// übergebene `model` (Addendum C, Regel 4: „Explizite Wahl gewinnt immer").
/// Ist `pin` `None`, bleibt das bisherige Verhalten unverändert: `provider`
/// und `model` gehen unverändert an [`ensure_title`].
///
/// # Arguments
/// - `store_root` (`PathBuf`): Wurzel des Session-Stores; wird in den Task
///   verschoben.
/// - `id` (`SessionId`): die zu betitelnde Session; wird in den Task
///   verschoben.
/// - `provider` (`Arc<dyn ModelProvider>`): geteilter Root-Provider.
/// - `model` (`String`): Modell-ID für den Titel-Aufruf (Legacy-Pfad, wenn
///   `pin` `None` ist).
/// - `pin` (`Option<(Option<ProviderId>, ModelId)>`): das Ergebnis von
///   [`title_model_selection`], vom Aufrufer einmal pro Job aufgelöst.
///
/// # Concurrency
/// Spawnt einen `tokio`-Task auf dem aktuellen Runtime-Handle; erfordert
/// deshalb einen laufenden `tokio`-Executor-Kontext beim Aufruf. Panics
/// innerhalb des Tasks werden vom `JoinHandle` verschluckt (nicht abgefragt)
/// — bewusst, weil der Aufrufer nie auf den Task wartet.
pub fn spawn_title_job(
    store_root: PathBuf,
    id: SessionId,
    provider: Arc<dyn ModelProvider>,
    model: String,
    pin: Option<(Option<ProviderId>, ModelId)>,
) {
    let _handle = tokio::spawn(async move {
        let (effective_provider, effective_model) = with_title_pin(provider, model, pin);
        if let Err(error) = ensure_title(
            &store_root,
            &id,
            effective_provider.as_ref(),
            &effective_model,
        )
        .await
        {
            tracing::warn!(
                session = %id,
                error = %error,
                "session title generation failed; leaving fallback/existing title in place"
            );
        }
    });
}

/// Der einmalige Titel-Versuch einer gehosteten Session.
///
/// Kein `Debug`: der Provider und die Session gehören in keine Ausgabe.
pub struct HostedTitleJob {
    /// Gemeinsame Wurzel des Session-Stores; der Store findet den Bereich
    /// eines Projekts mit eigenem Gedächtnis selbst.
    pub store_root: PathBuf,
    /// Die zu betitelnde Session.
    pub session_id: SessionId,
    /// Provider der Session.
    pub provider: Arc<dyn ModelProvider>,
    /// Ergebnis von [`hosted_title_model_selection`].
    pub pin: Option<(Option<ProviderId>, ModelId)>,
    /// Ob der Host den Chat noch als offen und ohne Titel kennt. Ein bei der
    /// Erstellung vergebener Titel steht nur beim Host, nicht im Sidecar.
    pub still_open: Arc<dyn Fn() -> bool + Send + Sync>,
}

impl HostedTitleJob {
    /// Startet den Versuch als abgekoppelten `tokio::spawn`-Task.
    ///
    /// # Description
    /// Kehrt sofort zurück; der Turn wartet nie auf den Titel. Ein
    /// Speicherfehler wird ohne Session, Titel, Pfad und Fehlertext
    /// protokolliert.
    ///
    /// # Arguments
    /// - `first_user_message` (`String`): erste Nutzernachricht des Chats.
    /// - `model` (`Option<String>`): Modell, mit dem der Chat läuft; `None` =
    ///   das feste Modell des Providers. Ohne beides und ohne Pin gibt es
    ///   keinen Versuch.
    ///
    /// # Concurrency
    /// Erfordert einen laufenden `tokio`-Executor-Kontext beim Aufruf.
    pub fn spawn(self, first_user_message: String, model: Option<String>) {
        let _handle = tokio::spawn(async move {
            if self.run(first_user_message, model).await.is_err() {
                tracing::warn!("hosted session title not stored; the session stays untitled");
            }
        });
    }

    /// Führt den Versuch aus; `Ok(true)` nur, wenn der Titel geschrieben wurde.
    async fn run(
        self,
        first_user_message: String,
        model: Option<String>,
    ) -> Result<bool, SessionTitleError> {
        let Self {
            store_root,
            session_id,
            provider,
            pin,
            still_open,
        } = self;
        if first_user_message.trim().is_empty() || !still_open() {
            return Ok(false);
        }
        let current = meta::load_or_derive(&store_root, &session_id)?;
        if current.title.is_some() || current.title_source != TitleSource::None {
            return Ok(false);
        }
        let Some(model) = pin
            .as_ref()
            .map(|(_, pinned)| pinned.as_str().to_owned())
            .or(model)
            .or_else(|| provider.pinned_model_id())
        else {
            return Ok(false);
        };
        let (provider, model) = with_title_pin(provider, model, pin);
        let request = TitleRequest {
            session_id: session_id.clone(),
            first_user_message,
            first_assistant_reply: None,
        };
        let generated = tokio::time::timeout(
            HOSTED_TITLE_TIMEOUT,
            generate_title(provider.as_ref(), &model, &request),
        )
        .await;
        // Zeitlimit, Modell-Fehler und leeres Ergebnis: kein Titel, kein
        // zweiter Versuch.
        let Ok(Some(title)) = generated else {
            return Ok(false);
        };
        if !still_open() {
            return Ok(false);
        }
        Ok(meta::set_model_title_if_untitled(&store_root, &session_id, &title)?.is_some())
    }
}

/// Säubert eine rohe Modell-Antwort zu einem anzeigbaren Titel.
///
/// # Description
/// Nimmt nur die erste Zeile, entfernt alle Anführungszeichen-Varianten
/// (`"`, `'` sowie typografische Varianten), trimmt Leerraum, entfernt einen
/// abschließenden Satzpunkt (`.`) und kürzt zeichensicher auf
/// [`MAX_TITLE_CHARS`] Zeichen.
fn clean_title(raw: &str) -> String {
    let first_line = raw.lines().next().unwrap_or("").trim();
    let without_quotes: String = first_line
        .chars()
        .filter(|c| !matches!(c, '"' | '\'' | '„' | '“' | '”' | '‚' | '‘' | '’'))
        .collect();
    let trimmed = without_quotes.trim();
    let without_period = trimmed.trim_end_matches('.').trim();
    truncate_chars(without_period, MAX_TITLE_CHARS)
}

/// Kürzt `input` zeichensicher (Unicode-Codepoints, nie mitten in einem
/// Mehrbyte-Zeichen) auf höchstens `max_chars` Zeichen.
fn truncate_chars(input: &str, max_chars: usize) -> String {
    if input.chars().count() <= max_chars {
        input.to_owned()
    } else {
        input.chars().take(max_chars).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_core::model::{ModelError, ModelFuture, ModelRequest, ModelResponse};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// Stub-Provider für die Tests dieses Moduls: liefert `reply`
    /// unverändert zurück, unabhängig vom eingehenden `ModelRequest`.
    struct StubProvider {
        reply: Result<String, ()>,
    }

    impl ModelProvider for StubProvider {
        fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
            let outcome = self.reply.clone();
            Box::pin(async move {
                match outcome {
                    Ok(text) => Ok(ModelResponse::text(text)),
                    Err(()) => Err(ModelError::RequestFailed("stub failure".to_owned())),
                }
            })
        }
    }

    fn runtime() -> TestResult<tokio::runtime::Runtime> {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(ctx("current-thread runtime"))
    }

    /// Seeds a sidecar with a first user message, without this test module
    /// needing to name `jiff::Timestamp` itself (harw-runtime does not
    /// depend on `jiff` directly): the timestamps come untouched from
    /// [`meta::load_or_derive`]'s own fresh-`SessionMeta` construction.
    fn seed_meta(root: &Path, id: &SessionId, first_user_message: &str) -> TestResult {
        let mut current = meta::load_or_derive(root, id).map_err(ctx("fresh meta derives"))?;
        current.first_user_message = Some(first_user_message.to_owned());
        meta::save(root, &current).map_err(ctx("seed meta saves"))
    }

    #[test]
    fn ensure_title_sets_a_model_title_on_success() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Wie baue ich einen Titel-Generator?")?;
        let provider = StubProvider {
            reply: Ok("Titel Generator Bauen".to_owned()),
        };

        let result = runtime()?
            .block_on(ensure_title(temp.path(), &session, &provider, "test-model"))
            .map_err(ctx("ensure_title succeeds"))?;

        assert_eq!(result.title_source, TitleSource::Model);
        assert_eq!(result.title.as_deref(), Some("Titel Generator Bauen"));
        Ok(())
    }

    #[test]
    fn ensure_title_falls_back_to_the_first_message_on_provider_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht als Fallback-Quelle")?;
        let provider = StubProvider { reply: Err(()) };

        let result = runtime()?
            .block_on(ensure_title(temp.path(), &session, &provider, "test-model"))
            .map_err(ctx("ensure_title succeeds even on provider error"))?;

        let expected_fallback = meta::fallback_title("Erste Nachricht als Fallback-Quelle");
        assert_eq!(result.title_source, TitleSource::Fallback);
        assert_eq!(result.title.as_deref(), Some(expected_fallback.as_str()));
        Ok(())
    }

    #[test]
    fn ensure_title_does_not_overwrite_an_existing_model_title() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        meta::set_title(
            temp.path(),
            &session,
            "Bestehender Titel",
            TitleSource::Model,
        )
        .map_err(ctx("seed title"))?;
        let provider = StubProvider {
            reply: Ok("Anderer Titel Vom Modell".to_owned()),
        };

        let result = runtime()?
            .block_on(ensure_title(temp.path(), &session, &provider, "test-model"))
            .map_err(ctx("ensure_title succeeds"))?;

        assert_eq!(result.title_source, TitleSource::Model);
        assert_eq!(result.title.as_deref(), Some("Bestehender Titel"));
        Ok(())
    }

    #[test]
    fn ensure_title_preserves_a_manual_rename_during_model_generation() -> TestResult {
        struct RenamingProvider<'a> {
            root: &'a Path,
            session: &'a SessionId,
        }
        impl ModelProvider for RenamingProvider<'_> {
            fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
                Box::pin(async move {
                    meta::set_title(
                        self.root,
                        self.session,
                        "Neuer Titel von Hand",
                        TitleSource::Manual,
                    )
                    .map_err(|error| ModelError::RequestFailed(error.to_string()))?;
                    Ok(ModelResponse::text("Verspäteter Modelltitel".to_owned()))
                })
            }
        }
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Eine erste Nachricht")?;
        let provider = RenamingProvider {
            root: temp.path(),
            session: &session,
        };
        let result = runtime()?
            .block_on(ensure_title(temp.path(), &session, &provider, "test-model"))
            .map_err(ctx("ensure_title succeeds"))?;
        assert_eq!(result.title_source, TitleSource::Manual);
        assert_eq!(result.title.as_deref(), Some("Neuer Titel von Hand"));
        Ok(())
    }

    #[test]
    fn ensure_title_does_not_overwrite_a_manual_title() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        meta::set_title(
            temp.path(),
            &session,
            "Von Hand Gesetzt",
            TitleSource::Manual,
        )
        .map_err(ctx("seed title"))?;
        let provider = StubProvider {
            reply: Ok("Anderer Titel Vom Modell".to_owned()),
        };

        let result = runtime()?
            .block_on(ensure_title(temp.path(), &session, &provider, "test-model"))
            .map_err(ctx("ensure_title succeeds"))?;

        assert_eq!(result.title_source, TitleSource::Manual);
        assert_eq!(result.title.as_deref(), Some("Von Hand Gesetzt"));
        Ok(())
    }

    #[test]
    fn generate_title_strips_quotes_and_uses_only_the_first_line() -> TestResult {
        let provider = StubProvider {
            reply: Ok("\"Mein Toller Titel\".\nZweite Zeile wird ignoriert".to_owned()),
        };
        let request = TitleRequest {
            session_id: SessionId::from_str("session-a"),
            first_user_message: "Erste Nachricht".to_owned(),
            first_assistant_reply: None,
        };

        let title = runtime()?
            .block_on(generate_title(&provider, "test-model", &request))
            .ok_or(TestError::Missing("cleaned title is non-empty"))?;

        assert_eq!(title, "Mein Toller Titel");
        Ok(())
    }

    #[test]
    fn generate_title_returns_none_for_a_blank_cleaned_result() -> TestResult {
        let provider = StubProvider {
            reply: Ok("\"'.".to_owned()),
        };
        let request = TitleRequest {
            session_id: SessionId::from_str("session-a"),
            first_user_message: "Erste Nachricht".to_owned(),
            first_assistant_reply: None,
        };

        let title = runtime()?.block_on(generate_title(&provider, "test-model", &request));

        assert_eq!(title, None);
        Ok(())
    }

    #[test]
    fn generate_title_returns_none_on_provider_error() -> TestResult {
        let provider = StubProvider { reply: Err(()) };
        let request = TitleRequest {
            session_id: SessionId::from_str("session-a"),
            first_user_message: "Erste Nachricht".to_owned(),
            first_assistant_reply: None,
        };

        let title = runtime()?.block_on(generate_title(&provider, "test-model", &request));

        assert_eq!(title, None);
        Ok(())
    }

    /// Antwortet mit einem Titel, zählt die Aufrufe und führt vorher `during`
    /// aus.
    struct HookedProvider {
        calls: AtomicUsize,
        during: Box<dyn Fn() + Send + Sync>,
    }

    impl HookedProvider {
        fn new(during: impl Fn() + Send + Sync + 'static) -> Arc<Self> {
            Arc::new(Self {
                calls: AtomicUsize::new(0),
                during: Box::new(during),
            })
        }
    }

    impl ModelProvider for HookedProvider {
        fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::SeqCst);
                (self.during)();
                Ok(ModelResponse::text("Titel Vom Modell".to_owned()))
            })
        }
    }

    /// Lässt einen Versuch laufen und liefert sein Ergebnis samt Sidecar.
    fn run_hosted(
        root: &Path,
        session: &SessionId,
        provider: Arc<dyn ModelProvider>,
        still_open: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> TestResult<(bool, SessionMeta)> {
        let job = HostedTitleJob {
            store_root: root.to_path_buf(),
            session_id: session.clone(),
            provider,
            pin: None,
            still_open,
        };
        let stored = runtime()?
            .block_on(job.run("Erste Nachricht".to_owned(), Some("test-model".to_owned())))
            .map_err(ctx("hosted title job runs"))?;
        let meta = meta::load_or_derive(root, session).map_err(ctx("meta loads"))?;
        Ok((stored, meta))
    }

    #[test]
    fn a_hosted_title_is_stored_as_a_model_title() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        let provider = HookedProvider::new(|| {});

        let (stored, meta) =
            run_hosted(temp.path(), &session, provider.clone(), Arc::new(|| true))?;
        assert!(stored);
        assert_eq!(meta.title_source, TitleSource::Model);
        assert_eq!(meta.title.as_deref(), Some("Titel Vom Modell"));

        // Ein vorhandener Titel kostet keinen weiteren Aufruf.
        let (stored, _) = run_hosted(temp.path(), &session, provider.clone(), Arc::new(|| true))?;
        assert!(!stored);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[test]
    fn a_failed_hosted_title_leaves_the_session_untitled() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        let provider = Arc::new(StubProvider { reply: Err(()) });

        let (stored, meta) = run_hosted(temp.path(), &session, provider, Arc::new(|| true))?;
        assert!(!stored);
        assert_eq!(meta.title, None);
        assert_eq!(meta.title_source, TitleSource::None);
        Ok(())
    }

    #[test]
    fn a_manual_rename_during_hosted_generation_wins() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        let (root, id) = (temp.path().to_path_buf(), session.clone());
        let provider = HookedProvider::new(move || {
            let _ = meta::set_title(&root, &id, "Titel von Hand", TitleSource::Manual);
        });

        let (stored, meta) = run_hosted(temp.path(), &session, provider, Arc::new(|| true))?;
        assert!(!stored);
        assert_eq!(meta.title_source, TitleSource::Manual);
        assert_eq!(meta.title.as_deref(), Some("Titel von Hand"));
        Ok(())
    }

    #[test]
    fn a_session_the_host_no_longer_offers_gets_no_title() -> TestResult {
        let temp = tempfile::tempdir()?;
        let session = SessionId::from_str("session-a");
        seed_meta(temp.path(), &session, "Erste Nachricht")?;
        let provider = HookedProvider::new(|| {});
        let (stored, _) = run_hosted(temp.path(), &session, provider.clone(), Arc::new(|| false))?;
        assert!(!stored);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 0);

        // Der Host vergibt während des Aufrufs einen Titel oder schließt.
        let open = Arc::new(AtomicBool::new(true));
        let closing = Arc::clone(&open);
        let provider = HookedProvider::new(move || closing.store(false, Ordering::SeqCst));
        let (stored, meta) = run_hosted(
            temp.path(),
            &session,
            provider.clone(),
            Arc::new(move || open.load(Ordering::SeqCst)),
        )?;
        assert!(!stored);
        assert_eq!(provider.calls.load(Ordering::SeqCst), 1);
        assert_eq!(meta.title, None);
        assert_eq!(meta.title_source, TitleSource::None);
        Ok(())
    }

    #[test]
    fn own_memory_ignores_the_openrouter_default_but_keeps_an_explicit_choice() -> TestResult {
        let provider: harw_config::ProviderToml = toml::from_str(
            "name = \"openrouter\"\napi = \"openrouter-chat\"\nbase_url = \"https://openrouter.ai/api/v1\"\nauth = \"env:OPENROUTER_API_KEY\"\n",
        )
        .map_err(ctx("provider fixture"))?;
        let mut config = ResolvedConfig::default();
        config
            .providers
            .insert(harw_config::OPENROUTER_PROVIDER.to_owned(), provider);
        let (provider_id, _) = hosted_title_model_selection(&config, false)
            .ok_or(TestError::Missing("the default applies to ordinary chats"))?;
        assert_eq!(
            provider_id.as_ref().map(ProviderId::as_str),
            Some(harw_config::OPENROUTER_PROVIDER)
        );
        assert_eq!(hosted_title_model_selection(&config, true), None);

        config.harness.session.title_model = Some("chosen-model".to_owned());
        for own_memory in [false, true] {
            let (_, model) = hosted_title_model_selection(&config, own_memory)
                .ok_or(TestError::Missing("the explicit choice"))?;
            assert_eq!(model.as_str(), "chosen-model");
        }
        Ok(())
    }
}
