//! Embedded compiled-agent artifacts (#22 wave 3A).
//!
//! # Beschreibung
//! [`EmbeddedAgent`] hält alles, was `EntryKind::CompiledAgent` (`spec.rs`)
//! und [`crate::config::load_config_embedded`] brauchen, ohne `~/.harw` zu
//! lesen: die typisierte Root-IR ([`harw_agent_dsl::ir_v2::AgentIr`]), die IR
//! jedes weiteren Agenten der Delegationshülle, sowie deren Skill-,
//! Instruktions- und Wissens-Payloads aus dem Blob-Pool des Artefakts
//! (`harw_agent_artifact::bundle`). [`EffectiveRights`] ist das daraus
//! abgeleitete, nur verengbare Rechtebündel (`min(manifest, flags)`).
//!
//! # Vertragsabweichung
//! Der Wave-3-Vertrag nennt `EmbeddedAgent::from_bundle(bundle: Bundle) ->
//! Result<Self, RuntimeError>`. Das lässt sich nicht erfüllen:
//! [`harw_agent_artifact::bundle::Bundle`] speichert nach
//! [`harw_agent_artifact::bundle::Bundle::from_artifact`] nur noch
//! Blob-**Größen** (`blob_sizes`), nie die Bytes selbst —
//! [`harw_agent_artifact::bundle::Bundle::resolve`]/[`..::Bundle::file`]
//! nehmen dafür ausdrücklich `&Artifact` entgegen. [`EmbeddedAgent::payload`]
//! muss aber ohne eine an `self` gebundene Lebenszeit auf ein `Artifact`
//! auskommen (der Aufrufer darf das gelesene Artefakt nach dem Bau wieder
//! freigeben), deshalb nimmt [`EmbeddedAgent::from_bundle`] zusätzlich
//! `&Artifact` entgegen und kopiert jeden referenzierten Blob genau einmal
//! (dedupliziert über den Hash) in einen eigenen Puffer.

use std::collections::{BTreeMap, BTreeSet};

use harw_agent_artifact::{Artifact, ArtifactDigest, Bundle};
use harw_agent_dsl::ir_v2::{AgentIr, Budget, NetworkMode, Permissions};

use crate::error::{RuntimeError, RuntimeResult};

/// Ein geprüftes, vollständig im Speicher gehaltenes Agenten-Artefakt.
///
/// # Nebenläufigkeit
/// Reiner Wert (`Clone`), `Send + Sync`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedAgent {
    bundle: Bundle,
    blobs: BTreeMap<ArtifactDigest, Vec<u8>>,
    skill_files: BTreeMap<String, String>,
    agent_irs: BTreeMap<String, AgentIr>,
    digest: ArtifactDigest,
    rights: EffectiveRights,
    // Separate ceilings. Only `rights` is used for the current agent's tools.
    delegable: EffectiveRights,
    // Set only by a live, assigned launcher. Replaying a path is insufficient.
    assigned_process: bool,
    assignment: Vec<String>,
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    worker_mount: Option<crate::deployment::worker_mount::WorkerMountEvidence>,
    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    network_mount: Option<crate::deployment::network::NetworkMountEvidence>,
    #[cfg(all(target_os = "linux", feature = "eop-client-gateway"))]
    gateway_mount: Option<crate::deployment::network::GatewayMountEvidence>,
}

impl EmbeddedAgent {
    /// Baut ein `EmbeddedAgent` aus einem bereits hash-geprüften [`Bundle`]
    /// (`Bundle::from_artifact`) und dem [`Artifact`], aus dem es gelesen
    /// wurde (siehe Moduldoku „Vertragsabweichung").
    ///
    /// # Errors
    /// [`RuntimeError::Config`], wenn die Root- oder eine Kind-IR nicht als
    /// [`AgentIr`] parst, [`AgentIr::verify_snapshot`] fehlschlägt (die
    /// Snapshot-Prüfung ist die Manipulationserkennung: ein verändertes
    /// Artefakt startet nicht), oder eine Payload-Referenz auf keinen Blob
    /// zeigt (sollte für ein bereits verifiziertes Bundle nicht vorkommen —
    /// hier trotzdem fail-closed erneut geprüft).
    pub fn from_bundle(bundle: Bundle, artifact: &Artifact) -> RuntimeResult<Self> {
        let verified = Bundle::from_artifact(artifact).map_err(|error| RuntimeError::Config {
            detail: format!("invalid agent artifact: {error}"),
        })?;
        if verified != bundle {
            return Err(RuntimeError::Config {
                detail: "caller supplied a bundle different from the verified artifact".into(),
            });
        }
        drop(verified);
        let mut agent_irs = BTreeMap::new();
        let mut skill_files = BTreeMap::<String, String>::new();
        let mut blobs: BTreeMap<ArtifactDigest, Vec<u8>> = BTreeMap::new();
        for (id, entry) in &bundle.agents {
            let ir = decode_ir(&entry.ir, id)?;
            let mut local_skills = BTreeMap::new();
            for file in entry.payload_refs.iter().filter(|file| file.kind == "skill") {
                let path = file.logical_path.as_str();
                let text = bundle.resolve(artifact, file)
                    .and_then(|bytes| std::str::from_utf8(bytes).ok())
                    .ok_or_else(|| RuntimeError::Config {
                        detail: format!("agent {id}: unreadable skill file {path}"),
                    })?;
                if skill_files.get(path).is_some_and(|previous| previous != text) {
                    return Err(RuntimeError::Config {
                        detail: format!("agent {id}: conflicting shared skill file {path}"),
                    });
                }
                if let Some(dir) = path.strip_prefix("skills/")
                    .and_then(|path| path.strip_suffix("/skill.toml"))
                {
                    // The runtime indexes by manifest name. Another directory
                    // must not shadow the name or redirect its pinned body.
                    let valid = toml::from_str::<toml::Table>(text).is_ok_and(|manifest| {
                        manifest.get("name").and_then(toml::Value::as_str) == Some(dir)
                            && manifest.get("instructions_file")
                                .is_none_or(|file| file.as_str() == Some("instructions.md"))
                    });
                    if !valid {
                        return Err(RuntimeError::Config {
                            detail: format!("agent {id}: invalid skill manifest {path}"),
                        });
                    }
                }
                local_skills.insert(path, file.blake3);
                skill_files.entry(path.to_owned()).or_insert_with(|| text.to_owned());
            }
            for skill in &ir.skills.entries {
                let Some(expected) = skill.hash.as_ref() else { continue };
                let body = format!("skills/{}/instructions.md", skill.name);
                let manifest = format!("skills/{}/skill.toml", skill.name);
                if local_skills.get(body.as_str()).is_none_or(|hash| hash.to_hex() != *expected)
                    || !local_skills.contains_key(manifest.as_str())
                {
                    return Err(RuntimeError::Config {
                        detail: format!("agent {id}: incomplete or stale skill {}", skill.name),
                    });
                }
            }
            agent_irs.insert(id.clone(), ir);
            for reference in &entry.payload_refs {
                if blobs.contains_key(&reference.blake3) {
                    continue;
                }
                let bytes =
                    bundle
                        .resolve(artifact, reference)
                        .ok_or_else(|| RuntimeError::Config {
                            detail: format!(
                                "agent {id}: {} references the missing blob {}",
                                reference.logical_path, reference.blake3
                            ),
                        })?;
                blobs.insert(reference.blake3, bytes.to_vec());
            }
        }
        let indexed_root = bundle.root().ok_or_else(|| RuntimeError::Config {
            detail: format!("bundle root '{}' has no agent entry", bundle.header.root),
        })?;
        if indexed_root.ir != bundle.header.ir {
            return Err(RuntimeError::Config {
                detail: "bundle root header differs from the indexed agent entry".to_owned(),
            });
        }
        let root = &agent_irs[&bundle.header.root];
        let expects_broker = bundle.header.transport.is_some_and(|manifest| {
            manifest.profile == harw_agent_artifact::TransportProfile::LocalBroker
        });
        if root.requirements.local_broker != expects_broker
            || (expects_broker
                && root.requirements.network != harw_agent_dsl::ir_v2::NetworkRequirement::None)
            || agent_irs
                .iter()
                .any(|(id, ir)| id != &bundle.header.root && ir.requirements.local_broker)
        {
            return Err(RuntimeError::Config {
                detail: "embedded broker requirement disagrees with the transport manifest"
                    .to_owned(),
            });
        }
        verify_agent_bindings(&bundle, &agent_irs)?;
        verify_skill_bindings(&skill_files, &agent_irs)?;
        let root_permissions = root.permissions.clone();
        let rights = EffectiveRights::from_manifest(&root_permissions);
        // No launching parent exists at the bundle root. An authored
        // pass_on_tools entry cannot establish process execution there.
        let mut delegable = delegation_ceiling(root);
        delegable.shell &= rights.shell;
        let delegable = delegable.consistent_tools();
        let assignment = vec![bundle.header.root.clone()];
        Ok(Self {
            delegable,
            assigned_process: false,
            assignment,
            digest: artifact.digest(),
            bundle,
            blobs,
            skill_files,
            agent_irs,
            rights,
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            worker_mount: None,
            #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
            network_mount: None,
            #[cfg(all(target_os = "linux", feature = "eop-client-gateway"))]
            gateway_mount: None,
        })
    }

