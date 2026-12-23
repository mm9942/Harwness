//! Encrypted offline copy of the newest pages, off until it is turned on for
//! one assistant. It stays on the connected device. The browser gets it only
//! inside a login that already confirmed this assistant and stores nothing.

use std::{
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::uia::{AssistantHistoryRole, is_personal_interaction_item_id};
use harw_tui::hosted::HostedConnector as _;
use harw_types::{ItemId, TenantId, ThreadId};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};

use super::super::{BrowserAccess, Capability, Failure, Result, Session, Snapshot};
use super::{Handled, Slot};
use crate::attach_cmd::hosted::personal::transcript_vault::{
    Conversation, Fault, Grounds, Message, Owner, Vault, now, term,
};

pub(super) const SLOT: Slot = Slot {
    available: |session| {
        session.permissions.as_ref().is_some_and(|grant| {
            [Capability::Discover, Capability::ReadConversation]
                .iter()
                .all(|right| grant.capabilities.contains(right))
        })
    },
    needs_device: |_| false,
    run,
};

/// The protected directory of the device pairing below the home.
const DIR: &str = "web-assistant";

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    /// Turning it off deletes the copy.
    Set {
        on: bool,
    },
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    _: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(async move { visit(session, home, operation) })
}

fn visit(session: &Session, home: &Path, operation: Value) -> Result<Value> {
    let operation = serde_json::from_value::<Operation>(operation).map_err(|_| Failure::Invalid)?;
    if let Operation::Set { on } = operation {
        session
            .set_offline_copy(home, on)
            .map_err(|_| Failure::Recovery)?;
    }
    session.offline_state(home).map_err(|_| Failure::Recovery)
}

/// One device registration and one local user of this page. A new pairing with
/// the same registration is the same owner, a new registration is not.
fn device(
    origin: &str,
    alias: &str,
    enrollment: &str,
    user: (u32, u32, &str),
    tenant: Option<&TenantId>,
) -> std::result::Result<String, Fault> {
    let (uid, gid, principal) = user;
    let bytes = serde_json::to_vec(&(
        "harw:web-transcript:device:v1",
        origin,
        alias,
        enrollment,
        uid,
        gid,
        principal,
        tenant,
    ))
    .map_err(|_| Fault)?;
    Ok(blake3::hash(&bytes).to_hex().to_string())
}

/// The part of a history page that is kept. Tools, the head and the older
/// token are not even read.
#[derive(Deserialize)]
struct Page {
    thread: Option<ThreadId>,
    messages: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    id: ItemId,
    role: AssistantHistoryRole,
    text: String,
    truncated: bool,
    // A token of this login. Only its presence counts.
    more: Option<IgnoredAny>,
    recorded_at: Option<String>,
}

impl From<Row> for Message {
    fn from(row: Row) -> Self {
        Self {
            id: row.id,
            role: row.role,
            text: row.text,
            truncated: row.truncated,
            more: row.more.is_some(),
            recorded_at: row.recorded_at,
        }
    }
}

/// What the page shows for at most this long. The rest of a cut message needs
/// a connection.
fn shown(assistant: &str, copy: &Conversation, limit: Duration) -> Option<Value> {
    let messages: Vec<_> = copy
        .messages
        .iter()
        .map(|message| {
            json!({
                "id":message.id.as_str(), "role":message.role, "text":message.text,
                "opening":is_personal_interaction_item_id(&message.id),
                "recorded_at":message.recorded_at,
                "truncated":message.truncated || message.more,
            })
        })
        .collect();
    Some(json!({
        "confirmed_at":copy.confirmed_at()?, "name":assistant, "thread_name":copy.name,
        "messages":messages, "valid_ms":u64::try_from(limit.as_millis()).ok()?,
    }))
}

impl Session {
    fn offline_vault(&self, home: &Path) -> std::result::Result<Option<Vault>, Fault> {
        Vault::open(home, &[DIR])
    }

    fn offline_owner(&self, row: &Snapshot) -> std::result::Result<Owner, Fault> {
        let binding = device(
            &self.binding.origin,
            &self.binding.alias,
            &self.binding.enrollment,
            (self.uid, self.gid, &self.principal),
            self.tenant.as_ref(),
        )?;
        Owner::new(&binding, row)
    }

    /// The selection with a right to read that still holds here, and how long.
    fn offline_grant(&self, home: &Path) -> Option<(&Snapshot, Grounds, Duration)> {
        self.selected.as_ref()?;
        let live = self.selection.presentation()?;
        let grant = self.permissions.as_ref()?;
        let left = self.grant_until?.checked_duration_since(Instant::now())?;
        (!left.is_zero()
            && grant.capabilities.contains(&Capability::ReadConversation)
            && self.expires > Instant::now()
            && self.source.verify().is_ok()
            && self.binding.current(home))
        .then(|| (live, Grounds::new(live, grant.grant_revision), left))
    }

