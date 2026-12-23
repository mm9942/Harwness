use super::*;
use std::{fs, os::unix::fs::PermissionsExt, time::Duration};

struct Fixture {
    home: tempfile::TempDir,
    binding: Binding,
}

impl Fixture {
    fn new() -> Result<Self, ()> {
        let home = tempfile::tempdir().map_err(|_| ())?;
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).map_err(|_| ())?;
        let binding = Binding {
            alias: "test".into(),
            context: None,
            origin: "https://control.example".into(),
            enrollment: "device and pin".into(),
            generation: "login1".into(),
        };
        let store = Store::open(home.path(), true)?;
        assert!(store.load_if_present()?.is_none());
        store.save(&State {
            version: 1,
            binding: binding.clone(),
            activated: Some(time()?),
            challenge: None,
            reviews: vec![],
            pending: vec![],
        })?;
        Ok(Self { home, binding })
    }

    fn delivery(&self) -> Delivery {
        Delivery {
            home: self.home.path().to_owned(),
            binding: self.binding.clone(),
            slot: digest("one principal and assistant"),
            policy: digest("grant"),
            valid_until: Instant::now() + Duration::from_secs(300),
        }
    }

    fn store(&self) -> Result<Store, ()> {
        Store::open(self.home.path(), false)
    }
}

#[test]
fn maximum_profile_worth_of_distinct_pending_receipts_fits_the_private_file() -> Result<(), ()> {
    let fixture = Fixture::new()?;
    let store = fixture.store()?;
    let mut state = store.load()?;
    for index in 0..MAX_PENDING {
        state.pending.push(Pending {
            slot: digest(&format!("instance-{index}")),
            policy: digest("policy"),
            issued: time()?,
            ttl: RETENTION,
            sealed: "a".repeat(MAX_SEALED),
        });
    }
    assert!(valid(&state.pending));
    store.save(&state)?;
    assert_eq!(store.load()?.pending.len(), MAX_PENDING);
    state.pending.push(Pending {
        slot: digest("another"),
        policy: digest("policy"),
        issued: time()?,
        ttl: RETENTION,
        sealed: "abc".into(),
    });
    assert!(!valid(&state.pending));
    Ok(())
}

#[test]
fn encrypted_reselection_never_moves_a_message_to_another_account_or_credential() -> Result<(), ()>
{
    let mut fixture = Fixture::new()?;
    let payload = b"private checkpoint identity";
    let recorded = fixture.delivery().save(payload)?;
    assert!(fixture.delivery().save(b"cannot overwrite").is_err());
    let file = fixture
        .home
        .path()
        .join(super::super::DIR)
        .join(super::super::FILE);
    let bytes = fs::read(file).map_err(|_| ())?;
    assert!(!bytes.windows(payload.len()).any(|part| part == payload));
    assert_eq!(recorded.read()?.as_slice(), payload);
    {
        let store = fixture.store()?;
        let old = &fixture.binding;
        let now = time()?;
        assert!(
            carry(
                Some(store.load()?),
                &old.alias,
                "https://other.example",
                &old.enrollment,
                now
            )
            .is_empty()
        );
        assert!(
            carry(
                Some(store.load()?),
                &old.alias,
                &old.origin,
                "another enrollment",
                now
            )
            .is_empty()
        );
        assert!(
            carry(
                Some(store.load()?),
                &old.alias,
                &old.origin,
                &old.enrollment,
                now + RETENTION
            )
            .is_empty()
        );
        let pending = carry(
            Some(store.load()?),
            &old.alias,
            &old.origin,
            &old.enrollment,
            now,
        );
        assert_eq!(pending.len(), 1);
        fixture.binding.generation = "login2".into();
        store.save(&State {
            version: 1,
            binding: fixture.binding.clone(),
            activated: Some(now),
            challenge: None,
            reviews: vec![],
            pending,
        })?;
    }
    assert!(recorded.read().is_err());
    assert!(recorded.clear().is_err());
    let mut other = fixture.delivery();
    other.slot = digest("another principal");
    assert!(other.restore()?.is_none());
    let recovered = fixture.delivery().restore()?.ok_or(())?;
    assert_eq!(recovered.read()?.as_slice(), payload);
    recovered.clear()?;
    assert!(fixture.delivery().restore()?.is_none());
    let fresh = fixture.delivery().save(b"next")?;
    assert!(recovered.clear().is_err());
    assert_eq!(fresh.read()?.as_slice(), b"next");
    fixture.binding.logout(fixture.home.path())?;
    assert!(fresh.read().is_err());
    assert!(fixture.store()?.load()?.pending.is_empty());
    Ok(())
}

#[test]
fn tampering_expiry_or_a_replaced_grant_cannot_recover_the_checkpoint() -> Result<(), ()> {
    let fixture = Fixture::new()?;
    assert!(fixture.delivery().save(&[]).is_err());
    assert!(
        fixture
            .delivery()
            .save(&vec![1; MAX_CHECKPOINT + 1])
            .is_err()
    );
    let recorded = fixture.delivery().save(&vec![7; MAX_CHECKPOINT])?;
    {
        let store = fixture.store()?;
        let mut state = store.load()?;
        let row = state.pending.first_mut().ok_or(())?;
        assert!(row.live(row.issued));
        assert!(!row.live(row.issued - 1));
        assert!(!row.live(row.issued + row.ttl));
        row.ttl += 1;
        store.save(&state)?;
    }
    assert!(recorded.read().is_err());
    let mut updated = fixture.delivery();
    updated.policy = digest("new grant");
    assert!(updated.restore()?.is_none());
    assert!(fixture.store()?.load()?.pending.is_empty());
    Ok(())
}