    /// The bundle's explicit transport requirement, if present.
    #[must_use]
    pub const fn transport(&self) -> Option<harw_agent_artifact::TransportManifest> {
        self.bundle.header.transport
    }

    /// Die typisierte IR des Wurzel-Agenten.
    ///
    /// # Panics
    /// Nie: [`Self::from_bundle`] stellt sicher, dass die Wurzel-ID einen
    /// Eintrag hat.
    #[must_use]
    pub fn root_ir(&self) -> &AgentIr {
        &self.agent_irs[&self.bundle.header.root]
    }

    /// Die ID des Wurzel-Agenten.
    #[must_use]
    pub fn root_id(&self) -> &str {
        &self.bundle.header.root
    }

    /// Die typisierte IR eines Agenten der Hülle (Wurzel eingeschlossen).
    #[must_use]
    pub fn agent_ir(&self, id: &str) -> Option<&AgentIr> {
        self.agent_irs.get(id)
    }

    /// Alle Agenten-IDs der Delegationshülle (Wurzel eingeschlossen),
    /// aufsteigend sortiert.
    pub fn agent_ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.agent_irs.keys().map(String::as_str)
    }

    /// Jede `skill`-Payload der ganzen Delegationshülle als
    /// `(logischer Pfad, Inhalt)` — bereit für
    /// [`harw_catalog::SkillIndex::build_with_bundle`]. Bereits beim Laden
    /// geprüfte, UTF-8-kodierte Dateien. Gleiche Pfade müssen übereinstimmen.
    #[must_use]
    pub fn skill_bundle(&self) -> Vec<(String, String)> {
        self.skill_files.iter().map(|(path, text)| (path.clone(), text.clone())).collect()
    }

    /// Das zugrunde liegende Bundle (Kindbeziehungen, Payload-Referenzen).
    #[must_use]
    pub fn bundle(&self) -> &Bundle {
        &self.bundle
    }

    /// Der Identitäts-Hash des Artefakts.
    #[must_use]
    pub fn digest(&self) -> &ArtifactDigest {
        &self.digest
    }

    /// Die aktuell geltenden Rechte (Manifest, ggf. verengt über
    /// [`Self::with_rights`]).
    ///
    /// Direkt nach [`Self::from_bundle`] ist das die Manifest-Obergrenze,
    /// also `full_access = true` (siehe [`EffectiveRights`]); effektiv wird
    /// es erst durch `with_rights(from_manifest(..).narrowed_by(&flags))`.
    #[must_use]
    pub fn rights(&self) -> &EffectiveRights {
        &self.rights
    }

    /// Verengt die geltenden Rechte; auch direkte SDK-Aufrufer können das
    /// Manifest oder eine zuvor angewendete Einschränkung nicht erweitern.
    #[must_use]
    pub fn with_rights(mut self, rights: EffectiveRights) -> Self {
        self.rights = self.rights.intersect(&rights);
        self.delegable = self.delegable.intersect(&rights).consistent_tools();
        self.rights = self.rights.consistent_tools();
        self
    }

    /// This ceiling is consumed only by the child spawner. It cannot
    /// enable a tool in the current session or approve its use.
    #[must_use]
    pub fn may_pass_write(&self) -> bool {
        self.may_pass_tool("fs.write") || self.may_pass_tool("fs.edit")
    }

    /// An exact static edge, independently narrowed on every assignment.
    /// It cannot prove the parent's live grant or its workspace binding.
    #[must_use]
    pub fn may_pass_tool(&self, name: &str) -> bool {
        use harw_agent_dsl::roles::AgentRoleId;
        let permitted = match name {
            "fs.write" | "fs.edit" => self.delegable.write,
            "shell.exec" => self.delegable.shell,
            _ => false,
        };
        permitted
            && matches!(self.root_ir().role,
                AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator)
            && self.delegable.tools.contains(name)
            && self.root_ir().spawn.pass_on_tools.iter().any(|tool| tool == name)
    }

    /// Only a live process grant on this exact assigned hop can supply
    /// ExecuteProcess to an otherwise process-free delegation sandbox.
    #[must_use]
    pub(crate) fn has_assigned_process(&self) -> bool {
        self.assigned_process && self.may_pass_tool("shell.exec")
    }

    /// Compatibility with the original v2 assignment, which spoke only
    /// about fs.write and never authorized editing or starting a process.
    #[must_use]
    pub fn with_assignment_rights(self, rights: EffectiveRights, onward_write: bool) -> Self {
        let mut grants = BTreeSet::new();
        if onward_write {
            grants.insert("fs.write".to_owned());
        }
        self.with_assignment_tools(rights, &grants)
    }

    /// Intersect the assigned live grants with the entire checked path. An
    /// executing tool is not by itself an explicit onward grant. A relay is
    /// never copied back into the current agent's execution rights.
    #[must_use]
    pub fn with_assignment_tools(mut self, rights: EffectiveRights, grants: &BTreeSet<String>) -> Self {
        let mut relay = rights.clone();
        self.assigned_process = false;
        if self.assignment.len() > 1 {
            for name in ["fs.write", "fs.edit", "shell.exec"] {
                if grants.contains(name) && self.may_pass_tool(name) {
                    relay.tools.insert(name.to_owned());
                    if name == "shell.exec" {
                        self.assigned_process = true;
                        relay.shell = true;
                    } else {
                        relay.write = true;
                    }
                } else {
                    relay.tools.remove(name);
                }
            }
        }
        self.rights = self.rights.intersect(&rights).consistent_tools();
        self.delegable = self.delegable.intersect(&relay).consistent_tools();
        self
    }

    /// Apply operator restrictions independently to execution and delegation.
    #[must_use]
    pub fn with_flags(mut self, flags: &RightsFlags) -> Self {
        self.rights = self.rights.narrowed_by(flags).consistent_tools();
        self.delegable = self.delegable.narrowed_by(flags).consistent_tools();
        self
    }

    /// Exact checked root-to-current assignment, including the current ID.
    #[must_use]
    pub fn assignment(&self) -> &[String] {
        &self.assignment
    }

    /// Replay a launcher assignment from a freshly verified root. The path
    /// only narrows the manifest and does not provide the live parent grant.
    ///
    /// # Errors
    /// Reject missing, skipped, cyclic or mismatched assignments.
    pub fn replay_assignment(&self, path: &[String], id: &str) -> RuntimeResult<Self> {
        if self.assignment.len() != 1 || path.len() < 2 || path.len() > self.agent_irs.len()
            || path.first().map(String::as_str) != Some(self.root_id())
            || path.last().map(String::as_str) != Some(id)
        {
            return Err(RuntimeError::Config { detail: "invalid child assignment".into() });
        }
        path.iter().skip(1).try_fold(self.clone(), |agent, next| agent.for_agent(next))
    }

    #[cfg(all(target_os = "linux", feature = "eop-client-gateway"))]
    pub(crate) fn with_gateway_mount(
        mut self,
        evidence: crate::deployment::network::GatewayMountEvidence,
    ) -> RuntimeResult<Self> {
        self.gateway_mount = Some(evidence);
        if !self.has_gateway_mount() {
            return Err(RuntimeError::Config {
                detail: "native gateway unavailable".into(),
            });
        }
        Ok(self)
    }

    #[cfg(all(target_os = "linux", feature = "eop-client-gateway"))]
    pub(crate) fn has_gateway_mount(&self) -> bool {
        self.gateway_mount
            .as_ref()
            .is_some_and(|mount| mount.matches(self))
    }

    #[cfg(all(target_os = "linux", feature = "eop-dual-plane"))]
    pub(crate) fn admits_gateway_child(&self, digest: harw_types::ContentDigest) -> bool {
        self.gateway_mount
            .as_ref()
            .is_some_and(|mount| mount.matches(self) && mount.admits_child(digest))
    }

    /// The network worker's grant is installed only by its authenticated
    /// deployment owner. Clones carry weak evidence, never signing keys.
    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn with_network_mount(
        mut self,
        evidence: crate::deployment::network::NetworkMountEvidence,
    ) -> RuntimeResult<Self> {
        self.network_mount = Some(evidence);
        if !self.has_network_mount() {
            return Err(RuntimeError::Config {
                detail: "native worker mount unavailable".into(),
            });
        }
        Ok(self)
    }

    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn has_network_mount(&self) -> bool {
        self.network_mount
            .as_ref()
            .is_some_and(|mount| mount.matches(self))
    }

    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn network_turn_token(
        &self,
        prompt: &str,
    ) -> Option<harw_types::cancel::CancelToken> {
        self.network_mount.as_ref()?.turn_token(self, prompt)
    }

    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn network_worker_session(
        &self,
        home: &std::path::Path,
        workspace: &std::path::Path,
    ) -> Option<harw_types::SessionId> {
        self.network_mount.as_ref()?.session(self, home, workspace)
    }

    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn network_worker_config(
        &self,
        config: &mut harw_config::ResolvedConfig,
    ) -> Option<()> {
        self.network_mount.as_ref()?.configure(self, config)
    }

    #[cfg(all(target_os = "linux", feature = "eop-agent-outbound"))]
    pub(crate) fn network_worker_provider(
        &self,
        config: &harw_config::ResolvedConfig,
        limit: u64,
    ) -> Option<std::sync::Arc<dyn harw_core::ModelProvider>> {
        self.network_mount.as_ref()?.provider(self, config, limit)
    }

    /// Binds a live local worker mount to this exact selected root artifact.
    ///
    /// # Errors
    /// The evidence is retired or names another child, artifact, or profile.
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub fn with_worker_mount(
        mut self,
        evidence: crate::deployment::worker_mount::WorkerMountEvidence,
    ) -> RuntimeResult<Self> {
        if !self
            .transport()
            .is_some_and(|m| m.profile == harw_agent_artifact::TransportProfile::LocalBroker)
            || !evidence.matches(&self.digest, self.root_id())
        {
            return Err(RuntimeError::Config {
                detail: "worker mount does not match the selected artifact".to_owned(),
            });
        }
        self.worker_mount = Some(evidence);
        Ok(self)
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub(crate) fn has_worker_mount(&self) -> bool {
        self.worker_mount
            .as_ref()
            .is_some_and(|evidence| evidence.matches(&self.digest, self.root_id()))
    }

    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub(crate) fn worker_turn_token(&self) -> Option<harw_types::cancel::CancelToken> {
        self.worker_mount
            .as_ref()
            .and_then(|evidence| evidence.turn_token(&self.digest, self.root_id()))
    }

    /// Attaches the adapter selected on the exact authenticated worker link.
    ///
    /// # Errors
    /// The mount is absent, retired, or already has a model route.
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub fn install_worker_model(
        &self,
        provider: std::sync::Arc<dyn harw_core::ModelProvider>,
    ) -> RuntimeResult<()> {
        let missing = || RuntimeError::Config {
            detail: "worker model export is absent, retired or already installed".into(),
        };
        self.worker_mount
            .as_ref()
            .ok_or_else(missing)?
            .install_model(&self.digest, self.root_id(), provider)
            .map_err(|_| missing())
    }

    /// The model installed on this artifact's exact live worker link.
    #[must_use]
    pub fn worker_model(&self) -> Option<std::sync::Arc<dyn harw_core::ModelProvider>> {
        #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
        return self
            .worker_mount
            .as_ref()?
            .model(&self.digest, self.root_id());
        #[cfg(not(all(target_os = "linux", feature = "eop-local-broker")))]
        None
    }

    /// Installs the owner-qualified project offer on the exact live mount.
    ///
    /// # Errors
    /// The mount or the installed snapshot does not match.
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub fn install_worker_project(
        &self,
        offer: crate::deployment::worker_project::WorkerProjectOffer,
    ) -> RuntimeResult<()> {
        let missing = || RuntimeError::Config {
            detail: "worker project mount is unavailable".into(),
        };
        self.worker_mount
            .as_ref()
            .ok_or_else(missing)?
            .install_project(&self.digest, self.root_id(), offer)
            .map_err(|error| RuntimeError::Config {
                detail: error.to_string(),
            })
    }

    /// The exact mounted read-only project root, when explicitly exported.
    ///
    /// # Errors
    /// The installed root changed.
    pub fn worker_project_root(&self) -> RuntimeResult<Option<std::path::PathBuf>> {
        #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
        if let Some(project) = self
            .worker_mount
            .as_ref()
            .and_then(|mount| mount.project(&self.digest, self.root_id()))
        {
            return project
                .root()
                .map(|root| Some(root.to_path_buf()))
                .map_err(|error| RuntimeError::Sandbox {
                    detail: error.to_string(),
                });
        }
        Ok(None)
    }

    /// Executes the existing read-only fs.read operation in this snapshot.
    ///
    /// # Errors
    /// The call is outside the live mount or the runtime read rights.
    #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
    pub async fn read_worker_project_text(&self, name: &str) -> RuntimeResult<String> {
        let refused = || RuntimeError::Sandbox {
            detail: "worker project read is not admitted".into(),
        };
        if !self.rights().tools.contains("fs.read") {
            return Err(refused());
        }
        let mount = self.worker_mount.as_ref().ok_or_else(refused)?;
        let project = mount
            .project(&self.digest, self.root_id())
            .ok_or_else(refused)?;
        let cancel = mount
            .turn_token(&self.digest, self.root_id())
            .ok_or_else(refused)?;
        let output =
            project
                .read_text(name, cancel)
                .await
                .map_err(|error| RuntimeError::Sandbox {
                    detail: error.to_string(),
                })?;
        if !mount.matches(&self.digest, self.root_id()) {
            return Err(refused());
        }
        Ok(output)
    }

    /// Selects a bundled agent as the root while retaining the parent's
    /// current permission ceiling.
    ///
    /// # Errors
    /// Returns a configuration error when the agent is not bundled.
    pub fn for_agent(&self, id: &str) -> RuntimeResult<Self> {
        let ir = self.agent_ir(id).ok_or_else(|| RuntimeError::Config {
            detail: format!("agent '{id}' is not present in the compiled bundle"),
        })?;
        if id == self.root_id() {
            return Err(RuntimeError::Config { detail: "self assignment is forbidden".into() });
        }
        for (depth, ancestor) in self.assignment.iter().rev().enumerate() {
            if self.agent_irs[ancestor].spawn.max_depth.is_some_and(|limit| depth >= limit as usize) {
                return Err(RuntimeError::Config { detail: "child exceeds assigned depth".into() });
            }
        }
        let mut selected = self.clone();
        {
            if !self.bundle.root().is_some_and(|parent| {
                parent.children.iter().any(|link| link.id == id)
            }) {
                return Err(RuntimeError::Config {
                    detail: format!("no direct assignment from {} to {id}", self.root_id()),
                });
            }
            selected.bundle.header.ir = self.bundle.agents[id].ir.clone();
            selected.bundle.header.transport = None;
            #[cfg(all(target_os = "linux", feature = "eop-local-broker"))]
            {
                selected.worker_mount = None;
            }
        }
        selected.bundle.header.root = id.to_owned();
        selected.assignment.push(id.to_owned());
        selected.assigned_process = false;
        selected.rights = EffectiveRights::from_manifest(&ir.permissions)
            .intersect(&self.delegable).consistent_tools();
        selected.delegable = delegation_ceiling(ir).intersect(&self.delegable).consistent_tools();
        Ok(selected)
    }

    /// Die Bytes einer Payload eines Agenten (`kind`/`logical_path` genau wie
    /// im Bundle deklariert, z. B. `("skill",
    /// "skills/foo/instructions.md")`, `("instructions",
    /// "instructions/system.md")`, `("knowledge", "knowledge/x.md")`).
    ///
    /// # Rückgabe
    /// `None`, wenn der Agent, die Referenz oder ihr Blob nicht im Bundle
    /// enthalten ist.
    #[must_use]
    pub fn payload(&self, agent_id: &str, kind: &str, logical_path: &str) -> Option<&[u8]> {
        let entry = self.bundle.agents.get(agent_id)?;
        let reference = entry
            .payload_refs
            .iter()
            .find(|reference| reference.kind == kind && reference.logical_path == logical_path)?;
        self.blobs.get(&reference.blake3).map(Vec::as_slice)
    }
}