    fn set_offline_copy(&self, home: &Path, on: bool) -> std::result::Result<(), Fault> {
        let vault = self.offline_vault(home)?;
        if on {
            let (live, grounds, _) = self.offline_grant(home).ok_or(Fault)?;
            let owner = self.offline_owner(live)?;
            return vault
                .ok_or(Fault)?
                .start(&owner, grounds, &live.display_name);
        }
        let live = self.selection.presentation().ok_or(Fault)?;
        match vault {
            Some(vault) => vault.erase(&self.offline_owner(live)?),
            None => Ok(()),
        }
    }

    fn offline_state(&self, home: &Path) -> std::result::Result<Value, Fault> {
        let live = self.selection.presentation().ok_or(Fault)?;
        let copy = match self.offline_vault(home)? {
            Some(vault) => vault.read(&self.offline_owner(live)?)?,
            None => None,
        };
        let time = copy
            .as_ref()
            .and_then(|copy| copy.shown(self.chat.thread(), now())?.confirmed_at());
        Ok(json!({"on":copy.is_some(), "confirmed_at":time}))
    }

    /// After a selection and its rights were confirmed. An error means that
    /// something may still be stored that must go.
    pub(in super::super) fn settle_offline_copy(&self, home: &Path) -> Result<()> {
        let settle = || -> std::result::Result<(), Fault> {
            let (Some(vault), Some(live)) =
                (self.offline_vault(home)?, self.selection.presentation())
            else {
                return Ok(());
            };
            let owner = self.offline_owner(live)?;
            let read = Capability::ReadConversation;
            let grant = self.permissions.as_ref();
            if !live.capabilities.contains(&read)
                || grant.is_some_and(|grant| !grant.capabilities.contains(&read))
            {
                return vault.erase(&owner);
            }
            // Without a reply the grant is unknown, which is no lost right.
            let Some(grant) = grant else {
                return Ok(());
            };
            let grounds = Grounds::new(live, grant.grant_revision);
            vault.settle(&owner, grounds, &live.display_name)
        };
        settle().map_err(|_| Failure::Recovery)
    }

    /// Best effort after a verified newest page. The page is shown either way.
    pub(in super::super) fn keep_offline_copy(&self, home: &Path, page: &Value) {
        let _ = self.keep_page(home, page);
    }

    fn keep_page(&self, home: &Path, page: &Value) -> std::result::Result<(), Fault> {
        let Some((live, grounds, left)) = self.offline_grant(home) else {
            return Ok(());
        };
        let (Some(ttl), Some(vault)) = (term(left), self.offline_vault(home)?) else {
            return Ok(());
        };
        let page = Page::deserialize(page).map_err(|_| Fault)?;
        if page.thread.as_ref() != self.chat.thread() {
            return Err(Fault);
        }
        let threads = &self.chat.threads;
        let row = |thread: &ThreadId| {
            threads.rows.iter().find(|row| {
                row.thread
                    .as_ref()
                    .is_some_and(|known| known.as_str() == thread.as_str())
            })
        };
        let kept = Conversation {
            name: page.thread.as_ref().and_then(|id| row(id)?.name.clone()),
            thread: page.thread,
            confirmed: now(),
            ttl,
            messages: page.messages.into_iter().map(Message::from).collect(),
        };
        // An unread list proves nothing about the other conversations.
        vault.keep(&self.offline_owner(live)?, &grounds, kept, |id| {
            threads.offered.is_none() || row(id).is_some()
        })
    }

    /// Only for a reply without a connection. This login confirmed the
    /// assistant before, and the reply carries no handle for a next step.
    pub(in super::super) fn offline_copy(&self, home: &Path) -> Option<Value> {
        let (live, grounds, left) = self.offline_grant(home)?;
        let vault = self.offline_vault(home).ok()??;
        let owner = self.offline_owner(live).ok()?;
        let copy = vault.read(&owner).ok()??;
        if copy.grounds != grounds {
            let _ = vault.erase(&owner);
            return None;
        }
        let now = now();
        let page = copy.shown(self.chat.thread(), now)?;
        let rest = Duration::from_secs(u64::try_from(page.remaining(now)?).ok()?);
        let login = self.expires.saturating_duration_since(Instant::now());
        shown(&copy.display_name, page, left.min(rest).min(login))
    }

