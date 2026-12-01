//! [`RemoteToolProvider`]: der Werkzeugsatz eines an ein Gateway
//! angebundenen Agenten, gebaut aus `tool.list`.

use std::sync::Arc;

use harw_extension_api::contributors::ToolProvider;
use harw_protocol::items::ToolPlacement;
use harw_protocol::session_port::ToolPort;
use harw_protocol::session_wire::{ToolDescriptor, ToolListParams};
use harw_tools::{FunctionToolSpec, JsonSchema, ToolExecutor, ToolName, ToolSpec};
use harw_types::SessionId;

use crate::executor::RemoteToolExecutor;
use crate::{ScopedToolClient, error::RemoteToolError};

/// Ein vom Gateway angebotenes Werkzeug: Spezifikation für das Modell plus
/// der Proxy, der es aufruft.
struct RemoteTool {
    spec: ToolSpec,
    model_spec: Option<ToolSpec>,
    parallel_safe: bool,
    executor: Arc<RemoteToolExecutor>,
}

/// Bietet exakt die Werkzeuge an, die das Gateway dem Agenten-Principal
/// gewährt (R18 D-A, §10 P2).
///
/// # Beschreibung
/// Entsteht aus den Deskriptoren von `tool.list`; jedes Werkzeug wird von
/// einem [`RemoteToolExecutor`] bedient. Der Satz ist nach dem Bau fest: ein
/// späteres `gateway.tools.narrow` greift im Gateway beim nächsten Aufruf
/// (`TOOL_NOT_GRANTED`), ohne dass der Proxy etwas lokal ausführt.
///
/// # Nebenläufigkeit
/// Unveränderlich nach dem Bau; `Send + Sync`.
pub struct RemoteToolProvider {
    scoped: bool,
    session: SessionId,
    tools: Vec<RemoteTool>,
}

impl RemoteToolProvider {
    /// Fragt `tool.list` für `session` ab und baut daraus den Werkzeugsatz.
    ///
    /// # Fehler
    /// - [`RemoteToolError::List`], wenn das Gateway `tool.list` ablehnt
    ///   (fehlende Rechte, fremde Sitzung, Verbindungsfehler).
    /// - [`RemoteToolError::InvalidDescriptor`] wie bei
    ///   [`Self::from_descriptors`].
    pub async fn connect(
        port: Arc<dyn ToolPort>,
        session: SessionId,
    ) -> Result<Self, RemoteToolError> {
        let listed = port
            .list_tools(ToolListParams {
                session_id: session.clone(),
            })
            .await
            .map_err(RemoteToolError::List)?;
        Self::from_descriptors(port, session, listed.tools)
    }

    /// Expose known readonly descriptors under an explicit, stable source
    /// alias. Only this authenticated and scope-bound catalog can be mixed.
    pub fn from_scoped_client(
        client: Arc<ScopedToolClient>,
        alias: &str,
    ) -> Result<Self, RemoteToolError> {
        if alias.is_empty()
            || alias.len() > 24
            || !alias
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        {
            return Err(RemoteToolError::InvalidDescriptor {
                tool: alias.into(),
                reason: "source alias must contain 1–24 lowercase ASCII letters or digits".into(),
            });
        }
        let scope = &client.catalog().scope;
        let fingerprint = harw_protocol::agent_tools::digest(&(
            &scope.node,
            scope.node_key,
            &scope.tenant,
            &scope.workspace,
            &scope.session,
        ))
        .map_err(|error| RemoteToolError::InvalidDescriptor {
            tool: alias.into(),
            reason: format!("invalid source binding: {error}"),
        })?
        .to_string();
        let source = format!("{alias}_{}", &fingerprint[..12]);
        let session = scope.session.clone();
        let descriptors = client.catalog().tools.clone();
        Self::build(client, session, descriptors, Some(&source))
    }

    /// Baut den Werkzeugsatz aus bereits geholten Deskriptoren.
    ///
    /// # Beschreibung
    /// Fail closed: ein einziger unbrauchbarer Deskriptor verwirft den ganzen
    /// Satz, statt still ein Werkzeug auszulassen.
    ///
    /// # Fehler
    /// [`RemoteToolError::InvalidDescriptor`], wenn ein Name leer oder doppelt
    /// ist, das Eingabeschema kein JSON-Schema-Objekt ist oder die
    /// Platzierung nicht `gateway` lautet (ein vom Gateway bedientes Werkzeug
    /// läuft immer dort, Vertrag §2.2).
    pub fn from_descriptors(
        port: Arc<dyn ToolPort>,
        session: SessionId,
        descriptors: Vec<ToolDescriptor>,
    ) -> Result<Self, RemoteToolError> {
        Self::build(port, session, descriptors, None)
    }