/// Never add delegated tools to the current execution surface. A tool
/// declaration alone cannot manufacture network hosts or host privileges.
fn delegation_ceiling(ir: &AgentIr) -> EffectiveRights {
    let mut ceiling = EffectiveRights::from_manifest(&ir.permissions);
    use harw_agent_dsl::roles::AgentRoleId;
    if !matches!(ir.role, AgentRoleId::RootOrchestrator | AgentRoleId::ChildOrchestrator) {
        return ceiling;
    }
    for tool in &ir.spawn.pass_on_tools {
        if let Some(row) = harw_registry_defaults::capability_catalog::lookup(tool) {
            let classes = row.class.tool_classes();
            ceiling.tools.insert(tool.clone());
            ceiling.write |= classes.write_workspace;
            ceiling.shell |= classes.shell;
        }
    }
    ceiling
}

/// Check the same indexed snapshot that the assembly will use. A manifest
/// silently skipped by the catalog cannot satisfy a pinned requirement.
fn verify_skill_bindings(
    files: &BTreeMap<String, String>,
    irs: &BTreeMap<String, AgentIr>,
) -> RuntimeResult<()> {
    let refs: Vec<_> = files.iter().map(|(p, text)| (p.as_str(), text.as_str())).collect();
    let index = harw_catalog::SkillIndex::build_with_bundle(&[], &refs);
    for (id, ir) in irs {
        for skill in &ir.skills.entries {
            let Some(expected) = skill.hash.as_ref() else { continue };
            if !index.get(&skill.name).is_some_and(|entry| {
                let snapshot = entry.snapshot();
                snapshot.name == skill.name
                    && ArtifactDigest::of(snapshot.instructions.as_bytes()).to_hex() == *expected
            }) {
                return Err(RuntimeError::Config {
                    detail: format!("agent {id}: unresolved pinned skill {}", skill.name),
                });
            }
        }
    }
    Ok(())
}

