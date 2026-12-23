//! One local question with own records and releases of another host. The
//! reservation is production. Neither a host nor a model is ever contacted.

use inference::{Ask, Pending, Request, Reservation, Review, fixture_answer, fixture_ask};

use super::*;

const QUESTION: &str = "Which colours fit together?";
const LOCAL_TEXT: &str = "The canvas is blue.";

/// `ideas` is readable, `garden` has no read grant. `palette` is released for
/// `processor`, `display` only for display.
struct Rig {
    reader: Fixture,
    processor: Destination,
    ticket: Ticket,
}

fn rig() -> TestResult<Rig> {
    let (source, reader, mut offer, expiry) = fixture()?;
    let display = issue(&source, &offer, &expiry, "display")?;
    let processor: Destination = serde_json::from_value(json!({
        "provider":"fixture-provider","model":"fixture-model","api":"openai-chat",
        "endpoint":"https://model.example","binding":ContentDigest::of(b"effective route"),
    }))?;
    offer.processor = Some(processor.clone());
    let ticket = issue(&source, &offer, &expiry, "model")?;
    attach(&reader, &display, "display", "display")?;
    attach(&reader, &ticket, "palette", "model")?;
    reader.create("garden")?;
    reader.create("ideas")?;
    // Only one space at a time is the write target.
    for (revision, space) in [(0, "garden"), (1, "ideas")] {
        reader.select(&["ideas", "garden"], space, revision)?;
        reader.allow(&format!("write-{space}"), Right::Write, space)?;
        reader.change(
            &format!("save-{space}"),
            write(space, 0, None),
            Some(LOCAL_TEXT),
        )?;
    }
    reader.allow("read-ideas", Right::Read, "ideas")?;
    Ok(Rig {
        reader,
        processor,
        ticket,
    })
}

fn ask(records: Option<&str>, sources: &[&str], store_turn: bool) -> TestResult<Ask> {
    let mut ask = fixture_ask("art", Timestamp::now())?;
    ask.records = records.map(str::to_owned);
    ask.sources = sources.iter().map(|name| (*name).to_owned()).collect();
    ask.store_turn = store_turn;
    Ok(ask)
}

impl Rig {
    fn reserve(
        &self,
        processor: &Destination,
        id: &str,
        query: &Ask,
        token: Option<&str>,
    ) -> Result<Reservation, HostError> {
        let context = self.reader.context(false);
        let request = Request {
            home: context.home,
            device: context.identity.device(),
            requested: None,
            mode: Mode::Local,
            id,
            query,
            question: QUESTION,
        };
        request.reserve(
            processor,
            token,
            &context,
            &self.reader.namespace()?,
            ContentDigest::of(b"fixture owner"),
            &|| Ok(()),
        )
    }

    fn review(&self, id: &str, query: &Ask) -> TestResult<Box<Review>> {
        match self.reserve(&self.processor, id, query, None)? {
            Reservation::Review(review) => Ok(review),
            _ => Err("no review".into()),
        }
    }

    fn confirm(&self, id: &str, query: &Ask) -> TestResult<Box<Pending>> {
        let review = self.review(id, query)?;
        match self.reserve(&self.processor, id, query, Some(&review.confirmation))? {
            Reservation::Pending(pending) => Ok(pending),
            _ => Err("not reserved".into()),
        }
    }

    fn refuses(&self, query: &Ask) -> bool {
        self.reserve(&self.processor, "refused", query, None)
            .is_err()
    }

    /// A stored question together with its answer.
    fn answered(&self, id: &str, query: &Ask) -> TestResult {
        self.confirm(id, query)?;
        let context = self.reader.context(false);
        let mut sealed = Err(HostError::Revoked);
        settings::tests::rewrite(&self.reader, |state| {
            sealed = fixture_answer(&context, state, id, QUESTION);
        })?;
        sealed?;
        Ok(())
    }
}

