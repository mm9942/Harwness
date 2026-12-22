//! Read-only name and unread count for the navigation. The proof is the one
//! of `Resume`, and every answer is a fresh authenticated read on a private
//! copy of the selection. The session, its cookie and its open reviews stay
//! untouched: a failure is only reported, the next ordinary command acts on it.

use super::*;

impl Session {
    /// The pairing store is opened with a file `try_lock`. Call this only
    /// under the session mutex, otherwise a concurrent command loses its login.
    fn admits_summary(&self, home: &Path, access: &BrowserAccess) -> Result<()> {
        if !self.matches(access, true) {
            return Err(Failure::Login);
        }
        if self.expires <= Instant::now() || !self.binding.current(home) {
            return Err(Failure::Expired);
        }
        if access.code.is_some() {
            return Err(Failure::Review);
        }
        Ok(())
    }
}

impl Bridge {
    /// `selection` tells whether the request names one. The navigation has
    /// no selection handle and never receives one.
    pub(super) async fn summary(&self, access: &BrowserAccess, selection: bool) -> Result<Value> {
        if selection {
            return Err(Failure::Invalid);
        }
        // Release the session before the first round trip. Another window
        // would otherwise be told `busy` and drop its open review.
        let (handle, expected, permissions, had_inbox, source, client, mut ended) = {
            let guard = self.session.try_lock().map_err(|_| Failure::Busy)?;
            let session = guard.as_ref().ok_or(Failure::Login)?;
            session.admits_summary(&self.home, access)?;
            let (Some(handle), Some(view)) = (&session.selected, session.selection.presentation())
            else {
                let valid = session.expires.saturating_duration_since(Instant::now());
                return Ok(reply(None, None, valid));
            };
            (
                handle.clone(),
                view.clone(),
                session.permissions.clone(),
                session.inbox.is_some(),
                Arc::clone(&session.source),
                Arc::clone(&session.client),
                session.alive.subscribe(),
            )
        };
        let mut copy = PersonalUiaSelection::default();
        copy.select(expected.clone()).map_err(|_| Failure::Denied)?;
        // The read owns its clones. The client holds the exclusive rollover
        // checkpoint, so it must not outlive the session it came from.
        let read = Box::pin(async move {
            discovery::verify(&source)
                .await
                .map_err(|_| Failure::Expired)?;
            if client.refresh_selection(&mut copy).await? != PersonalUiaUpdate::Applied {
                return Err(Failure::Changed);
            }
            let view = copy.presentation().ok_or(Failure::Changed)?;
            if !same_presentation(&expected, view) {
                return Err(Failure::Changed);
            }
            let grant = read_grant(&client, &copy, permissions.as_ref(), had_inbox).await?;
            discovery::verify(&source)
                .await
                .map_err(|_| Failure::Expired)?;
            let inbox = grant.as_ref().and_then(|grant| grant.inbox.as_ref());
            let granted = grant
                .as_ref()
                .map_or(&view.capabilities, |grant| &grant.permissions.capabilities);
            let unread = visible_unread(
                inbox.map(|inbox| inbox.unread_count),
                view.unread_count,
                granted,
            );
            Ok::<_, Failure>((
                view.display_name.clone(),
                unread,
                grant.map(|grant| grant.until),
            ))
        });
        let (name, unread, until) = tokio::select! {
            biased;
            _ = ended.changed() => Err(Failure::Expired),
            result = read => result,
        }?;
        // Nothing is held and no effect is queued, so waiting is safe here.
        let guard = self.session.lock().await;
        let session = guard.as_ref().ok_or(Failure::Login)?;
        session.admits_summary(&self.home, access)?;
        if session.selected.as_ref() != Some(&handle) {
            return Err(Failure::Changed);
        }
        let deadline = until.map_or(session.expires, |until| until.min(session.expires));
        let valid = deadline.saturating_duration_since(Instant::now());
        if valid.is_zero() {
            return Err(Failure::Denied);
        }
        Ok(reply(Some(&name), unread, valid))
    }
}

/// The inbox is newer than the presentation. Without the right to read the
/// conversation the count is unknown, which is not the same as zero.
fn visible_unread(
    inbox: Option<u32>,
    presented: Option<u32>,
    granted: &[Capability],
) -> Option<u32> {
    inbox
        .or(presented)
        .filter(|_| granted.contains(&Capability::ReadConversation))
}

fn reply(name: Option<&str>, unread: Option<u32>, valid: Duration) -> Value {
    json!({"state":"summary", "name":name, "unread":unread, "valid_ms":valid.as_millis()})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_carries_only_the_navigation_fields() {
        assert_eq!(
            reply(Some("Ada"), Some(3), Duration::from_secs(5)),
            json!({"state":"summary", "name":"Ada", "unread":3, "valid_ms":5_000})
        );
    }

    #[test]
    fn unknown_unread_stays_distinct_from_zero() {
        let unknown = reply(Some("Ada"), None, Duration::from_secs(1));
        assert_eq!(unknown.get("unread"), Some(&Value::Null));
        let none = reply(Some("Ada"), Some(0), Duration::from_secs(1));
        assert_eq!(none.get("unread"), Some(&json!(0)));
        let unselected = reply(None, None, Duration::from_secs(1));
        assert_eq!(unselected.get("name"), Some(&Value::Null));
    }

    #[test]
    fn unread_needs_the_right_to_read_the_conversation() {
        let reader = [Capability::Discover, Capability::ReadConversation];
        assert_eq!(visible_unread(Some(2), Some(7), &reader), Some(2));
        assert_eq!(visible_unread(Some(0), Some(7), &reader), Some(0));
        assert_eq!(visible_unread(None, Some(7), &reader), Some(7));
        assert_eq!(visible_unread(None, None, &reader), None);
        assert_eq!(visible_unread(None, Some(7), &[Capability::Discover]), None);
    }
}