/// Compare the typed spawn contract with the already indexed, acyclic graph.
/// Check on every edge so a grandchild cannot shed requirements at a relay.
fn verify_agent_bindings(bundle: &Bundle, irs: &BTreeMap<String, AgentIr>) -> RuntimeResult<()> {
    for (id, entry) in &bundle.agents {
        let parent = &irs[id];
        let mut required = BTreeMap::new();
        for name in parent.spawn.delegation_targets.iter().flatten() {
            required.insert(name, "delegation");
        }
        for name in &parent.spawn.child_orchestrators {
            if name != harw_agent_dsl::ir_v2::ANY_CHILD_ORCHESTRATOR {
                required.entry(name).or_insert("child-orchestrator");
            }
        }
        if !parent.has_valid_binding(id) || required.len() != entry.children.len() {
            return Err(RuntimeError::Config {
                detail: format!("agent {id}: inconsistent identity, tools or child closure"),
            });
        }
        for link in &entry.children {
            let child = &irs[&link.id];
            let targets = &child.requirements.targets;
            if required.get(&link.name).copied() != Some(link.via.as_str())
                || !parent.admits_child_binding(&link.name, child)
                || parent.requirements.union_child(&child.requirements) != parent.requirements
                || (!targets.is_empty() && parent.requirements.targets.iter()
                    .any(|target| !targets.contains(target)))
            {
                return Err(RuntimeError::Config {
                    detail: format!("agent {id}: unproven assignment to {}", link.id),
                });
            }
        }
    }
    Ok(())
}

/// Deserialisiert und verifiziert eine Agenten-IR aus dem Bundle-JSON.
fn decode_ir(value: &serde_json::Value, id: &str) -> RuntimeResult<AgentIr> {
    AgentIr::decode_artifact(value, id).map_err(|error| RuntimeError::Config {
        detail: format!("agent {id}: invalid agent IR: {error}"),
    })
}

/// Die aus einem Manifest ([`Permissions`]) abgeleiteten, nur verengbaren
/// Rechte eines eingebetteten Laufs.
///
/// # Beschreibung
/// `EffectiveRights::from_manifest` liest ausschließlich das Manifest und
/// liefert die **Obergrenze** (Ceiling) eines Laufs;
/// [`Self::narrowed_by`] wendet Laufzeit-Flags an und kann Rechte nur
/// **wegnehmen**, nie hinzufügen — auch `--full-access`
/// ([`RightsFlags::full_access`]) erweitert keine der Mengen unten, es
/// ändert nur, ob ein Aufruf innerhalb dieser Mengen automatisch freigegeben
/// wird.
///
/// # Monotonie-Regel
/// Jede Kombination zweier Rechte ist streng monoton: [`Self::intersect`]
/// schneidet jede Menge, verUNDet **jeden** Wahrheitswert (auch
/// [`Self::full_access`]) und nimmt pro Budgetgrenze die striktere;
/// [`Self::narrowed_by`] verUNDet `full_access` mit dem Flag und setzt alle
/// übrigen Wahrheitswerte höchstens auf `false`. Kein Schritt kann also
/// einen `false`-Wert wieder auf `true` setzen — auch nicht
/// [`EmbeddedAgent::with_rights`] oder [`EmbeddedAgent::for_agent`].
///
/// # `full_access`: Obergrenze und Flag
/// Das Manifest ([`Permissions`]) hat bewusst keinen Schlüssel für
/// automatische Freigabe: sie gewährt keine Fähigkeit, sondern überspringt
/// nur Rückfragen innerhalb dessen, was das Manifest ohnehin admittiert.
/// Die Manifest-Obergrenze ist daher immer `full_access = true` („darf
/// eingeschaltet werden“); effektiv wird sie erst durch
/// `narrowed_by(&RightsFlags { full_access: true, .. })` — ohne
/// `--full-access` ergibt `narrowed_by` `false`. Effektiv gilt also
/// `full_access = Obergrenze ∧ Flag`, und jede spätere Verengung (z. B.
/// eine Elternbeschränkung mit `full_access = false`) schaltet es
/// endgültig ab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EffectiveRights {
    /// Effektive Werkzeugnamen (`Permissions::tools`: admittiert minus
    /// verboten).
    pub tools: BTreeSet<String>,
    /// Erreichbare Hosts (`Permissions::network::hosts`); bedeutungslos ohne
    /// [`Self::network_open`].
    pub network_hosts: BTreeSet<String>,
    /// Ob Netzzugriff überhaupt zugelassen ist (`NetworkMode::Allowlist`).
    ///
    /// Trotz des Namens **nicht** „uneingeschränkt“: auch mit `true` ist
    /// nur [`Self::network_hosts`] erreichbar (die Sandbox baut ihren
    /// `NetworkScope` ausschließlich aus dieser Liste); `false` sperrt das
    /// Netz ganz. Der Name bleibt aus Kompatibilität mit dem Kindprotokoll
    /// (`ChildRights::network_open`) bestehen.
    pub network_open: bool,
    /// Ob ein schreibendes Workspace-Werkzeug admittiert ist.
    pub write: bool,
    /// Ob ein Shell-/Prozessstart-Werkzeug admittiert ist.
    pub shell: bool,
    /// Ob ein Host-Werkzeug (außerhalb der Sandbox) admittiert ist.
    pub host: bool,
    /// Ob Werkzeugaufrufe innerhalb der obigen Mengen automatisch freigegeben
    /// werden (`--full-access`). Erweitert nie eine der Mengen selbst. In
    /// [`Self::from_manifest`] die Obergrenze (`true`), effektiv erst nach
    /// [`Self::narrowed_by`] (Obergrenze ∧ Flag); siehe Typdoku.
    pub full_access: bool,
    /// Das Ressourcenbudget des Manifests, falls vorhanden.
    pub budget: Option<Budget>,
}