#[test]
fn one_confirmation_covers_both_groups_and_reserves_one_receipt() -> TestResult {
    let rig = rig()?;
    let before = rig.reader.state()?;
    let query = ask(Some("ideas:label"), &["palette"], false)?;
    let review = rig.review("first", &query)?;
    assert_eq!(review.sources.len(), 1);
    assert_eq!(review.remote_sources.len(), 1);
    assert!(!review.stores_turn);
    let report = review.report();
    assert_eq!(report["state"], "preview");
    assert_eq!(report["sources"][0]["selector"]["space"], "ideas");
    let shown = &report["remote_sources"][0];
    assert_eq!(shown["alias"], "palette");
    assert_eq!(shown["ticket"], json!(rig.ticket.id()?));
    assert_eq!(shown["host"], "source-internal");
    assert_eq!(shown["selector"]["space"], "shared");
    assert_eq!(report["question_sent_to_sources"], false);
    assert_eq!(report["stores_turn"], false);
    let text = report.to_string();
    assert!(!text.contains("indigo") && !text.contains(LOCAL_TEXT) && !text.contains(QUESTION));
    assert_eq!(rig.reader.state()?.revision, before.revision);

    let wrong = "0".repeat(64);
    assert!(
        rig.reserve(&rig.processor, "first", &query, Some(&wrong))
            .is_err()
    );
    assert_eq!(rig.reader.state()?.revision, before.revision);

    rig.confirm("first", &query)?;
    let after = rig.reader.state()?;
    assert_eq!(after.revision, before.revision + 1);
    assert_eq!(after.receipts.len(), before.receipts.len() + 1);
    for token in [None, Some(review.confirmation.as_str())] {
        let Reservation::Replayed(row) = rig.reserve(&rig.processor, "first", &query, token)?
        else {
            return Err("reserved twice".into());
        };
        assert_eq!(row.reserved_revision.get(), after.revision);
        assert!(!row.answered && !row.stored);
        assert_eq!(row.report()["sent_again"], false);
    }
    assert_eq!(rig.reader.state()?.revision, after.revision);
    Ok(())
}

#[test]
fn one_source_without_its_own_approval_refuses_the_whole_question() -> TestResult {
    let rig = rig()?;
    let before = rig.reader.state()?.revision;
    let good = ask(Some("ideas:label"), &["palette"], false)?;
    let cases: [(Option<&str>, &[&str]); 5] = [
        (None, &["display"]),
        (None, &["palette", "display"]),
        (None, &["palette", "unknown"]),
        (None, &["palette", "palette"]),
        (Some("ideas:label,garden:label"), &["palette"]),
    ];
    for (records, sources) in cases {
        assert!(rig.refuses(&ask(records, sources, false)?), "{sources:?}");
    }
    let mut altered = serde_json::to_value(&rig.processor)?;
    altered["binding"] = json!(ContentDigest::of(b"changed provider config"));
    let other: Destination = serde_json::from_value(altered)?;
    assert!(rig.reserve(&other, "refused", &good, None).is_err());
    // An approval for one processor is none for another.
    let review = rig.review("first", &good)?;
    assert!(
        rig.reserve(&other, "first", &good, Some(&review.confirmation))
            .is_err()
    );
    assert_eq!(rig.reader.state()?.revision, before);
    assert!(!rig.refuses(&good));
    assert!(!rig.refuses(&ask(None, &["palette"], false)?));
    Ok(())
}

#[test]
fn a_turn_is_kept_only_if_the_owner_and_the_store_want_it() -> TestResult {
    let rig = rig()?;
    rig.confirm("loose", &ask(None, &["palette"], false)?)?;
    let state = rig.reader.state()?;
    assert!(state.turns.is_empty() && state.pins.is_empty());

    let kept = ask(None, &["palette"], true)?;
    assert!(rig.review("kept", &kept)?.stores_turn);
    rig.confirm("kept", &kept)?;
    let state = rig.reader.state()?;
    assert!(state.turns.keys().eq(["kept"]));
    let turn = serde_json::to_value(&state.turns["kept"])?;
    assert_eq!(turn["remote"][0]["alias"], "palette");
    assert!(!turn.to_string().contains("indigo"));

    settings::tests::rewrite(&rig.reader, |state| {
        state.turns.clear();
        state.transcript = settings::TranscriptPolicy {
            revision: 1,
            mode: settings::TranscriptMode::Off,
            days: None,
        };
    })?;
    for (id, store_turn) in [("off-loose", false), ("off-kept", true)] {
        let query = ask(None, &["palette"], store_turn)?;
        assert!(!rig.review(id, &query)?.stores_turn);
        let before = rig.reader.state()?.receipts.len();
        rig.confirm(id, &query)?;
        let state = rig.reader.state()?;
        assert!(state.turns.is_empty());
        assert_eq!(state.receipts.len(), before + 1);
    }
    Ok(())
}

