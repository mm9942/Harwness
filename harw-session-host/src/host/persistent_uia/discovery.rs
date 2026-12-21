//! Discovery projects only currently authorized rows of the mounted directory.
//! Neither selectors from the request nor cursor bytes are used as storage keys.

use harw_protocol::uia::{DiscoveryCursor, DiscoveryPage, DiscoveryRequest};
use harw_types::ContentDigest;

use super::{
    AssistantAdmission, AssistantCapability::Discover, AssistantInstanceRef,
    AssistantPresentationSnapshot, HostConnection, HostError, MountedAssistantAuthority,
    PresentationView, SessionHost, Timestamp, VerifiedUserMembership, unavailable,
};

// Leave room for the transport envelope inside the existing 8 KiB frame.
const PAGE_BYTES: usize = 6_800;

impl MountedAssistantAuthority {
    fn directory(&self) -> Option<Vec<AssistantInstanceRef>> {
        self.presentation.get()?;
        self.grants
            .mounted_instances()
            .filter(|entries| (1..=harw_protocol::uia::MAX_PROFILE_ASSISTANTS).contains(&entries.len()))
    }
}

impl SessionHost {
    /// Whether this host explicitly serves discovery on the dedicated inlet.
    /// This does not imply any particular viewer has a visible assistant.
    #[must_use]
    pub fn persistent_uia_discovery_available(&self) -> bool {
        self.inner.persistent_uia.get().is_some_and(|authority| {
            self.admits_owner_epoch(authority.coordinator.epoch) && authority.directory().is_some()
        })
    }
}

impl HostConnection {
    /// Enumerate the mounted assistants with a current Discover grant for
    /// this exact authenticated device. Absent grants leave no pagination gaps.
    ///
    /// # Errors
    /// Refuses unmounted directories, stale cursors or changed authorization.
    pub async fn discover_persistent_uias(
        &self,
        request: DiscoveryRequest,
    ) -> Result<DiscoveryPage, HostError> {
        let authority = self.persistent_uia_authority(Discover)?;
        let member = self
            .authenticated_membership()
            .await?
            .ok_or(HostError::NotFound)?;
        let scope = authority.scope_for(&member);
        if member.issued_revision == 0 || scope.validate().is_err() {
            return Err(unavailable());
        }
        let mut candidates = authority.directory().ok_or_else(unavailable)?;
        candidates
            .retain(|entry| entry.key.scope == scope && entry.coordinator == authority.coordinator);
        candidates
            .sort_unstable_by(|a, b| a.key.instance_id.as_str().cmp(b.key.instance_id.as_str()));
        if candidates.windows(2).any(|pair| pair[0] == pair[1]) {
            return Err(unavailable());
        }

        let mut entries = Vec::new();
        let mut visible = Vec::new();
        for candidate in candidates {
            let admission = match self
                .admit_persistent_uia(candidate.key.instance_id.clone(), Discover)
                .await
            {
                Ok(admission) => admission,
                Err(HostError::NotFound) => continue,
                Err(error) => return Err(error),
            };
            if admission.member != member || admission.instance != candidate {
                return Err(HostError::Revoked);
            }
            match self
                .read_admitted_presentation(&admission, PresentationView::Directory)
                .await
            {
                Ok(snapshot) => {
                    entries.push(snapshot);
                    visible.push(admission);
                }
                Err(HostError::NotFound) => continue,
                Err(error) => return Err(error),
            }
        }

        let page = page_for(&request, &member, &visible, entries)?;
        // Later catalog reads can overlap revocation of an earlier row.
        // Include cursor anchors and the visible suffix in this check.
        for admission in &visible {
            self.revalidate_persistent_uia(admission).await?;
        }
        if self.authenticated_membership().await?.as_ref() != Some(&member) {
            return Err(HostError::Revoked);
        }
        self.persistent_uia_authority(Discover)?;
        let now = Timestamp::now();
        if visible.iter().any(|entry| entry.expires_at <= now) {
            return Err(HostError::Revoked);
        }
        Ok(page)
    }
}

fn page_for(
    request: &DiscoveryRequest,
    member: &VerifiedUserMembership,
    visible: &[AssistantAdmission],
    entries: Vec<AssistantPresentationSnapshot>,
) -> Result<DiscoveryPage, HostError> {
    // Bind every visible row, including those before and after this page.
    // Display strings, verification times and hidden mounts stay out of cursors.
    let rows: Vec<_> = visible
        .iter()
        .zip(&entries)
        .map(|(admission, entry)| {
            (
                &admission.instance,
                admission.grant_revision,
                admission.expires_at,
                entry.config_revision,
                &entry.definition,
            )
        })
        .collect();
    let binding = serde_json::to_vec(&(
        "harw.personal-uia.discovery/v2",
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        &rows,
    ))
    .map_err(|_| unavailable())?;
    let mut cursors = Vec::new();
    for admission in visible.iter().take(visible.len().saturating_sub(1)) {
        let mut key = binding.clone();
        key.extend_from_slice(admission.instance.key.instance_id.as_str().as_bytes());
        cursors.push(
            DiscoveryCursor::try_from(ContentDigest::of(&key).to_string())
                .map_err(|_| unavailable())?,
        );
    }
    let start = match &request.cursor {
        None => 0,
        Some(cursor) => {
            cursors
                .iter()
                .position(|known| known == cursor)
                .ok_or(HostError::Revoked)?
                + 1
        }
    };
    let mut page = DiscoveryPage {
        entries: Vec::new(),
        next: None,
    };
    for (index, row) in entries
        .into_iter()
        .enumerate()
        .skip(start)
        .take(request.limit.get().into())
    {
        page.entries.push(row);
        let previous = std::mem::replace(&mut page.next, cursors.get(index).cloned());
        if serde_json::to_vec(&page).map_err(|_| unavailable())?.len() > PAGE_BYTES {
            page.entries.pop();
            page.next = previous;
            if page.entries.is_empty() {
                return Err(unavailable());
            }
            break;
        }
    }
    page.validate_for(request).map_err(|_| unavailable())?;
    Ok(page)
}