    fn build(
        port: Arc<dyn ToolPort>,
        session: SessionId,
        descriptors: Vec<ToolDescriptor>,
        alias: Option<&str>,
    ) -> Result<Self, RemoteToolError> {
        let mut tools: Vec<RemoteTool> = Vec::with_capacity(descriptors.len());
        for descriptor in descriptors {
            let invalid = |reason: &str| RemoteToolError::InvalidDescriptor {
                tool: descriptor.name.clone(),
                reason: reason.to_owned(),
            };
            if descriptor.name.trim().is_empty() {
                return Err(invalid("the tool name is empty"));
            }
            if tools
                .iter()
                .any(|tool| tool.executor.tool_name() == descriptor.name)
            {
                return Err(invalid("the tool name is listed twice"));
            }
            let ToolPlacement::Gateway { node } = descriptor.placement.clone() else {
                return Err(invalid(
                    "a gateway-served tool must have placement 'gateway'",
                ));
            };
            if !descriptor.input_schema.is_object() {
                return Err(invalid("the input schema is not a JSON object"));
            }
            let parameters: JsonSchema = serde_json::from_value(descriptor.input_schema.clone())
                .map_err(|error| RemoteToolError::InvalidDescriptor {
                    tool: descriptor.name.clone(),
                    reason: format!("the input schema does not decode: {error}"),
                })?;
            let (model_name, model_help) = match alias {
                Some(alias) => {
                    let (suffix, help) = match descriptor.name.as_str() {
                        "fs.read" => (
                            "fs_read",
                            "Read up to 16 KiB of a regular file in this remote readonly export.",
                        ),
                        "fs.list" => (
                            "fs_list",
                            "List up to 128 visible entries in this remote readonly export.",
                        ),
                        _ => return Err(invalid("unsupported scoped readonly tool")),
                    };
                    (format!("remote_{alias}_{suffix}"), Some(help))
                }
                None => (descriptor.name.clone(), None),
            };
            let executor = Arc::new(
                RemoteToolExecutor::new(Arc::clone(&port), session.clone(), descriptor.name, node)
                    .for_model_name(&model_name),
            );
            let full = FunctionToolSpec {
                name: ToolName::new(model_name),
                description: descriptor.description,
                parameters,
                strict: alias.is_some(),
            };
            let model_spec = model_help.map(|help| {
                ToolSpec::Function(FunctionToolSpec {
                    description: help.into(),
                    ..full.clone()
                })
            });
            tools.push(RemoteTool {
                spec: ToolSpec::Function(full),
                model_spec,
                parallel_safe: descriptor.parallel_safe,
                executor,
            });
        }
        Ok(Self {
            scoped: alias.is_some(),
            session,
            tools,
        })
    }

    /// Original tool names used to enforce local profile and activation
    /// ceilings. `None` when this is a legacy, non-scoped provider.
    pub fn scoped_names(&self) -> Option<impl Iterator<Item = (&str, &str)>> {
        self.scoped.then(|| {
            self.tools
                .iter()
                .map(|tool| (tool.executor.tool_name(), tool.spec.name()))
        })
    }

    /// Die Gateway-Sitzung, an die alle Aufrufe gehen.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session
    }

    /// Die angebotenen Werkzeugnamen in der Reihenfolge von `tool.list`.
    #[must_use]
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.iter().map(|tool| tool.spec.name()).collect()
    }
}

impl ToolProvider for RemoteToolProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        self.tools.iter().map(|tool| tool.spec.clone()).collect()
    }

    fn model_tool_spec(&self, name: &ToolName) -> Option<ToolSpec> {
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())?
            .model_spec
            .clone()
    }

    fn activation_name(&self, name: &ToolName) -> Option<&str> {
        self.scoped.then_some(())?;
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| tool.executor.tool_name())
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| Arc::clone(&tool.executor) as Arc<dyn ToolExecutor>)
    }

    fn parallel_safe(&self, name: &ToolName) -> bool {
        self.tools
            .iter()
            .any(|tool| tool.spec.name() == name.as_str() && tool.parallel_safe)
    }
}