#[test]
fn the_memory_choice_of_a_conversation_also_limits_remote_sources() -> TestResult {
    let pin = |thread: &str, no_memory: bool| {
        Action::Profile(profile::Command::Pin {
            preset: profile::Preset::LocalShared,
            expected_revision: 0,
            thread: Some(thread.to_owned()),
            read: Vec::new(),
            write: None,
            no_memory,
            automatic_recall: false,
        })
    };
    let rig = rig()?;
    rig.reader.change("free", pin("free", false), None)?;
    rig.reader.change("closed", pin("closed", true), None)?;
    rig.reader.change(
        "default",
        Action::Profile(profile::Command::Default {
            preset: profile::Preset::LocalIndependent,
            expected_revision: 0,
        }),
        None,
    )?;
    let mut query = ask(None, &["palette"], false)?;
    for (thread, refused) in [("free", false), ("closed", true), ("art", true)] {
        query.thread = thread.into();
        assert_eq!(rig.refuses(&query), refused, "{thread}");
    }
    // An independent conversation still has the records of this device.
    assert!(!rig.refuses(&ask(Some("ideas:label"), &[], false)?));
    Ok(())
}

#[test]
fn a_turn_ends_with_the_source_that_it_used() -> TestResult {
    let rig = rig()?;
    rig.answered("first", &ask(None, &["palette"], true)?)?;
    let mut next = ask(None, &["palette"], true)?;
    next.previous = Some("first".into());
    rig.answered("second", &next)?;
    rig.answered("alone", &ask(Some("ideas:label"), &[], false)?)?;

    let context = rig.reader.context(false);
    let mut state = rig.reader.state()?;
    let shown = state.show_turn(&context, "first")?;
    assert_eq!(shown["remote_sources"][0]["alias"], "palette");
    let shown = state.show_turn(&context, "alone")?;
    assert!(shown.get("remote_sources").is_none());
    let mut late = rig.reader.context(false);
    late.now = rig.ticket.expires_at;
    assert!(state.show_turn(&late, "first").is_err());
    // The same ticket with another end is another approval.
    let end = context.now.checked_add(SignedDuration::from_secs(60))?;
    for row in state.remote.attached.values_mut() {
        row.expires_at = end;
    }
    assert!(state.show_turn(&context, "first").is_err());
    assert!(state.show_turn(&context, "alone").is_ok());
    let listed = state.history("art")?;
    assert_eq!(listed["turns"].as_array().map(Vec::len), Some(3));
    assert_eq!(state.forget_turn("first")?, 2);

    let detached = rig.reader.change(
        "detach",
        Action::Remote(Command::Detach {
            alias: "palette".into(),
        }),
        None,
    )?;
    assert_eq!(detached["details"]["retired_turns"], 2);
    assert!(rig.reader.state()?.turns.keys().eq(["alone"]));
    Ok(())
}

#[test]
fn a_continuation_names_the_remote_sources_again() -> TestResult {
    let rig = rig()?;
    rig.answered("first", &ask(None, &["palette"], true)?)?;
    let mut local = ask(Some("ideas:label"), &[], false)?;
    assert!(!rig.refuses(&local));
    local.previous = Some("first".into());
    assert!(rig.refuses(&local));
    // It need not be kept itself.
    let mut same = ask(None, &["palette"], false)?;
    same.previous = Some("first".into());
    assert!(!rig.refuses(&same));
    Ok(())
}
