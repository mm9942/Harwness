//! Two disjoint provider constructors. A strict private request cannot load
//! HTTP configuration, look up a credential or enter the hosted router.

use harw_core::ModelProvider;
use harw_runtime::{model::PersonalWorkAdmission, personal_recall::processor_route_for_config};
use harw_types::{ModelId, ProviderId};

use super::*;

const LOCAL_GGUF: &str = "local-gguf";
const INVALID: &str =
    "Gewähltes Modell, Anbieterziel oder lokale Modellbindung ist nicht verfügbar.";

/// Installed adapters with an exact one-shot route. Responses requests are
/// sent with `store: false` and never refer to a server-side conversation.
fn supported_api(api: &str) -> bool {
    matches!(
        api,
        "openai-chat" | "openai-responses" | "ollama" | "anthropic-messages"
    )
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Destination {
    provider: ProviderId,
    model: ModelId,
    endpoint: String,
    api: String,
    binding: String,
}

impl Destination {
    pub(in super::super) fn valid_remote_use(&self) -> bool {
        if self.binding.parse::<ContentDigest>().is_err()
            || self.provider.as_str().len() > 96
            || self.model.as_str().len() > 128
            || self.endpoint.len() > 300
        {
            return false;
        }
        if self.provider.as_str() == LOCAL_GGUF {
            return self.api == LOCAL_GGUF
                && self.endpoint == "in-process"
                && valid_fact_name(self.model.as_str());
        }
        supported_api(&self.api)
            && reqwest::Url::parse(&self.endpoint).is_ok_and(|url| {
                url.host_str().is_some()
                    && matches!(url.scheme(), "http" | "https")
                    && url.origin().ascii_serialization() == self.endpoint
            })
    }

    #[cfg(feature = "onion-internal-probe")]
    pub(in super::super) fn authorize_mount(
        &self,
        source: harw_memory::routing::MemorySpaceRef<'_>,
        node: &str,
    ) -> Result<(), HostError> {
        use harw_memory::routing::{
            MemoryProcessingMode, ProcessorDestination, RemoteProcessingAuthority, RemoteProcessor,
            validate_memory_processing,
        };
        if !self.valid_remote_use() {
            return Err(HostError::Revoked);
        }
        if self.api == LOCAL_GGUF {
            return validate_memory_processing(
                source,
                node,
                MemoryProcessingMode::LocalOnly,
                ProcessorDestination::InProcess,
                None,
            )
            .map_err(|_| HostError::Revoked);
        }
        let processor = RemoteProcessor {
            route: &self.binding,
            provider: &self.provider,
            model: &self.model,
        };
        let authority = RemoteProcessingAuthority::from_verified_route(source, node, processor);
        validate_memory_processing(
            source,
            node,
            MemoryProcessingMode::PermitAuthorizedRemoteInference,
            ProcessorDestination::RemoteInference(processor),
            Some(&authority),
        )
        .map_err(|_| HostError::Revoked)
    }
    /// Called only under the exact, live single-use approval for this turn.
    /// The common memory policy still places an independent upper bound on
    /// every admitted source, including mixed private and legacy inputs.
    pub(super) fn authorize(
        &self,
        context: &Context<'_>,
        state: &State,
        sources: &[Source],
    ) -> Result<(), HostError> {
        use harw_memory::routing::{
            MemoryProcessingMode, MemorySpaceRef, MemoryStorageScope, ProcessorDestination,
            RemoteProcessingAuthority, RemoteProcessor, validate_memory_processing,
        };
        let embedded = self.api == LOCAL_GGUF;
        if state.namespace.mode == Mode::Hosted
            || (state.namespace.mode == Mode::Private && !embedded)
            || embedded != (self.provider.as_str() == LOCAL_GGUF)
        {
            return Err(HostError::Revoked);
        }
        let owner = state.namespace.id.to_string();
        let node = context.catalog.coordinator_node.as_str();
        let processor = RemoteProcessor {
            route: &self.binding,
            provider: &self.provider,
            model: &self.model,
        };
        for claim in sources {
            let space = state.online(&claim.selector.space)?;
            let scope = match (state.namespace.mode, &space.external) {
                (Mode::Private, None) => MemoryStorageScope::PrivateLocal,
                (Mode::Local, Some(source)) => MemoryStorageScope::LegacyFacts(source.scope()),
                (Mode::Local, None) => MemoryStorageScope::DeviceLocal,
                _ => return Err(HostError::Revoked),
            };
            let mount = MemorySpaceRef {
                scope,
                owner: &owner,
                space: &claim.selector.space,
                storage_node: node,
            };
            let (mode, destination, authority) = if embedded {
                (
                    MemoryProcessingMode::LocalOnly,
                    ProcessorDestination::InProcess,
                    None,
                )
            } else {
                (
                    MemoryProcessingMode::PermitAuthorizedRemoteInference,
                    ProcessorDestination::RemoteInference(processor),
                    Some(RemoteProcessingAuthority::from_verified_route(
                        mount, node, processor,
                    )),
                )
            };
            validate_memory_processing(mount, node, mode, destination, authority.as_ref())
                .map_err(|_| HostError::Revoked)?;
        }
        Ok(())
    }
}

pub(in super::super) struct Resolved {
    pub(in super::super) destination: Destination,
    backend: Backend,
}

enum Backend {
    Api,
    #[cfg(feature = "uia-local-llama")]
    Embedded(embedded::Model),
}

impl Resolved {
    pub(super) fn load(home: &Path, mode: Mode, query: &Ask) -> Result<Self, String> {
        Self::select(home, mode, &query.provider, &query.model, query.allow_api)
    }

    pub(in super::super) fn select(
        home: &Path,
        mode: Mode,
        provider_id: &str,
        model_id: &str,
        allow_api: bool,
    ) -> Result<Self, String> {
        let provider = ProviderId::try_from_str(provider_id).map_err(|_| INVALID)?;
        let model = ModelId::try_from_str(model_id).map_err(|_| INVALID)?;
        if mode == Mode::Hosted {
            return Err(INVALID.into());
        }
        if provider_id == LOCAL_GGUF {
            if allow_api || !valid_fact_name(model_id) {
                return Err(INVALID.into());
            }
            #[cfg(feature = "uia-local-llama")]
            {
                let file = embedded::Model::open(home, model_id)?;
                let destination = Destination {
                    provider,
                    model,
                    api: LOCAL_GGUF.to_owned(),
                    endpoint: "in-process".into(),
                    binding: file.binding.clone(),
                };
                return Ok(Self {
                    destination,
                    backend: Backend::Embedded(file),
                });
            }
            #[cfg(not(feature = "uia-local-llama"))]
            return Err(
                "Für lokale GGUF-Inferenz wird die Funktion uia-local-llama benötigt.".into(),
            );
        }
        // Even a loopback service is an independent process with its own
        // network and logging policy. It never satisfies the private preset.
        if mode != Mode::Local || !allow_api {
            return Err("API-Inferenz verlangt den Modus local und --allow-api.".into());
        }
        let (destination, _) = api(home, &provider, &model)?;
        Ok(Self {
            destination,
            backend: Backend::Api,
        })
    }

    pub(in super::super) fn current(&self, home: &Path) -> bool {
        let route = &self.destination;
        match &self.backend {
            Backend::Api => {
                api(home, &route.provider, &route.model).is_ok_and(|(current, _)| current == *route)
            }
            #[cfg(feature = "uia-local-llama")]
            Backend::Embedded(file) => file.current(home, route.model.as_str()),
        }
    }

    pub(super) fn provider(
        &self,
        home: &Path,
        admission: PersonalWorkAdmission,
    ) -> Result<Arc<dyn ModelProvider>, String> {
        let route = &self.destination;
        match &self.backend {
            Backend::Api => {
                let (current, config) = api(home, &route.provider, &route.model)?;
                if current != *route || !admission() {
                    return Err(INVALID.into());
                }
                let resolver = crate::secret_store::open_personal_uia_secret_resolver(
                    home,
                    &config,
                    &route.provider,
                )
                .map_err(|_| INVALID)?;
                harw_runtime::model::build_personal_work_model(
                    home,
                    &config,
                    &route.provider,
                    &route.model,
                    resolver
                        .as_ref()
                        .map(|value| value as &dyn harw_runtime::SecretResolver),
                    admission,
                )
                .map_err(|_| INVALID.into())
            }
            #[cfg(feature = "uia-local-llama")]
            Backend::Embedded(file) => {
                if !admission() || !file.current(home, route.model.as_str()) {
                    return Err(INVALID.into());
                }
                file.provider(route.model.as_str())
            }
        }
    }
}

fn api(
    home: &Path,
    provider: &ProviderId,
    model: &ModelId,
) -> Result<(Destination, harw_config::ResolvedConfig), String> {
    let path =
        harw_home::profile_dir(home, &harw_home::active_profile_name(home)).map_err(|_| INVALID)?;
    let config = crate::personal_uia_recall::ProcessorRoutePolicy::new(home, &path)
        .and_then(|policy| policy.load())
        .map_err(|_| INVALID)?;
    let installed = config.providers.get(provider.as_str()).ok_or(INVALID)?;
    if !supported_api(&installed.api) {
        return Err(INVALID.into());
    }
    let endpoint = harw_provider_http::ExactRequestAdmission::effective_endpoint(installed)
        .map_err(|_| INVALID)?;
    let url = reqwest::Url::parse(&endpoint).map_err(|_| INVALID)?;
    if !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.host_str().is_none()
    {
        return Err(INVALID.into());
    }
    let binding = processor_route_for_config(&config, provider, model, NonZeroU64::MIN)
        .map_err(|_| INVALID)?;
    let route = Destination {
        provider: provider.clone(),
        model: model.clone(),
        api: installed.api.clone(),
        // Keep configured path segments (which can include private routing
        // tokens) out of owner reports. The exact URL is covered by binding.
        endpoint: url.origin().ascii_serialization(),
        binding,
    };
    Ok((route, config))
}

#[cfg(feature = "uia-local-llama")]
mod embedded {
    use std::{
        io::Read as _,
        os::{
            fd::{AsFd as _, AsRawFd as _},
            unix::fs::MetadataExt as _,
        },
    };

    use harw_fsutil::{OpenMode, ensure_private_regular, open_beneath};
    use harw_llama::{LocalGgufConfig, LocalGgufProvider};

    use super::*;
    use crate::{
        personal_uia_memory::storage::open_private_child, personal_uia_provision::open_private,
    };

    pub(super) struct Model {
        file: File,
        identity: (u64, u64, u64, i64, i64),
        pub(super) binding: String,
    }

    fn file(home: &Path, model: &str) -> Result<File, String> {
        if !valid_fact_name(model) {
            return Err(INVALID.into());
        }
        let dir = open_private_child(
            &open_private(home).map_err(|_| INVALID)?,
            "uia-offline-models",
        )
        .map_err(|_| INVALID)?;
        let path = format!("{model}.gguf");
        let file = open_beneath(dir.as_fd(), Path::new(&path), OpenMode::read_only())
            .map_err(|_| INVALID)?;
        ensure_private_regular(&file).map_err(|_| INVALID)?;
        Ok(file)
    }

    fn identity(file: &File) -> Result<(u64, u64, u64, i64, i64), String> {
        let meta = file.metadata().map_err(|_| INVALID)?;
        if meta.nlink() != 1 || !(4..=64 * 1024 * 1024 * 1024_u64).contains(&meta.len()) {
            return Err(INVALID.into());
        }
        Ok((
            meta.dev(),
            meta.ino(),
            meta.len(),
            meta.ctime(),
            meta.ctime_nsec(),
        ))
    }

    impl Model {
        pub(super) fn open(home: &Path, model: &str) -> Result<Self, String> {
            let mut handle = file(home, model)?;
            let info = identity(&handle)?;
            let mut hasher = blake3::Hasher::new();
            let mut magic = [0; 4];
            handle.read_exact(&mut magic).map_err(|_| INVALID)?;
            if &magic != b"GGUF" {
                return Err(INVALID.into());
            }
            hasher.update(&magic);
            hasher
                .update_reader((&mut handle).take(info.2 - 4))
                .map_err(|_| INVALID)?;
            let binding = digest(&("uia-local-gguf/v1", info, hasher.finalize().as_bytes()))
                .map_err(|_| INVALID)?
                .to_string();
            let selected = Self {
                file: handle,
                identity: info,
                binding,
            };
            if !selected.current(home, model) {
                return Err(INVALID.into());
            }
            Ok(selected)
        }

        pub(super) fn current(&self, home: &Path, model: &str) -> bool {
            identity(&self.file).ok() == Some(self.identity)
                && file(home, model).and_then(|file| identity(&file)).ok() == Some(self.identity)
        }

        pub(super) fn provider(&self, model: &str) -> Result<Arc<dyn ModelProvider>, String> {
            // Linux keeps the checked inode open across the native model load.
            // There are no tools, images, remote fallback or application cache.
            let descriptor = format!("/proc/self/fd/{}", self.file.as_raw_fd());
            let provider = LocalGgufProvider::open(
                Path::new(&descriptor),
                model,
                LocalGgufConfig {
                    max_new_tokens: 768,
                    lean: false,
                    thinking_default: false,
                    ..LocalGgufConfig::default()
                },
            )
            .map_err(|_| INVALID)?;
            Ok(Arc::new(provider.with_private_text()))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{self, BufRead as _, BufReader, Read as _, Write as _},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;
    /// Request line, lowercased headers and parsed body.
    type Received = (String, String, Value);

    const PROVIDER: &str = "fixture-provider";
    const MODEL: &str = "fixture-model";

    fn install(home: &Path, api: &str, base_url: &str) -> TestResult {
        let profile = harw_home::profile_dir(home, &harw_home::active_profile_name(home))?;
        for subdir in ["providers", "models"] {
            fs::create_dir_all(profile.join(subdir))?;
        }
        fs::write(profile.join("Cargo.toml"), "[workspace]\n")?;
        fs::write(
            profile.join("config.toml"),
            format!("default_provider = '{PROVIDER}'\ndefault_model = '{MODEL}'\n"),
        )?;
        fs::write(
            profile.join("providers/fixture-provider.toml"),
            format!(
                "name = '{PROVIDER}'\napi = '{api}'\nbase_url = '{base_url}'\n\
                 auth_header = 'none'\n",
            ),
        )?;
        fs::write(
            profile.join("models/fixture-model.toml"),
            format!("id = '{MODEL}'\nprovider = '{PROVIDER}'\ncontext_window = 32768\n"),
        )?;
        Ok(())
    }

    fn receive(stream: &TcpStream) -> io::Result<Received> {
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let mut headers = String::new();
        // The blank line before the body has only its line ending.
        while reader.read_line(&mut headers)? > 2 {}
        headers.make_ascii_lowercase();
        let length = headers
            .lines()
            .find_map(|header| header.strip_prefix("content-length:"))
            .and_then(|value| value.trim().parse::<usize>().ok())
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        Ok((line, headers, serde_json::from_slice(&body)?))
    }

    /// Answer one connection per reply. Each request is reported before its
    /// reply, so it is visible to the test once `infer` returned.
    fn serve(
        listener: &TcpListener,
        replies: &[Value],
        requests: &mpsc::Sender<Received>,
    ) -> io::Result<()> {
        for reply in replies {
            let (mut stream, _) = listener.accept()?;
            let request = receive(&stream)?;
            if requests.send(request).is_err() {
                break;
            }
            let reply = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n\
                 content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                reply.len(),
            )?;
        }
        Ok(())
    }

    #[test]
    fn responses_route_binds_the_exact_installed_destination() -> TestResult {
        const URL: &str = "http://127.0.0.1:9/private-segment/v1";
        const API: &str = "openai-responses";
        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?.join("home");
        let select = |mode, model, allow| Resolved::select(&home, mode, PROVIDER, model, allow);

        install(&home, API, URL)?;
        let route = select(Mode::Local, MODEL, true)?;
        assert_eq!(route.destination.api, API);
        assert_eq!(route.destination.endpoint, "http://127.0.0.1:9");
        assert!(route.destination.valid_remote_use());
        assert!(route.current(&home));

        assert!(select(Mode::Private, MODEL, true).is_err());
        assert!(select(Mode::Hosted, MODEL, true).is_err());
        assert!(select(Mode::Local, MODEL, false).is_err());
        assert!(select(Mode::Local, "uncataloged-model", true).is_err());

        // Neither another adapter, path nor port inherits the selection.
        for (api, url) in [
            ("openai-chat", URL),
            (API, "http://127.0.0.1:9/other-segment/v1"),
            (API, "http://127.0.0.1:10/private-segment/v1"),
        ] {
            install(&home, api, url)?;
            assert!(select(Mode::Local, MODEL, true).is_ok(), "{api} {url}");
            assert!(!route.current(&home), "{api} {url}");
        }
        install(&home, API, URL)?;
        assert!(route.current(&home));

        for api in ["openai-chatgpt-plan", "unknown-api", LOCAL_GGUF] {
            install(&home, api, URL)?;
            assert!(select(Mode::Local, MODEL, true).is_err(), "{api}");
            let mut foreign = route.destination.clone();
            foreign.api = api.to_owned();
            assert!(!foreign.valid_remote_use(), "{api}");
        }
        Ok(())
    }

    #[test]
    fn responses_turn_is_sent_once_without_storage_or_tools() -> TestResult {
        let message = |text: &str| {
            json!({"type":"message","role":"assistant",
                "content":[{"type":"output_text","text":text}]})
        };
        let replies = [
            json!({"status":"completed","output":[message("Indigo.")]}),
            json!({"status":"completed","output":[{"type":"function_call",
                "call_id":"call-1","name":"fixture_lookup","arguments":"{}"}]}),
            json!({"status":"incomplete","output":[message("Indi")],
                "incomplete_details":{"reason":"max_output_tokens"}}),
            // Spare reply. An unexpected resend would be received, not refused.
            json!({"status":"completed","output":[message("Unexpected.")]}),
        ];
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let (sender, requests) = mpsc::channel();
        // Not joined: the server keeps waiting for the spare request.
        std::thread::spawn(move || serve(&listener, &replies, &sender));
        let idle = || matches!(requests.try_recv(), Err(mpsc::TryRecvError::Empty));

        let root = tempfile::tempdir()?;
        let home = root.path().canonicalize()?.join("home");
        install(&home, "openai-responses", &format!("http://{address}/v1"))?;
        let route = Resolved::select(&home, Mode::Local, PROVIDER, MODEL, true)?;
        let infer =
            |allowed| route.infer(&home, "fixture prompt", false, Arc::new(move || allowed));

        let answer = infer(true)?;
        assert_eq!(answer.as_str(), "Indigo.");
        let (line, headers, body) = requests.recv_timeout(Duration::from_secs(5))?;
        assert!(line.starts_with("POST /v1/responses "), "{line}");
        assert!(
            !headers
                .lines()
                .any(|header| header.starts_with("authorization:"))
        );
        assert_eq!(body["model"], MODEL);
        assert_eq!(body["store"], false);
        assert_eq!(body["stream"], false);
        assert_eq!(body["instructions"], RULES);
        assert_eq!(body["max_output_tokens"], 768);
        let input = body["input"].as_array().ok_or("missing input")?;
        assert_eq!(input.len(), 1);
        assert_eq!(input[0]["role"], "user");
        assert_eq!(input[0]["content"][0]["text"], "fixture prompt");
        for absent in [
            "tools",
            "tool_choice",
            "previous_response_id",
            "conversation",
            "background",
        ] {
            assert!(body.get(absent).is_none(), "{absent}");
        }
        assert!(idle());

        // A tool call and a truncated reply both fail without another send.
        for case in ["tool call", "incomplete"] {
            assert!(infer(true).is_err(), "{case}");
            requests.recv_timeout(Duration::from_secs(5))?;
            assert!(idle(), "{case}");
        }

        // Without a current approval nothing leaves the device.
        assert!(infer(false).is_err());
        assert!(idle());
        Ok(())
    }

    #[test]
    fn private_and_unapproved_local_requests_never_resolve_an_http_profile() {
        let mut question = Ask {
            thread: "journal".into(),
            previous: None,
            records: None,
            persona: true,
            model: "fixture".into(),
            provider: "loopback".into(),
            allow_api: true,
            expires_at: "2090-01-01T00:00:00Z".into(),
            sources: Vec::new(),
            store_turn: false,
        };
        let absent = Path::new("/no-uia-fixture-here");
        assert!(Resolved::load(absent, Mode::Private, &question).is_err());
        assert!(Resolved::load(absent, Mode::Hosted, &question).is_err());
        question.allow_api = false;
        assert!(Resolved::load(absent, Mode::Local, &question).is_err());
        question.provider = LOCAL_GGUF.into();
        question.model = "../escape".into();
        assert!(Resolved::load(absent, Mode::Private, &question).is_err());
    }
}
