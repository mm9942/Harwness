//! Foreground-only notice. A viewer must inspect the current preference or
//! explicitly opt in first. Only the matching authenticated unread marker is
//! compared, and neither that marker nor its digest is sent to JavaScript.
use super::*;
use harw_tui::hosted::HostedConnector as _;

#[derive(Default)]
pub(in crate::web::assistant) struct InboxWatch {
    share: Option<NonZeroU64>,
    latest: Option<blake3::Hash>,
    alert: Option<Instant>,
}

impl InboxWatch {
    pub(in crate::web::assistant) fn clear_alert(&mut self) {
        self.alert = None;
    }

    pub(in crate::web::assistant) fn remaining_ms(&self) -> Option<u128> {
        self.alert
            .map(|until| until.saturating_duration_since(Instant::now()).as_millis())
            .filter(|millis| *millis > 0)
    }

    pub(super) fn set(&mut self, policy: &Reached, change: Option<bool>) {
        let active = match &policy.result {
            Options::View {
                watching,
                can_watch,
                ..
            } => policy.writable && *watching && *can_watch,
            Options::Applied { .. } if change.is_some() => policy.writable && change == Some(true),
            _ => return,
        };
        let share = active.then_some(policy.sharing_revision);
        if self.share != share {
            *self = Self {
                share,
                ..Self::default()
            };
        }
    }

    fn observe(&mut self, marker: Option<&str>, until: Instant) {
        let next = marker.map(|id| blake3::hash(id.as_bytes()));
        self.alert =
            (next.is_some() && self.latest != next && until > Instant::now()).then_some(until);
        self.latest = next;
    }
}

impl Session {
    pub(in crate::web::assistant) async fn refresh_inbox_watch(&mut self, home: &Path) {
        let (Some(share), Some(inbox), Some(grant)) = (
            self.unread_watch.share,
            self.inbox.as_ref(),
            self.permissions.as_ref(),
        ) else {
            return;
        };
        let start = Instant::now();
        let reply = self
            .client
            .outreach_if_current(
                &self.selection,
                grant.grant_revision,
                Some(share),
                Reach::Inspect,
                || {
                    self.source.verify().is_ok()
                        && self.binding.current(home)
                        && self.expires > Instant::now()
                        && self.grant_until.is_some_and(|until| until > Instant::now())
                },
            )
            .await;
        let policy = match reply {
            Ok(row)
                if row.sharing_revision == share && row.watches_inbox(inbox, Timestamp::now()) =>
            {
                row
            }
            _ => {
                self.unread_watch = Default::default();
                return;
            }
        };
        let Ok(until) = grant_deadline(start, policy.checked_at, policy.expires_at) else {
            self.unread_watch = Default::default();
            return;
        };
        let until = until.min(self.expires).min(start + Duration::from_secs(30));
        self.unread_watch
            .observe(inbox.latest_unread.as_ref().map(|id| id.as_str()), until);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unread_alert_matches_the_latest_identity_even_at_unchanged_count() {
        let mut view = InboxWatch::default();
        let until = Instant::now() + Duration::from_secs(10);
        view.observe(Some("abc"), until);
        assert!(view.remaining_ms().is_some());
        view.observe(Some("abc"), until);
        assert!(view.remaining_ms().is_none());
        view.observe(Some("different"), until);
        assert!(view.remaining_ms().is_some());
        view.observe(None, until);
        assert!(view.remaining_ms().is_none());
        view.observe(Some("expired"), Instant::now());
        assert!(view.remaining_ms().is_none());
    }
}
