//! Pinned desktop Cloud Files and its human-owned download directory.

use std::sync::{Arc, Mutex};

use harw_tui::hosted::{FilesFuture, HostedConnector, HostedFilesSource};
use harwness_sdk::{
    CloudDirectory, CloudFileEntry, CloudFileExport, CloudFilesClient, CloudFilesCursor,
    CloudFilesPage, CloudFilesVisit, ConnectionProfile,
};

use super::{PinnedSource, Route};

mod destination;

pub(super) struct Source {
    pinned: Arc<PinnedSource>,
    visit: CloudFilesVisit,
    active: Mutex<bool>,
}

impl Source {
    pub(super) async fn from_pinned(
        pinned: Arc<PinnedSource>,
    ) -> Result<Arc<dyn HostedFilesSource>, String> {
        let Route::Onion(locator) = &pinned.route else {
            return Err("Cloud Files requires this worker's pinned Onion route.".into());
        };
        pinned.verify_caller().await.map_err(display)?;
        pinned.verify().map_err(display)?;
        let profile = ConnectionProfile::from_json(
            &serde_json::json!({
                "version": 1,
                "label": &pinned.alias,
                "server_node_id": pinned.node(),
                "server_public_key_hex": &pinned.pin,
                "onion": locator.to_string(),
            })
            .to_string(),
        )
        .map_err(display)?;
        let client = {
            let legacy = async {
                let connector = pinned.enrollment.onion().await.map_err(display)?;
                Ok::<_, String>(CloudFilesClient::from_pinned_connector(
                    profile.clone(),
                    connector.clone(),
                ))
            };
            #[cfg(all(target_os = "linux", feature = "onion"))]
            {
                match pinned.rollover().await.map_err(display)? {
                    Some(owner) => {
                        CloudFilesClient::from_managed_rollover(profile.clone(), owner.clone())
                            .map_err(display)?
                    }
                    None => legacy.await?,
                }
            }
            #[cfg(not(all(target_os = "linux", feature = "onion")))]
            {
                legacy.await?
            }
        };
        let visit = client.connect().await.map_err(display)?;
        pinned.verify_caller().await.map_err(display)?;
        pinned.verify().map_err(display)?;
        Ok(Arc::new(Self {
            pinned,
            visit,
            active: Mutex::new(true),
        }))
    }

    fn live(&self) -> Result<(), String> {
        if !*self
            .active
            .lock()
            .map_err(|_| "The Files visit could not be verified.")?
        {
            return Err("The Files visit has ended.".into());
        }
        self.visit.check_live().map_err(display)?;
        self.pinned.verify().map_err(display)
    }

    async fn verify(&self) -> Result<(), String> {
        self.live()?;
        self.pinned.verify_caller().await.map_err(display)?;
        self.live()
    }

    fn publish(&self, stage: &mut destination::Stage) -> Result<(), String> {
        // This is the delivery linearization point. Retiring a visit wins
        // before publication or waits for a publication already authorized.
        let active = self
            .active
            .lock()
            .map_err(|_| "The Files visit could not be verified.")?;
        if !*active {
            return Err("The Files visit has ended.".into());
        }
        self.visit.check_live().map_err(display)?;
        self.pinned.verify().map_err(display)?;
        stage.publish().map_err(display)
    }
}

impl HostedFilesSource for Source {
    fn exports(&self) -> FilesFuture<'_, Vec<CloudFileExport>> {
        Box::pin(async move {
            self.verify().await?;
            let reply = self.visit.exports().await.map_err(display)?;
            self.verify().await?;
            Ok(reply)
        })
    }

    fn list(
        &self,
        directory: CloudDirectory,
        after: Option<CloudFilesCursor>,
    ) -> FilesFuture<'_, CloudFilesPage> {
        Box::pin(async move {
            self.verify().await?;
            let reply = self
                .visit
                .list(&directory, after.as_ref())
                .await
                .map_err(display)?;
            self.verify().await?;
            Ok(reply)
        })
    }

    fn destination(&self, basename: &str) -> Result<String, String> {
        destination::path(
            &self.pinned.enrollment.home,
            &self.pinned.enrollment.profile,
            basename,
        )
        .map(|path| path.display().to_string())
        .map_err(display)
    }

    fn save(&self, file: CloudFileEntry, basename: String) -> FilesFuture<'_, String> {
        Box::pin(async move {
            self.verify().await?;
            let home = &self.pinned.enrollment.home;
            let profile = &self.pinned.enrollment.profile;
            let mut stage = destination::Stage::new(home, profile, &basename).map_err(display)?;
            let mut download = self.visit.download(&file).await.map_err(display)?;
            loop {
                self.verify().await?;
                let block = download.next_block().await.map_err(display)?;
                // This copy stays private in staging. Revalidate the caller
                // before the next request and before publishing the name.
                self.live()?;
                stage.write(block.bytes()).map_err(display)?;
                if block.is_final() {
                    break;
                }
            }
            stage.sync().map_err(display)?;
            self.verify().await?;
            // Check the exact original entry and export generation again
            // after fsync. This uses a same-connection Open/Cancel, no bytes.
            self.visit.validate_file(&file).await.map_err(display)?;
            self.verify().await?;
            self.publish(&mut stage)?;
            stage.finish().map_err(display)
        })
    }

    fn retire(&self) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *active = false;
        self.visit.retire();
    }
}

fn display(error: impl std::fmt::Display) -> String {
    error.to_string()
}