impl EffectiveRights {
    // Tool names cannot stand in for refused live permission dimensions.
    fn consistent_tools(mut self) -> Self {
        self.tools.retain(|tool| {
            harw_registry_defaults::capability_catalog::lookup(tool).is_some_and(|entry| {
                let class = entry.class.tool_classes();
                (!class.write_workspace || self.write)
                    && (!class.network || self.network_open)
                    && (!class.shell || self.shell)
                    && (!class.host || self.host)
            })
        });
        // A class bit is not a substitute for an enabled tool. In
        // particular an edit-only grant cannot keep a denied writer alive.
        self.write &= self.tools.iter().any(|name| {
            harw_registry_defaults::capability_catalog::lookup(name)
                .is_some_and(|entry| entry.class.tool_classes().write_workspace)
        });
        self.shell &= self.tools.iter().any(|name| {
            harw_registry_defaults::capability_catalog::lookup(name)
                .is_some_and(|entry| entry.class.tool_classes().shell)
        });
        self
    }

    /// Intersects capabilities and every resource limit.
    ///
    /// Strictly monotonic: every set is intersected and **every** boolean is
    /// AND'd, `full_access` included, so no argument can switch a `false`
    /// right (or automatic approval) back on. Budget limits take the
    /// stricter value per field.
    #[must_use]
    pub fn intersect(mut self, ceiling: &Self) -> Self {
        self.tools.retain(|tool| ceiling.tools.contains(tool));
        self.network_hosts
            .retain(|host| ceiling.network_hosts.contains(host));
        self.network_open &= ceiling.network_open;
        self.write &= ceiling.write;
        self.shell &= ceiling.shell;
        self.host &= ceiling.host;
        self.full_access &= ceiling.full_access;
        self.budget = match (self.budget, ceiling.budget.as_ref()) {
            (Some(mut budget), Some(cap)) => {
                budget.max_tokens = intersect_limit(budget.max_tokens, cap.max_tokens);
                budget.max_tool_calls = intersect_limit(budget.max_tool_calls, cap.max_tool_calls);
                budget.max_wall_secs = intersect_limit(budget.max_wall_secs, cap.max_wall_secs);
                budget.effort_cap = match (budget.effort_cap, cap.effort_cap) {
                    (Some(a), Some(b)) => Some(if (a as u8) <= (b as u8) { a } else { b }),
                    (a, b) => a.or(b),
                };
                Some(budget)
            }
            (budget, cap) => budget.or_else(|| cap.cloned()),
        };
        self
    }

    /// Leitet die unverengten Rechte (die Obergrenze) eines Manifests ab.
    ///
    /// `full_access` ist hier `true`: das Manifest verbietet automatische
    /// Freigabe nie (es kennt keinen Schlüssel dafür), effektiv wird sie
    /// erst durch [`Self::narrowed_by`] mit gesetztem
    /// [`RightsFlags::full_access`]. Ein Aufrufer, der effektive Rechte
    /// braucht, wendet deshalb immer `narrowed_by` an (auch mit
    /// `RightsFlags::default()`).
    #[must_use]
    pub fn from_manifest(permissions: &Permissions) -> Self {
        Self {
            tools: permissions.tools.iter().cloned().collect(),
            network_hosts: permissions.network.hosts.iter().cloned().collect(),
            network_open: permissions.network.mode == NetworkMode::Allowlist,
            write: permissions.filesystem.write,
            shell: permissions.shell,
            host: permissions.host,
            full_access: true,
            budget: permissions.budget.clone(),
        }
    }

    /// Wendet `flags` an. Verengt ausschließlich: jede Menge wird höchstens
    /// kleiner, nie größer, und kein Wahrheitswert wechselt von `false` auf
    /// `true`, unabhängig davon, was `flags` verlangt. `full_access` wird mit
    /// [`RightsFlags::full_access`] verUNDet (siehe Typdoku).
    #[must_use]
    pub fn narrowed_by(mut self, flags: &RightsFlags) -> Self {
        for tool in &flags.deny_tools {
            self.tools.remove(tool);
        }
        if flags.no_network {
            self.network_hosts.clear();
            self.network_open = false;
        }
        if flags.read_only {
            self.write = false;
            self.shell = false;
        }
        // `full_access` erweitert keine der Mengen oben — es ändert nur das
        // Freigabeverhalten innerhalb dessen, was das Manifest ohnehin
        // zulässt. Auch hier nur verUNDet: effektiv ist es genau dann, wenn
        // Obergrenze und Flag es erlauben; ohne Flag bleibt es aus.
        self.full_access &= flags.full_access;
        self.budget = narrow_budget(self.budget, flags.max_tokens);
        self
    }
}

fn intersect_limit<T: Ord>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Verengt (nie erweitert) `budget.max_tokens` auf `max_tokens`, falls
/// gesetzt.
fn narrow_budget(budget: Option<Budget>, max_tokens: Option<u64>) -> Option<Budget> {
    match (budget, max_tokens) {
        (Some(mut budget), Some(max)) => {
            budget.max_tokens = Some(budget.max_tokens.map_or(max, |existing| existing.min(max)));
            Some(budget)
        }
        (None, Some(max)) => Some(Budget {
            max_tokens: Some(max),
            ..Budget::default()
        }),
        (budget, None) => budget,
    }
}

/// Laufzeit-Flags, die ein [`EffectiveRights`] verengen können
/// (`--deny-tool`, `--no-network`, `--read-only`, `--full-access`,
/// `--max-tokens`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RightsFlags {
    /// Werkzeugnamen, die zusätzlich zum Manifest verboten werden.
    pub deny_tools: Vec<String>,
    /// Netz vollständig abschalten, unabhängig vom Manifest.
    pub no_network: bool,
    /// Schreiben und Shell abschalten, unabhängig vom Manifest.
    pub read_only: bool,
    /// Werkzeugaufrufe innerhalb des Manifests automatisch freigeben; wirkt
    /// nur, solange die Obergrenze ([`EffectiveRights::full_access`]) es
    /// erlaubt.
    pub full_access: bool,
    /// Zusätzliche Obergrenze der Modell-Tokens.
    pub max_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_artifact::bundle::{AgentInput, BundleBuilder, ChildLink};
    use harw_agent_dsl::diagnostics::{Diagnostics, SourceFile};
    use harw_agent_dsl::ids::DefinitionId;
    use harw_agent_dsl::layers::DefinitionLayer;
    use harw_agent_dsl::lower_v2::{LowerSources, compile_agent};
    use time::OffsetDateTime;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const ROOT_DEF: &str = r#"
schema = "harwness.agent/v1"
id = "acme.agent.embedded-root@1"
version = "1.0.0"
role = "root-orchestrator"
specialization = "embedded-root"

[delegation]
targets = ["child"]

[tools]
admitted = ["fs.read", "fs.write", "shell.exec", "web.fetch"]

[network]
hosts = ["example.com"]

[spawn.budget]
max_tokens = 10000
"#;

    const CHILD_DEF: &str = r#"
schema = "harwness.agent/v1"
id = "acme.agent.embedded-child@1"
version = "1.0.0"
role = "worker"
specialization = "embedded-child"

