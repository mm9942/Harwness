//! [`RemoteToolProvider`]: der Werkzeugsatz eines an ein Gateway
//! angebundenen Agenten, gebaut aus `tool.list`.

use std::sync::Arc;

use harw_extension_api::contributors::ToolProvider;
use harw_protocol::items::ToolPlacement;
use harw_protocol::session_port::ToolPort;
use harw_protocol::session_wire::{ToolDescriptor, ToolListParams};
use harw_tools::{
    FunctionToolSpec, JsonSchema, ToolExecutor, ToolName, ToolSpec,
    model_schema::authored_model_spec,
};
use harw_types::SessionId;

use crate::executor::RemoteToolExecutor;
use crate::{ScopedToolClient, error::RemoteToolError};

/// Ein vom Gateway angebotenes Werkzeug: Spezifikation für das Modell plus
/// der Proxy, der es aufruft.
struct RemoteTool {
    spec: ToolSpec,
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
    scoped: Option<Arc<ScopedToolClient>>,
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
        let catalog = client.catalog().map_err(RemoteToolError::List)?;
        let scope = &catalog.scope;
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
        let descriptors = catalog.tools.clone();
        Self::build(
            client.clone(),
            session,
            descriptors,
            Some((client, &source)),
        )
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
        scoped: Option<(Arc<ScopedToolClient>, &str)>,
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
            let (model_name, model_help) = match &scoped {
                Some((source, alias)) => {
                    let (suffix, help, path_help) = match descriptor.name.as_str() {
                        "fs.read" => (
                            "fs_read",
                            "Read up to 16 KiB of a regular file in this remote readonly export.",
                            "Relative file path in the selected remote readonly export.",
                        ),
                        "fs.list" => (
                            "fs_list",
                            "List up to 128 visible entries in this remote readonly export.",
                            "Relative directory path in the selected remote readonly export. Use '.' for its root.",
                        ),
                        _ => return Err(invalid("unsupported scoped readonly tool")),
                    };
                    (
                        format!("remote_{alias}_{suffix}"),
                        Some((source, help, path_help)),
                    )
                }
                None => (descriptor.name.clone(), None),
            };
            let mut executor = RemoteToolExecutor::new(
                Arc::clone(&port),
                session.clone(),
                descriptor.name.clone(),
                node,
            );
            let mut spec = ToolSpec::Function(FunctionToolSpec {
                name: ToolName::new(&model_name),
                description: descriptor.description.clone(),
                parameters,
                strict: scoped.is_some(),
            });
            if let Some((source, help, path_help)) = model_help {
                executor = executor.for_scoped_model_name(&model_name, source.executor());
                let mut authored = spec.clone();
                let ToolSpec::Function(function) = &mut authored;
                function.description = help.into();
                function.parameters.description = Some(
                    "Use a visible relative path within the selected export. Links and paths outside it are refused.".into(),
                );
                let path = function
                    .parameters
                    .properties
                    .as_mut()
                    .and_then(|properties| properties.get_mut("path"))
                    .ok_or_else(|| invalid("missing scoped readonly path schema"))?;
                path.description = Some(path_help.into());
                spec = authored_model_spec(&spec, authored)
                    .map_err(|_| invalid("authored readonly schema changed its input contract"))?;
            }
            tools.push(RemoteTool {
                spec,
                parallel_safe: descriptor.parallel_safe,
                executor: Arc::new(executor),
            });
        }
        Ok(Self {
            scoped: scoped.map(|(client, _)| client),
            session,
            tools,
        })
    }

    /// Original tool names used to enforce local profile and activation
    /// ceilings. `None` when this is a legacy, non-scoped provider.
    pub fn scoped_names(&self) -> Option<impl Iterator<Item = (&str, &str)>> {
        let client = self.scoped.as_ref()?;
        let current = client.catalog().is_ok();
        Some(
            self.tools
                .iter()
                .filter(move |_| current)
                .map(|tool| (tool.executor.tool_name(), tool.spec.name())),
        )
    }

    fn is_visible(&self) -> bool {
        self.scoped
            .as_ref()
            .is_none_or(|client| client.catalog().is_ok())
    }

    /// Die Gateway-Sitzung, an die alle Aufrufe gehen.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session
    }

    /// Die angebotenen Werkzeugnamen in der Reihenfolge von `tool.list`.
    #[must_use]
    pub fn tool_names(&self) -> Vec<&str> {
        if !self.is_visible() {
            return Vec::new();
        }
        self.tools.iter().map(|tool| tool.spec.name()).collect()
    }
}

impl ToolProvider for RemoteToolProvider {
    fn tools(&self) -> Vec<ToolSpec> {
        if !self.is_visible() {
            return Vec::new();
        }
        self.tools.iter().map(|tool| tool.spec.clone()).collect()
    }

    fn model_tool_spec(&self, name: &ToolName) -> Option<ToolSpec> {
        self.scoped.as_ref()?.catalog().ok()?;
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| tool.spec.clone())
    }

    fn activation_name(&self, name: &ToolName) -> Option<&str> {
        self.scoped.as_ref()?;
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| tool.executor.tool_name())
    }

    fn tool_source_is_current(&self) -> bool {
        self.is_visible()
    }

    fn executor(&self, name: &ToolName) -> Option<Arc<dyn ToolExecutor>> {
        self.is_visible().then_some(())?;
        self.tools
            .iter()
            .find(|tool| tool.spec.name() == name.as_str())
            .map(|tool| Arc::clone(&tool.executor) as Arc<dyn ToolExecutor>)
    }

    fn parallel_safe(&self, name: &ToolName) -> bool {
        self.is_visible()
            && self
                .tools
                .iter()
                .any(|tool| tool.spec.name() == name.as_str() && tool.parallel_safe)
    }
}
