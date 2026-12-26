use core_sdk::{
    AppAdapterClient, AppAdapterHost, Dialect, Manifest, Operation, Snapshot, SourceRef, TextSlot,
};
use harw_app_adapter as core_sdk;
use std::sync::Arc;
uniffi::setup_scaffolding!();

#[derive(uniffi::Enum)]
pub enum Surface {
    Browser,
    Reader,
}
#[derive(uniffi::Record)]
pub struct SlotValue {
    pub id: u64,
    pub text: String,
}
#[derive(uniffi::Enum, Debug, PartialEq)]
pub enum Outcome {
    Pending,
    Reviewed,
    Cancelled,
    Invalid,
    Busy,
    Stale,
    Revoked,
    Conflict,
    Unknown,
    Denied,
    Unsupported,
    Version,
}
fn outcome(r: Result<core_sdk::Receipt, core_sdk::Error>) -> Outcome {
    use core_sdk::{Error as E, Status as S};
    match r.map(|r| r.status) {
        Ok(S::Pending) => Outcome::Pending,
        Ok(S::Cancelled) => Outcome::Cancelled,
        Ok(S::Reviewed) => Outcome::Reviewed,
        Err(E::Invalid) => Outcome::Invalid,
        Err(E::Busy) => Outcome::Busy,
        Err(E::Stale) => Outcome::Stale,
        Err(E::Revoked) => Outcome::Revoked,
        Err(E::Conflict) => Outcome::Conflict,
        Err(E::Unknown) => Outcome::Unknown,
        Err(E::Denied) => Outcome::Denied,
        Err(E::Unsupported) => Outcome::Unsupported,
        Err(E::Version) => Outcome::Version,
    }
}
#[derive(uniffi::Object)]
pub struct LocalPreview {
    host: AppAdapterHost,
    client: AppAdapterClient,
    source: SourceRef,
}
#[uniffi::export]
pub fn open_local_preview(
    major: u16,
    surface: Surface,
    document: u64,
    revision: u64,
    approved: bool,
) -> Option<Arc<LocalPreview>> {
    let dialect = match surface {
        Surface::Browser => Dialect::Browser,
        Surface::Reader => Dialect::Reader,
    };
    let source = SourceRef {
        document,
        revision,
        dialect,
    };
    let (host, client) = AppAdapterHost::builder(source)
        .register_local(
            Manifest {
                major,
                dialect,
                required: Operation::Preview,
            },
            approved,
        )
        .ok()?;
    Some(Arc::new(LocalPreview {
        host,
        client,
        source,
    }))
}
#[uniffi::export]
impl LocalPreview {
    pub fn start(&self, id: u64, document: u64, revision: u64, values: Vec<SlotValue>) -> Outcome {
        if values.len() > 64 {
            return Outcome::Invalid;
        }
        let slots = values
            .into_iter()
            .map(|v| TextSlot {
                id: v.id,
                text: v.text,
            })
            .collect();
        outcome(self.client.start(
            id,
            Snapshot {
                source: SourceRef {
                    document,
                    revision,
                    ..self.source
                },
                slots,
            },
        ))
    }
    pub async fn observe(&self, id: u64) -> Outcome {
        outcome(self.client.observe(id))
    }
    pub fn review(&self, id: u64, document: u64, revision: u64) -> Outcome {
        outcome(self.host.review(
            id,
            SourceRef {
                document,
                revision,
                ..self.source
            },
        ))
    }
    pub fn cancel(&self, id: u64) -> Outcome {
        outcome(self.client.cancel(id))
    }
    pub fn revoke(&self) {
        self.host.revoke()
    }
}
#[test]
fn entry() {
    assert!(open_local_preview(2, Surface::Browser, 1, 1, true).is_none());
    let p = open_local_preview(1, Surface::Reader, 1, 2, true).unwrap();
    assert_eq!(
        p.start(
            1,
            1,
            2,
            vec![SlotValue {
                id: 2,
                text: "A".into()
            }]
        ),
        Outcome::Pending
    );
    assert_eq!(p.review(1, 1, 3), Outcome::Stale);
    assert_eq!(p.cancel(1), Outcome::Cancelled);
    p.revoke();
    assert_eq!(p.review(1, 1, 2), Outcome::Revoked);
}