[tools]
admitted = ["fs.read"]
"#;

    fn compile(source: &str, target: &str) -> TestResult<AgentIr> {
        let files = vec![SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/embedded/definition.toml",
            source,
        )];
        let sources = LowerSources::new(&files);
        let target = DefinitionId::parse(target)?;
        compile_agent(&target, &sources, OffsetDateTime::UNIX_EPOCH).map_err(
            |diagnostics: Diagnostics| -> Box<dyn std::error::Error> {
                diagnostics.to_string().into()
            },
        )
    }

    fn build_bundle() -> TestResult<(Bundle, Artifact)> {
        let root_ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let child_ir = compile(CHILD_DEF, "acme.agent.embedded-child@1")?;
        let root = AgentInput {
            id: "acme.agent.embedded-root@1".to_owned(),
            name: "root".to_owned(),
            ir: serde_json::to_value(&root_ir)?,
            files: vec![(
                "skill".to_owned(),
                "skills/review/instructions.md".to_owned(),
                b"# review skill".to_vec(),
            )],
            children: vec![ChildLink {
                name: "child".to_owned(),
                id: "acme.agent.embedded-child@1".to_owned(),
                via: "delegation".to_owned(),
            }],
        };
        let child = AgentInput {
            id: "acme.agent.embedded-child@1".to_owned(),
            name: "child".to_owned(),
            ir: serde_json::to_value(&child_ir)?,
            files: vec![(
                "skill".to_owned(),
                "skills/review/instructions.md".to_owned(),
                b"# review skill".to_vec(),
            )],
            children: vec![],
        };
        let artifact = BundleBuilder::new(root).add_agent(child).build()?;
        let bundle = Bundle::from_artifact(&artifact)?;
        Ok((bundle, artifact))
    }

    #[test]
    fn grandchild_requires_every_direct_assignment_and_inherited_ceiling() -> TestResult {
        let source = |id: &str, role: &str, body: &str| -> TestResult<AgentIr> {
            compile(&format!(
                "schema = 'harwness.agent/v1'\nid = '{id}'\nversion = '1.0.0'\nrole = '{role}'\nspecialization = 'fixture'\n{body}"
            ), id)
        };
        let root = source("acme.agent.root@1", "root-orchestrator",
            "[tools]\nadmitted = ['shell.exec']\n[spawn]\nchild_orchestrators = ['lead']\nmax_depth = 2\n[delegation]\npass_on_tools = ['fs.write', 'fs.edit', 'shell.exec']")?;
        let lead = source("acme.agent.lead@1", "child-orchestrator",
            "[delegation]\ntargets = ['worker']\npass_on_tools = ['fs.write', 'fs.edit', 'shell.exec']")?;
        let worker = source("acme.agent.worker@1", "worker",
            "[tools]\nadmitted = ['fs.write', 'fs.edit', 'shell.exec']")?;
        let input = |ir: &AgentIr, children: Vec<ChildLink>| -> TestResult<AgentInput> {
            Ok(AgentInput {
                id: ir.id.to_string(), name: ir.id.name.clone(), ir: serde_json::to_value(ir)?,
                files: Vec::new(), children,
            })
        };
        let link = |ir: &AgentIr, via: &str| ChildLink {
            id: ir.id.to_string(), name: ir.id.name.clone(), via: via.into(),
        };
        let artifact = BundleBuilder::new(input(&root, vec![link(&lead, "child-orchestrator")])?)
            .add_agent(input(&lead, vec![link(&worker, "delegation")])?)
            .add_agent(input(&worker, vec![])?).build()?;
        let agent = EmbeddedAgent::from_bundle(Bundle::from_artifact(&artifact)?, &artifact)?;
        let leaf = worker.id.to_string();
        let path = [root.id.to_string(), lead.id.to_string(), leaf.clone()];
        assert!(agent.for_agent(&leaf).is_err());
        assert!(agent.replay_assignment(&path[..2], &leaf).is_err());
        assert!(!agent.rights().write);
        assert!(!agent.for_agent(&path[1])?.rights().write);
        assert!(agent.replay_assignment(&path, &leaf)?.rights().write);
        let assigned = agent.replay_assignment(&path[..2], &path[1])?;
        let live = assigned.rights().clone();
        let no_relay = assigned.clone().with_assignment_rights(live.clone(), false);
        assert!(!no_relay.may_pass_write());
        assert!(!no_relay.for_agent(&leaf)?.rights().tools.contains("fs.write"));
        assert!(!assigned.has_assigned_process());
        for bits in 0..8 {
            let grants: BTreeSet<String> = ["fs.write", "fs.edit", "shell.exec"]
                .into_iter().enumerate().filter_map(|(index, name)| {
                    (bits & (1 << index) != 0).then_some(name.to_owned())
                }).collect();
            let lead = assigned.clone().with_assignment_tools(live.clone(), &grants);
            assert!(!lead.rights().write && !lead.rights().shell);
            assert!(lead.rights().tools.is_disjoint(&grants));
            assert_eq!(lead.has_assigned_process(), grants.contains("shell.exec"));
            let worker = lead.for_agent(&leaf)?;
            assert_eq!(worker.rights().tools, grants);
            assert_eq!(worker.rights().write, bits & 3 != 0);
            assert_eq!(worker.rights().shell, bits & 4 != 0);
            assert!(!worker.has_assigned_process());
            let denied = lead.with_flags(&RightsFlags {
                deny_tools: vec!["fs.write".into(), "shell.exec".into()],
                ..RightsFlags::default()
            });
            assert!(!denied.has_assigned_process());
            let worker = denied.for_agent(&leaf)?;
            assert_eq!(worker.rights().tools.contains("fs.edit"), bits & 2 != 0);
            assert!(!worker.rights().tools.contains("fs.write"));
            assert!(!worker.rights().shell);
        }
        let relay = assigned.with_assignment_rights(live, true);
        assert!(!relay.may_pass_tool("fs.edit"));
        assert!(!relay.has_assigned_process());
        assert!(relay.may_pass_write());
        assert!(!relay.rights().write);
        assert!(!relay.rights().tools.contains("fs.write"));
        assert!(relay.for_agent(&leaf)?.rights().tools.contains("fs.write"));
        let denied = relay.with_flags(&RightsFlags { read_only: true, ..RightsFlags::default() });
        assert!(!denied.may_pass_write());
        let restricted = agent.with_flags(&RightsFlags { read_only: true, ..RightsFlags::default() });
        let selected = restricted.replay_assignment(&path, &leaf)?;
        assert!(!selected.rights().write);
        assert!(!selected.rights().tools.contains("fs.write"));
        Ok(())
    }

    #[test]
    fn selected_child_keeps_its_identity_and_parent_restrictions() -> TestResult {
        let (bundle, artifact) = build_bundle()?;
        let parent = EmbeddedAgent::from_bundle(bundle, &artifact)?.with_rights(
            EffectiveRights::from_manifest(
                &compile(ROOT_DEF, "acme.agent.embedded-root@1")?.permissions,
            )
            .narrowed_by(&RightsFlags {
                deny_tools: vec!["fs.read".to_owned()],
                max_tokens: Some(7),
                ..RightsFlags::default()
            }),
        );
        let child = parent.for_agent("acme.agent.embedded-child@1")?;
        assert_eq!(child.root_id(), "acme.agent.embedded-child@1");
        assert_eq!(child.root_ir().specialization, "embedded-child");
        assert!(child.rights().tools.is_empty());
        assert!(!child.rights().write);
        assert_eq!(
            child.rights().budget.as_ref().and_then(|b| b.max_tokens),
            Some(7)
        );
        assert!(parent.for_agent("missing").is_err());
        assert!(parent.for_agent(parent.root_id()).is_err());
        assert_eq!(parent.replay_assignment(child.assignment(), child.root_id())?, child);
        assert!(parent.replay_assignment(&[], child.root_id()).is_err());
        assert!(child.for_agent(parent.root_id()).is_err());
        Ok(())
    }

    #[test]
    fn replacing_rights_cannot_restore_denied_capabilities_or_budgets() -> TestResult {
        let (bundle, artifact) = build_bundle()?;
        let agent = EmbeddedAgent::from_bundle(bundle, &artifact)?;
        let original = agent.rights().clone();
        let restricted = original.clone().narrowed_by(&RightsFlags {
            deny_tools: vec!["fs.write".to_owned()],
            no_network: true,
            read_only: true,
            max_tokens: Some(3),
            ..RightsFlags::default()
        });
        let agent = agent.with_rights(restricted).with_rights(original);
        assert!(!agent.rights().tools.contains("fs.write"));
        assert!(!agent.rights().network_open);
        assert!(agent.rights().network_hosts.is_empty());
        assert!(!agent.rights().write);
        assert!(!agent.rights().shell);
        assert_eq!(
            agent.rights().budget.as_ref().and_then(|b| b.max_tokens),
            Some(3)
        );
        Ok(())
    }

    #[test]
    fn from_bundle_roundtrips_root_and_child_ir_and_payloads() -> TestResult {
        let (bundle, artifact) = build_bundle()?;
        let agent = EmbeddedAgent::from_bundle(bundle, &artifact)?;

        assert_eq!(agent.root_id(), "acme.agent.embedded-root@1");
        assert_eq!(agent.root_ir().specialization, "embedded-root");
        assert_eq!(
            agent.agent_ir("acme.agent.embedded-child@1").map(|ir| ir.specialization.as_str()),
            Some("embedded-child")
        );
        assert_eq!(agent.digest(), &artifact.digest());

        // Der geteilte Skill ist über beide Agenten hinweg gleich erreichbar
        // (die Deduplizierung im Pool ändert die logische Sicht nicht).
        assert_eq!(
            agent.payload("acme.agent.embedded-root@1", "skill", "skills/review/instructions.md"),
            Some(&b"# review skill"[..])
        );
        assert_eq!(
            agent.payload("acme.agent.embedded-child@1", "skill", "skills/review/instructions.md"),
            Some(&b"# review skill"[..])
        );
        assert_eq!(agent.payload("acme.agent.embedded-root@1", "skill", "skills/missing.md"), None);
        assert_eq!(agent.payload("no-such-agent", "skill", "x"), None);

        let mut ids: Vec<&str> = agent.agent_ids().collect();
        ids.sort_unstable();
        assert_eq!(ids, ["acme.agent.embedded-child@1", "acme.agent.embedded-root@1"]);

        let bundle = agent.skill_bundle();
        assert_eq!(bundle.len(), 1, "the shared skill is deduplicated");
        assert_eq!(
            bundle[0],
            (
                "skills/review/instructions.md".to_owned(),
                "# review skill".to_owned()
            )
        );
        Ok(())
    }

    #[test]
    fn rejects_detached_bundle_and_missing_declared_child() -> TestResult {
        let (mut bundle, artifact) = build_bundle()?;
        bundle.header.root = "acme.agent.embedded-child@1".into();
        assert!(EmbeddedAgent::from_bundle(bundle, &artifact).is_err());
        let ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let missing = BundleBuilder::new(AgentInput {
            id: ir.id.to_string(),
            name: "root".into(),
            ir: serde_json::to_value(ir)?,
            files: vec![],
            children: vec![],
        }).build()?;
        let verified = Bundle::from_artifact(&missing)?;
        assert!(EmbeddedAgent::from_bundle(verified, &missing).is_err());
        Ok(())
    }

    fn pinned_skill_artifact(body: &[u8], manifest: bool) -> TestResult<Artifact> {
        pinned_skill_with_manifest(body, manifest.then_some("name = 'review'\ndescription = 'fixture'\n"))
    }

    fn pinned_skill_with_manifest(body: &[u8], manifest: Option<&str>) -> TestResult<Artifact> {
        let mut ir = compile(CHILD_DEF, "acme.agent.embedded-child@1")?;
        ir.skills.entries.push(harw_agent_dsl::ir_v2::SkillEntry {
            name: "review".to_owned(),
            hash: Some(ArtifactDigest::of(b"expected").to_hex()),
        });
        let mut files = vec![(
            "skill".to_owned(),
            "skills/review/instructions.md".to_owned(),
            body.to_vec(),
        )];
        if let Some(manifest) = manifest {
            files.push((
                "skill".to_owned(),
                "skills/review/skill.toml".to_owned(),
                manifest.as_bytes().to_vec(),
            ));
        }
        let agent = AgentInput {
            id: ir.id.to_string(),
            name: "root".to_owned(),
            ir: serde_json::to_value(ir.with_snapshot())?,
            files,
            children: Vec::new(),
        };
        Ok(BundleBuilder::new(agent).build()?)
    }

    #[test]
    fn pinned_skill_requires_its_own_body_and_manifest() -> TestResult {
        for (body, manifest, accepted) in [
            (b"expected".as_slice(), true, true),
            (b"alternate".as_slice(), true, false),
            (b"\xff".as_slice(), true, false),
            (b"expected".as_slice(), false, false),
        ] {
            let artifact = pinned_skill_artifact(body, manifest)?;
            let bundle = Bundle::from_artifact(&artifact)?;
            assert_eq!(EmbeddedAgent::from_bundle(bundle, &artifact).is_ok(), accepted);
        }
        Ok(())
    }

    #[test]
    fn pinned_skill_rejects_redirected_disabled_or_unindexed_manifest() -> TestResult {
        for manifest in [
            "name = 'other'",
            "name = 'review'\ninstructions_file = 'other.md'",
            "name = 'review'\nenabled = false",
            "name = 'review'\nunknown_field = true",
        ] {
            let artifact = pinned_skill_with_manifest(b"expected", Some(manifest))?;
            let bundle = Bundle::from_artifact(&artifact)?;
            assert!(EmbeddedAgent::from_bundle(bundle, &artifact).is_err(), "{manifest}");
        }
        Ok(())
    }

    #[test]
    fn matching_blobs_do_not_authorize_a_different_bundle() -> TestResult {
        let artifact = pinned_skill_artifact(b"expected", true)?;
        let mut detached = Bundle::from_artifact(&artifact)?;
        detached.header.agents.values_mut().next().ok_or("root")?.snapshot.clear();
        assert!(EmbeddedAgent::from_bundle(detached, &artifact).is_err());
        Ok(())
    }

    #[test]
    fn a_shared_skill_path_cannot_silently_select_the_first_agent() -> TestResult {
        let make = |id: &str, ir: AgentIr, body: &[u8]| -> TestResult<AgentInput> {
            Ok(AgentInput {
                id: id.to_owned(),
                name: if ir.role == harw_agent_dsl::roles::AgentRoleId::Worker {
                    "child".into()
                } else {
                    "root".into()
                },
                ir: serde_json::to_value(ir)?,
                files: vec![("skill".into(), "skills/s/instructions.md".into(), body.to_vec())],
                children: Vec::new(),
            })
        };
        let mut root = make("acme.agent.embedded-root@1", compile(ROOT_DEF, "acme.agent.embedded-root@1")?, b"A")?;
        root.children.push(ChildLink {
            name: "child".into(),
            id: "acme.agent.embedded-child@1".into(),
            via: "delegation".into(),
        });
        let child = make("acme.agent.embedded-child@1", compile(CHILD_DEF, "acme.agent.embedded-child@1")?, b"B")?;
        let artifact = BundleBuilder::new(root).add_agent(child).build()?;
        let bundle = Bundle::from_artifact(&artifact)?;
        assert!(matches!(EmbeddedAgent::from_bundle(bundle, &artifact),
            Err(RuntimeError::Config { detail }) if detail.contains("conflicting shared skill")));
        Ok(())
    }

    #[test]
    fn from_bundle_rejects_a_tampered_snapshot() -> TestResult {
        let root_ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let mut tampered = serde_json::to_value(&root_ir)?;
        tampered["specialization"] = serde_json::Value::String("tampered".to_owned());
        let root = AgentInput {
            id: "acme.agent.embedded-root@1".to_owned(),
            name: "root".to_owned(),
            ir: tampered,
            files: vec![],
            children: vec![],
        };
        let artifact = BundleBuilder::new(root).build()?;
        let bundle = Bundle::from_artifact(&artifact)?;
        let result = EmbeddedAgent::from_bundle(bundle, &artifact);
        assert!(
            matches!(result, Err(RuntimeError::Config { .. })),
            "{result:?}"
        );
        Ok(())
    }

    #[test]
    fn from_manifest_carries_the_manifest_exactly() -> TestResult {
        let root_ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let rights = EffectiveRights::from_manifest(&root_ir.permissions);
        assert!(rights.tools.contains("fs.write"));
        assert!(rights.tools.contains("shell.exec"));
        assert!(rights.write);
        assert!(rights.shell);
        assert!(rights.network_open);
        assert!(rights.network_hosts.contains("example.com"));
        // Die Manifest-Obergrenze erlaubt automatische Freigabe; effektiv
        // wird sie erst über `narrowed_by` mit dem Flag.
        assert!(rights.full_access);
        assert_eq!(
            rights.budget.as_ref().and_then(|budget| budget.max_tokens),
            Some(10000)
        );
        Ok(())
    }

    #[test]
    fn narrowed_by_never_widens_anything() -> TestResult {
        let root_ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let base = EffectiveRights::from_manifest(&root_ir.permissions);

        let denied = base.clone().narrowed_by(&RightsFlags {
            deny_tools: vec!["shell.exec".to_owned()],
            ..RightsFlags::default()
        });
        assert!(!denied.tools.contains("shell.exec"));
        assert!(denied.tools.contains("fs.write"), "unrelated tools stay");
        assert!(denied.tools.is_subset(&base.tools));

        let no_net = base.clone().narrowed_by(&RightsFlags {
            no_network: true,
            ..RightsFlags::default()
        });
        assert!(!no_net.network_open);
        assert!(no_net.network_hosts.is_empty());

        let read_only = base.clone().narrowed_by(&RightsFlags {
            read_only: true,
            ..RightsFlags::default()
        });
        assert!(!read_only.write);
        assert!(!read_only.shell);

        let capped = base.clone().narrowed_by(&RightsFlags {
            max_tokens: Some(1),
            ..RightsFlags::default()
        });
        assert_eq!(
            capped.budget.as_ref().and_then(|budget| budget.max_tokens),
            Some(1)
        );

        // `--full-access` innerhalb des Manifests: setzt das Flag, erweitert
        // aber keine der Mengen über das Manifest hinaus.
        let full_access = base.clone().narrowed_by(&RightsFlags {
            full_access: true,
            ..RightsFlags::default()
        });
        assert!(full_access.full_access);
        assert_eq!(full_access.tools, base.tools);
        assert_eq!(full_access.network_hosts, base.network_hosts);
        assert_eq!(full_access.write, base.write);
        assert_eq!(full_access.shell, base.shell);
        assert_eq!(full_access.host, base.host);

        // Kombiniert mit einer echten Verengung bleibt `full_access` niemals
        // eine Hintertür zu mehr Rechten als das (bereits verengte) Manifest.
        let combined = base.narrowed_by(&RightsFlags {
            deny_tools: vec!["shell.exec".to_owned()],
            full_access: true,
            ..RightsFlags::default()
        });
        assert!(!combined.tools.contains("shell.exec"));
        assert!(combined.full_access);
        Ok(())
    }

    /// Rechte, deren fünf Wahrheitswerte aus den unteren Bits von `bits`
    /// stammen (Bit 0 `network_open`, 1 `write`, 2 `shell`, 3 `host`, 4
    /// `full_access`).
    fn rights_from_bits(bits: u8) -> EffectiveRights {
        EffectiveRights {
            tools: ["fs.read", "fs.write"]
                .iter()
                .map(|tool| (*tool).to_owned())
                .collect(),
            network_hosts: std::iter::once("example.com".to_owned()).collect(),
            network_open: (bits & 1) != 0,
            write: (bits & 2) != 0,
            shell: (bits & 4) != 0,
            host: (bits & 8) != 0,
            full_access: (bits & 16) != 0,
            budget: None,
        }
    }

    fn booleans(rights: &EffectiveRights) -> [bool; 5] {
        [
            rights.network_open,
            rights.write,
            rights.shell,
            rights.host,
            rights.full_access,
        ]
    }

    #[test]
    fn intersect_never_turns_a_false_boolean_true() {
        // Erschöpfend: alle 2^5 × 2^5 Kombinationen beider Seiten.
        for left in 0..32_u8 {
            for right in 0..32_u8 {
                let a = rights_from_bits(left);
                let b = rights_from_bits(right);
                let result = booleans(&a.clone().intersect(&b));
                let expected = booleans(&a)
                    .into_iter()
                    .zip(booleans(&b))
                    .map(|(x, y)| x && y)
                    .collect::<Vec<_>>();
                assert_eq!(result.to_vec(), expected, "{left:05b} ∩ {right:05b}");
            }
        }
    }

    #[test]
    fn intersect_intersects_sets_and_takes_the_stricter_budget() {
        let mut left = rights_from_bits(31);
        left.tools.insert("shell.exec".to_owned());
        left.network_hosts.insert("left.example".to_owned());
        left.budget = Some(Budget {
            max_tokens: Some(10),
            max_tool_calls: Some(50),
            max_wall_secs: None,
            ..Budget::default()
        });
        let mut right = rights_from_bits(31);
        right.tools.remove("fs.write");
        right.network_hosts.insert("right.example".to_owned());
        right.budget = Some(Budget {
            max_tokens: Some(20),
            max_tool_calls: Some(5),
            max_wall_secs: Some(9),
            ..Budget::default()
        });
        let result = left.clone().intersect(&right);
        assert_eq!(
            result.tools,
            std::iter::once("fs.read".to_owned()).collect::<BTreeSet<_>>()
        );
        assert_eq!(
            result.network_hosts,
            std::iter::once("example.com".to_owned()).collect::<BTreeSet<_>>()
        );
        let budget = result.budget.clone().unwrap_or_default();
        assert_eq!(budget.max_tokens, Some(10));
        assert_eq!(budget.max_tool_calls, Some(5));
        assert_eq!(budget.max_wall_secs, Some(9));
        // Symmetrisch: die Reihenfolge ändert nichts an der Schnittmenge.
        assert_eq!(right.intersect(&left), result);
    }

    #[test]
    fn narrowed_by_never_widens_any_set_or_boolean() {
        let deny_variants: [Vec<String>; 3] = [
            Vec::new(),
            vec!["fs.write".to_owned()],
            vec!["not.admitted".to_owned()],
        ];
        for base_bits in 0..32_u8 {
            let mut base = rights_from_bits(base_bits);
            base.budget = Some(Budget {
                max_tokens: Some(100),
                ..Budget::default()
            });
            for flag_bits in 0..8_u8 {
                for deny_tools in &deny_variants {
                    for max_tokens in [None, Some(1), Some(1_000)] {
                        let flags = RightsFlags {
                            deny_tools: deny_tools.clone(),
                            no_network: (flag_bits & 1) != 0,
                            read_only: (flag_bits & 2) != 0,
                            full_access: (flag_bits & 4) != 0,
                            max_tokens,
                        };
                        let narrowed = base.clone().narrowed_by(&flags);
                        assert!(narrowed.tools.is_subset(&base.tools));
                        assert!(narrowed.network_hosts.is_subset(&base.network_hosts));
                        for (after, before) in booleans(&narrowed).into_iter().zip(booleans(&base))
                        {
                            assert!(!after || before, "{flags:?} widened {base_bits:05b}");
                        }
                        let after = narrowed.budget.and_then(|budget| budget.max_tokens);
                        assert!(after.is_some_and(|tokens| tokens <= 100), "{after:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn full_access_is_effective_only_with_ceiling_and_flag() {
        for ceiling in [false, true] {
            for flag in [false, true] {
                let mut base = rights_from_bits(0);
                base.full_access = ceiling;
                let narrowed = base.narrowed_by(&RightsFlags {
                    full_access: flag,
                    ..RightsFlags::default()
                });
                assert_eq!(narrowed.full_access, ceiling && flag, "{ceiling} ∧ {flag}");
            }
        }
    }

    #[test]
    fn from_manifest_without_the_flag_has_no_full_access() -> TestResult {
        let root_ir = compile(ROOT_DEF, "acme.agent.embedded-root@1")?;
        let ceiling = EffectiveRights::from_manifest(&root_ir.permissions);
        assert!(ceiling.full_access, "the manifest ceiling permits it");
        let effective = ceiling.clone().narrowed_by(&RightsFlags::default());
        assert!(!effective.full_access);

        // Über `with_rights` bleibt es aus, auch wenn danach erneut die
        // unverengte Obergrenze übergeben wird.
        let (bundle, artifact) = build_bundle()?;
        let agent = EmbeddedAgent::from_bundle(bundle, &artifact)?
            .with_rights(effective)
            .with_rights(ceiling);
        assert!(!agent.rights().full_access);
        assert!(!agent.for_agent("acme.agent.embedded-child@1")?.rights().full_access);
        Ok(())
    }
}