    /// With a complete authenticated list. The messages go until an assistant
    /// is selected again, and only the choice of the owner stays.
    pub(in super::super) fn sweep_offline_copies(&self, home: &Path, rows: &[(String, Snapshot)]) {
        let sweep = || -> std::result::Result<(), Fault> {
            let Some(vault) = self.offline_vault(home)? else {
                return Ok(());
            };
            let owners = rows
                .iter()
                .map(|(_, row)| self.offline_owner(row))
                .collect::<std::result::Result<Vec<_>, _>>()?;
            // One that stays must not save the others.
            let others = vault.keep_only(&owners);
            let blanked = owners
                .iter()
                .fold(Ok(()), |result, owner| vault.blank(owner).and(result));
            others.and(blanked)
        };
        let _ = sweep();
    }

    /// The selection changed on the host. Its old messages do not stay.
    pub(in super::super) fn withdraw_offline_copy(&self, home: &Path) {
        if let Some(live) = self.selection.presentation()
            && let Ok(Some(vault)) = self.offline_vault(home)
            && let Ok(owner) = self.offline_owner(live)
        {
            let _ = vault.blank(&owner);
        }
    }

    /// Every copy of this page, at the end of a login or of a right.
    pub(in super::super) fn erase_offline_copies(&self, home: &Path) -> Result<()> {
        self.offline_vault(home)
            .and_then(|vault| vault.map_or(Ok(()), |vault| vault.keep_only(&[])))
            .map_err(|_| Failure::Recovery)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn only_the_two_exact_operations_are_accepted() {
        let parse = serde_json::from_value::<Operation>;
        assert!(matches!(
            parse(json!({"op":"open"})),
            Ok(Operation::Open {})
        ));
        assert!(matches!(
            parse(json!({"op":"set","on":true})),
            Ok(Operation::Set { on: true })
        ));
        for wrong in [
            json!({"op":"open","thread":"house"}),
            json!({"op":"set"}),
            json!({"op":"set","on":"yes"}),
            json!({"op":"set","on":true,"days":30}),
            json!({"op":"read"}),
            Value::Null,
        ] {
            assert!(parse(wrong).is_err());
        }
    }

    #[test]
    fn a_page_leaves_its_tokens_and_tools_behind() -> TestResult {
        let page = json!({
            "messages":[
                {"id":"one","role":"user","text":"first","opening":false,
                    "recorded_at":"2030-01-01T10:00:00Z","truncated":false,
                    "more":"private-token","tools":{"name":"private-tool"}},
                {"id":"two","role":"assistant","text":"second","opening":false,
                    "recorded_at":null,"truncated":false,"more":null,"tools":null},
            ],
            "older":"private-older", "head":"private-head", "thread":null,
        });
        let page = Page::deserialize(&page)?;
        let kept = Conversation {
            thread: page.thread,
            name: None,
            confirmed: 1_000,
            ttl: 60,
            messages: page.messages.into_iter().map(Message::from).collect(),
        };
        assert!(!serde_json::to_string(&kept)?.contains("private-"));

        let value = shown("Sol", &kept, Duration::from_secs(9)).ok_or("no copy")?;
        assert_eq!(value["name"], json!("Sol"));
        assert_eq!(value["valid_ms"], json!(9_000));
        assert_eq!(value["confirmed_at"], json!("1970-01-01T00:16:40Z"));
        assert_eq!(value["messages"][0]["truncated"], json!(true));
        assert_eq!(value["messages"][1]["truncated"], json!(false));
        assert_eq!(value["messages"][1]["recorded_at"], Value::Null);
        // Nothing here could be used for a next step.
        for name in ["selection", "head", "older", "review", "thread"] {
            assert!(value.get(name).is_none(), "{name}");
        }
        Ok(())
    }

    #[test]
    fn a_page_without_its_conversation_is_refused() {
        assert!(Page::deserialize(&json!({"status":"unavailable"})).is_err());
        let wrong = json!({"thread":7, "messages":[]});
        assert!(Page::deserialize(&wrong).is_err());
    }

    #[test]
    fn every_login_identity_has_its_own_copy() -> TestResult {
        let tenant = TenantId::try_from_str("house")?;
        let of = |origin, alias, enrollment, user, tenant| {
            device(origin, alias, enrollment, user, tenant).map_err(|_| "device")
        };
        let mine = of("https://a", "studio", "one", (1, 2, "mia"), None)?;
        assert_eq!(mine, of("https://a", "studio", "one", (1, 2, "mia"), None)?);
        for other in [
            of("https://b", "studio", "one", (1, 2, "mia"), None)?,
            of("https://a", "cellar", "one", (1, 2, "mia"), None)?,
            of("https://a", "studio", "two", (1, 2, "mia"), None)?,
            of("https://a", "studio", "one", (3, 2, "mia"), None)?,
            of("https://a", "studio", "one", (1, 3, "mia"), None)?,
            of("https://a", "studio", "one", (1, 2, "tom"), None)?,
            of("https://a", "studio", "one", (1, 2, "mia"), Some(&tenant))?,
        ] {
            assert_ne!(mine, other);
        }
        Ok(())
    }
}
