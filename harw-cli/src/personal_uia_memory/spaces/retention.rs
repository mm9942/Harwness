//! Forget what the owner's policy no longer keeps in an assistant's own hosted
//! memory spaces. Mounted facts, the store shared between assistants, local
//! and private stores with their turns and the named facts of the first
//! memory form are never touched. Without a set limit nothing here runs.

use std::collections::BTreeSet;

use super::*;
use crate::personal_uia_policy::Expiry;

impl Expiry<'_> {
    /// Count, or with `apply` forget, the entries of the assistant's own
    /// memory spaces unchanged since `before`, together with everything
    /// derived from them. The caller holds membership, epoch and catalog.
    pub(crate) fn memories(&self, apply: bool) -> Result<u32, HostError> {
        let namespace = Namespace::hosted(self.record)?;
        // Reading first creates neither a store nor a key.
        let count = {
            let mut store = store::Store::open(self.dir, &namespace, false)?;
            let count = over_age(&store.read()?, self.before).len();
            store.current()?;
            count
        };
        if !apply || count == 0 {
            return Ok(number(count));
        }
        let mut store = store::Store::existing(self.dir, &namespace, true)?;
        let mut state = store.read()?;
        let expired = over_age(&state, self.before);
        if expired.is_empty() {
            store.current()?;
            return Ok(0);
        }
        if !state.make_room(1, true) {
            return Err(HostError::Busy("Belegspeicher voll.".into()));
        }
        let next = state
            .revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(unavailable)?;
        let now = Timestamp::now();
        // This also ends every grant, release and turn that names the text.
        for selector in &expired {
            state.tombstone(selector, now)?;
        }
        let request = digest(&(
            "uia-space-retention/v1",
            &namespace,
            self.before,
            &expired,
            next,
        ))?;
        state.revision = next.get();
        state.previous = store.head();
        state.receipts.insert(
            request.to_string(),
            model::Receipt {
                request,
                confirmation: request.to_string(),
                revision: next,
                record_revision: None,
            },
        );
        store.commit(&state, Timestamp::MAX, || Ok(()))?;
        Ok(number(expired.len()))
    }
}

fn number(count: usize) -> u32 {
    u32::try_from(count).unwrap_or(u32::MAX)
}

/// Every live own record over age and its live derivatives, each one once. A
/// derivative has no further ones.
fn over_age(state: &State, before: Timestamp) -> BTreeSet<RecordSelector> {
    let mut expired = BTreeSet::new();
    let mut derived = Vec::new();
    for (name, space) in &state.spaces {
        if space.external.is_some() {
            continue;
        }
        for (fact, record) in &space.records {
            let Some(value) = &record.value else { continue };
            let selector = RecordSelector {
                space: name.clone(),
                fact: fact.clone(),
            };
            if record.updated < before {
                expired.insert(selector);
            } else if !value.origins.is_empty() {
                derived.push((selector, &value.origins));
            }
        }
    }
    derived.retain(|(_, origins)| {
        origins
            .iter()
            .any(|origin| expired.contains(&origin.selector))
    });
    expired.extend(derived.into_iter().map(|(selector, _)| selector));
    expired
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::{
        super::{
            profile::tests::mounted,
            tests::{Fixture, write},
        },
        *,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn expiry<'a>(context: &Context<'a>, before: Timestamp) -> Expiry<'a> {
        Expiry {
            dir: context.instance,
            record: context.record(),
            before,
        }
    }

    fn live(state: &State) -> Vec<String> {
        state
            .spaces
            .iter()
            .filter(|(_, space)| space.records.values().any(|row| row.value.is_some()))
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// `a` with a derivative in `c`, both with grants, and nothing in `b`.
    fn filled(mode: Mode) -> TestResult<Fixture> {
        let f = Fixture::new(mode)?;
        for space in ["a", "b", "c"] {
            f.create(space)?;
            f.allow(&format!("write-{space}"), Right::Write, space)?;
        }
        f.select(&["a"], "a", 0)?;
        f.change("save-a", write("a", 0, None), Some("The heating is off."))?;
        f.allow("read-a", Right::Read, "a")?;
        f.allow("derive-a", Right::Derive, "a")?;
        f.select(&["a"], "c", 1)?;
        f.change(
            "save-c",
            write("c", 0, Some("a:label")),
            Some("Derived from the heating."),
        )?;
        Ok(f)
    }

    #[test]
    fn the_count_equals_what_is_forgotten_and_newer_entries_stay() -> TestResult {
        let f = filled(Mode::Hosted)?;
        f.select(&["a"], "b", 2)?;
        let context = f.context(false);
        let old = f.state()?.spaces["a"].records["label"].updated;
        let limit = old.checked_add(jiff::SignedDuration::from_nanos(1))?;
        // Only `a` is over age here, `c` is newer and goes with its origin.
        while Timestamp::now() <= limit {}
        f.change("save-b", write("b", 0, None), Some("The garden is wet."))?;
        assert_eq!(expiry(&context, old).memories(true)?, 0);
        let run = expiry(&context, limit);
        let before = f.state()?.revision;
        assert_eq!(run.memories(false)?, 2);
        assert_eq!(f.state()?.revision, before);
        assert_eq!(run.memories(true)?, 2);
        let state = f.state()?;
        assert_eq!(state.revision, before + 1);
        assert_eq!(live(&state), ["b"]);
        assert_eq!(state.spaces["a"].records["label"].revision.get(), 2);
        // Only the write grants name no text and stay.
        assert_eq!(state.grants.len(), 3);
        assert_eq!(run.memories(false)?, 0);
        assert_eq!(run.memories(true)?, 0);
        assert_eq!(f.state()?.revision, before + 1);
        Ok(())
    }

    #[test]
    fn a_mounted_record_is_no_entry_of_the_assistant() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let mut state = f.state()?;
        assert_eq!(over_age(&state, Timestamp::MAX).len(), 2);
        let root = mounted(&f.context(false).identity)?;
        state.spaces.get_mut("a").ok_or("space")?.external = Some(root);
        let left = over_age(&state, Timestamp::MAX);
        assert!(left.iter().map(|row| row.space.as_str()).eq(["c"]));
        Ok(())
    }

    #[test]
    fn nothing_is_created_and_a_local_or_foreign_store_stays() -> TestResult {
        let empty = Fixture::new(Mode::Hosted)?;
        let context = empty.context(false);
        assert_eq!(expiry(&context, Timestamp::MAX).memories(true)?, 0);
        assert_eq!(fs::read_dir(context.home)?.count(), 0);

        let local = filled(Mode::Local)?;
        let context = local.context(false);
        assert_eq!(expiry(&context, Timestamp::MAX).memories(true)?, 0);
        assert_eq!(live(&local.state()?), ["a", "c"]);

        // The store of all assistants has a name of its own.
        let own = Namespace::hosted(context.record())?;
        let shared = Namespace::shared(context.record(), context.holder())?;
        assert!(own != shared && !own.shared);
        Ok(())
    }

    #[test]
    fn a_store_in_use_is_left_for_the_next_run() -> TestResult {
        let f = filled(Mode::Hosted)?;
        let context = f.context(false);
        let namespace = f.namespace()?;
        let run = expiry(&context, Timestamp::MAX);
        let busy = store::Store::existing(context.instance, &namespace, true)?;
        assert!(matches!(run.memories(true), Err(HostError::Busy(_))));
        drop(busy);
        assert_eq!(live(&f.state()?), ["a", "c"]);
        assert_eq!(run.memories(true)?, 2);
        Ok(())
    }
}
