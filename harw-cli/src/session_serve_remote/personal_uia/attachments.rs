//! Files of the mounted personal conversations: keys, PDF text and the calls.

use std::{fs::File, path::Path, sync::Arc};

use harw_protocol::{
    PortError, PortFuture,
    uia::{
        AssistantAttachmentCapabilityReply, AssistantAttachmentCapabilityRequest,
        AssistantAttachmentPutReply, AssistantAttachmentPutRequest, AssistantAttachmentReadReply,
        AssistantAttachmentReadRequest, AssistantAttachmentRefusal, AssistantAttachmentSupport,
        AssistantInstanceRef, AssistantModelChoice,
    },
};
use harw_session_host::{
    AssistantAttachmentCapabilityProvider, AssistantAttachmentPutProvider,
    AssistantAttachmentReadProvider, AssistantAttachmentStore, AssistantAttachmentVault,
    AssistantConversationVisit, AssistantDocumentText, HostError,
};
use harw_tool_doc::native::{PAGE_UNREADABLE_PLACEHOLDER, extract_pages};
use zeroize::Zeroizing;

use super::FleetSubmissions;
use crate::personal_uia_memory::custody;

const PURPOSE: &str = "chat-attachments";

struct Vault(Arc<File>);

impl AssistantAttachmentVault for Vault {
    fn seal(&self, binding: &[u8], clear: &[u8]) -> Result<Vec<u8>, HostError> {
        custody::seal(&self.0, PURPOSE, binding, clear)
    }

    fn open(&self, binding: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, HostError> {
        custody::open(&self.0, PURPOSE, binding, sealed)
    }

    fn document_text(
        &self,
        pdf: &[u8],
        max_bytes: usize,
    ) -> Result<AssistantDocumentText, AssistantAttachmentRefusal> {
        let document =
            extract_pages(pdf, None).map_err(|_| AssistantAttachmentRefusal::UnsupportedMedia)?;
        let mut text = Zeroizing::new(String::new());
        let (mut readable, mut cut) = (false, false);
        for page in document.pages {
            let page = Zeroizing::new(page.text);
            if page.trim().is_empty() {
                continue;
            }
            readable |= page.as_str() != PAGE_UNREADABLE_PLACEHOLDER;
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            text.push_str(&page);
            if text.len() > max_bytes {
                cut = true;
                break;
            }
        }
        if !readable {
            return Err(AssistantAttachmentRefusal::UnsupportedMedia);
        }
        if cut {
            let mut end = max_bytes;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
        }
        Ok(AssistantDocumentText { text, cut })
    }
}

/// A view that only reads the recorded files of an instance, by the path of its
/// private directory. Never upload through it: the mount has the only store for
/// that.
pub(crate) fn open_stored_files(
    instance: &AssistantInstanceRef,
    directory: &Path,
) -> Result<Arc<AssistantAttachmentStore>, HostError> {
    let directory = crate::personal_uia_provision::open_private(directory)?;
    open(instance, &Arc::new(directory))
}

pub(super) fn open(
    instance: &AssistantInstanceRef,
    directory: &Arc<File>,
) -> Result<Arc<AssistantAttachmentStore>, HostError> {
    AssistantAttachmentStore::open(
        instance.clone(),
        directory,
        Arc::new(Vault(Arc::clone(directory))),
    )
}

pub(super) struct Files {
    pub(super) routes: Arc<FleetSubmissions>,
}

impl Files {
    fn store(
        &self,
        visit: &AssistantConversationVisit,
    ) -> Result<Arc<AssistantAttachmentStore>, PortError> {
        self.routes
            .files(visit.admission().instance())
            .ok_or(PortError::Revoked)
    }
}

impl AssistantAttachmentPutProvider for Files {
    fn put(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentPutRequest,
    ) -> PortFuture<'_, AssistantAttachmentPutReply> {
        Box::pin(async move { self.store(&visit)?.put(visit, request).await })
    }
}

impl AssistantAttachmentReadProvider for Files {
    fn read(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentReadRequest,
    ) -> PortFuture<'_, AssistantAttachmentReadReply> {
        Box::pin(async move { self.store(&visit)?.read(visit, request).await })
    }
}

impl AssistantAttachmentCapabilityProvider for Files {
    fn capability(
        &self,
        visit: AssistantConversationVisit,
        request: AssistantAttachmentCapabilityRequest,
    ) -> PortFuture<'_, AssistantAttachmentCapabilityReply> {
        Box::pin(async move {
            let instance = visit.admission().instance().clone();
            let selected = self
                .routes
                .get(&instance)
                .filter(|selected| selected.ready(request.config_revision));
            let route = selected.as_ref().and_then(|selected| {
                selected
                    .record
                    .model_route
                    .as_ref()
                    .map(|route| AssistantModelChoice {
                        provider: route.provider.as_str().to_owned(),
                        model: route.model.as_str().to_owned(),
                        effort: None,
                    })
            });
            // Documents reach every model as text.
            let (images, documents) = match (&selected, &route) {
                (Some(selected), Some(_)) => (
                    match selected.image_input() {
                        Some(true) => AssistantAttachmentSupport::Supported,
                        Some(false) => AssistantAttachmentSupport::Unsupported,
                        None => AssistantAttachmentSupport::Unknown,
                    },
                    AssistantAttachmentSupport::Supported,
                ),
                _ => (
                    AssistantAttachmentSupport::Unknown,
                    AssistantAttachmentSupport::Unknown,
                ),
            };
            Ok(AssistantAttachmentCapabilityReply {
                instance,
                config_revision: request.config_revision,
                route,
                images,
                documents,
            })
        })
    }
}
