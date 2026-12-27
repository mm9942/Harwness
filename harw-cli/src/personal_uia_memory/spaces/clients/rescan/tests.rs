use std::{error::Error, fs};

use harw_protocol::uia::{AssistantInstanceRef, AssistantMemoryCandidateReason, CoordinatorRef};

use super::super::super::{
    learning::tests::{exclude, learns},
    settings::{Command as Tuning, Learning},
    shared::tests::Rig,
    tests::Fixture,
};
use super::*;
use crate::{
    personal_uia_provision::STORE, personal_uia_workbench::setup::identity,
    session_serve_remote::remote_state_dir,
};

mod acceptance;
mod rollback;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;
const EXCERPT: &str = "I prefer green tea with breakfast.";

fn example_source(context: &Context<'_>) -> learning::ReviewSource {
    learning::ReviewSource {
        session: context.record().canonical_session.clone(),
        chat: learning::ReviewChat::Assistant { thread: None },
        message: ContentDigest::of(b"eligible pair in the original conversation"),
    }
}

struct ScanFixture {
    rig: Rig,
    source: Source,
    reviews: Arc<Reviews>,
}

impl ScanFixture {
    fn new() -> TestResult<Self> {
        let f = Fixture::new(Mode::Hosted)?;
        for space in ["a", "b"] {
            f.create(space)?;
        }
        f.select(&["a", "b"], "a", 0)?;
        for space in ["a", "b"] {
            f.allow(&format!("write-{space}"), Right::Write, space)?;
        }
        f.change("enable-a", learns(Learning::ApprovedAutomatic, 0), None)?;
        f.change(
            "enable-b",
            Action::Settings(Tuning::Space {
                space: "b".into(),
                learning: Some(Learning::Manual),
                retain_days: None,
                review_days: None,
                expected_revision: 0,
            }),
            None,
        )?;
        Self::share(&f, "share", true)?;

        let rig = Rig::new(f)?;
        let context = rig.f.context(true);
        let remote = remote_state_dir(context.home)?;
        let directory = open_private(&remote.join(STORE))?;
        let source = Source {
            home: context.home.to_path_buf(),
            identity: identity(&open_private(&remote)?)?,
            profile: harw_home::active_profile_name(context.home),
            instance: AssistantInstanceRef {
                key: rig.first.instance.clone(),
                coordinator: CoordinatorRef {
                    node: rig.first.coordinator_node.clone(),
                    key_fingerprint: rig.first.coordinator_key,
                    epoch: context.source_epoch.ok_or("fixture epoch")?,
                },
            },
            remote,
            directory: Arc::new(directory),
        };
        let models = source.home.join("models");
        fs::create_dir(&models)?;
        fs::write(
            models.join("fixture-model.toml"),
            "id = 'fixture-model'\nprovider = 'fixture-provider'\ncontext_window = 32768\n",
        )?;
        fs::create_dir(source.home.join("providers"))?;

        let fixture = Self {
            rig,
            source,
            reviews: Arc::new(Reviews::default()),
        };
        fixture.destination("v1")?;
        Ok(fixture)
    }

    fn share(f: &Fixture, id: &str, save: bool) -> TestResult {
        f.change(
            id,
            Action::Clients(super::super::Command::Share {
                spaces: vec!["a".into(), "b".into()],
                project_records: Vec::new(),
                expires_at: None,
                view: true,
                save,
                forget: false,
                select: false,
                revoke: false,
                manage_shared: false,
                grant: false,
            }),
            None,
        )?;
        Ok(())
    }

    fn destination(&self, path: &str) -> TestResult {
        fs::write(
            self.source.home.join("providers/fixture-provider.toml"),
            format!(
                "name = 'fixture-provider'\napi = 'openai-chat'\nbase_url = 'http://127.0.0.1:39111/{path}'\nauth_header = 'none'\nenabled = true\n"
            ),
        )?;
        Ok(())
    }

    fn request(&self, action: Request) -> Result<ResultView, HostError> {
        let context = self.rig.f.context(true);
        let context = context.installed()?;
        let state = self.rig.f.state()?;
        let enrollment = state
            .clients
            .get(&context.identity.slot()?)
            .ok_or(HostError::Revoked)?;
        let mut deadline = context.device_grant.ok_or(HostError::Revoked)?.1;
        self.reviews.request(
            &self.source,
            &context,
            enrollment,
            &state,
            &action,
            &mut deadline,
            &|| Ok(()),
        )
    }

    fn preview(&self, space: &str, expected: u64) -> TestResult<ContentDigest> {
        let ResultView::RescanPreview {
            space: shown,
            expected: revision,
            provider,
            model,
            origin,
            proof,
        } = self.request(Request::PreviewRescan {
            space: space.into(),
            expected,
        })?
        else {
            return Err("expected a rescan preview".into());
        };
        assert_eq!((shown.as_str(), revision), (space, expected));
        assert_eq!(provider, "fixture-provider");
        assert_eq!(model, "fixture-model");
        assert_eq!(origin.as_deref(), Some("http://127.0.0.1:39111"));
        Ok(proof)
    }
}

fn confirm(space: &str, expected: u64, proof: ContentDigest) -> Request {
    Request::Rescan {
        space: space.into(),
        expected,
        proof,
    }
}

#[test]
fn preview_delivery_rechecks_the_current_ticket_route_and_capture_policy() -> TestResult {
    let fixture = ScanFixture::new()?;
    let first = fixture.preview("a", 1)?;
    let proof = fixture.preview("a", 1)?;
    let context = fixture.rig.f.context(true);
    let mut state = fixture.rig.f.state()?;
    let enrollment = state
        .clients
        .get_mut(&context.identity.slot()?)
        .ok_or("enrollment")?;
    enrollment.binding = digest(&(
        fixture.source.profile.as_str(),
        fixture.source.identity,
        context.record(),
    ))?;
    let sharing = enrollment.revision;
    let deliver = |proof| {
        let mut sent = false;
        let result = fixture.reviews.deliver_ticket(
            &fixture.source,
            &context,
            &state,
            (proof, sharing),
            (false, true),
            &mut || {
                sent = true;
                Ok(())
            },
        );
        assert_eq!(sent, matches!(result, Ok(Poll::Ready(()))));
        result
    };
    assert_eq!(deliver(first), Err(PortError::Revoked));
    {
        let _busy = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        assert_eq!(deliver(proof), Ok(Poll::Pending));
    }
    assert_eq!(deliver(proof)?, Poll::Ready(()));
    fixture.destination("v2")?;
    assert_eq!(deliver(proof), Err(PortError::Revoked));
    fixture.destination("v1")?;

    crate::personal_uia_policy::tests::store_policy(
        &fixture.source.remote,
        context.record(),
        |policy| policy.settings.memory_capture = false,
    )?;
    assert_eq!(deliver(proof), Err(PortError::Revoked));
    assert!(matches!(
        fixture.request(confirm("a", 1, proof)),
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        fixture.request(Request::PreviewRescan {
            space: "a".into(),
            expected: 1
        }),
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        fixture.request(Request::PreviewBroadRescan {
            space: "a".into(),
            expected: 1
        }),
        Err(HostError::Revoked)
    ));
    Ok(())
}

#[test]
fn the_latest_preview_binds_the_exact_route_space_and_sharing() -> TestResult {
    let fixture = ScanFixture::new()?;
    let before = fixture.rig.f.state()?.revision;
    let first = fixture.preview("a", 1)?;
    let proof = fixture.preview("a", 1)?;
    assert_ne!(first, proof);
    assert_eq!(fixture.rig.f.state()?.revision, before);

    for invalid in [first, ContentDigest::of(b"not a preview")] {
        assert!(matches!(
            fixture.request(confirm("a", 1, invalid)),
            Err(HostError::Revoked)
        ));
    }
    assert!(matches!(
        fixture.request(Request::RescanStatus { proof }),
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        fixture.request(confirm("b", 1, proof)),
        Ok(ResultView::Conflict {
            current_revision: Some(1)
        })
    ));

    // The shown origin is identical, but the reviewed request path changed.
    fixture.destination("other")?;
    assert!(matches!(
        fixture.request(confirm("a", 1, proof)),
        Err(HostError::Revoked)
    ));
    fixture.destination("v1")?;
    ScanFixture::share(&fixture.rig.f, "withdraw-save", false)?;
    assert!(matches!(
        fixture.request(confirm("a", 1, proof)),
        Err(HostError::Revoked)
    ));
    ScanFixture::share(&fixture.rig.f, "restore-save", true)?;
    assert!(matches!(
        fixture.request(confirm("a", 1, proof)),
        Err(HostError::Revoked)
    ));
    Ok(())
}

#[test]
fn a_new_selection_or_conversation_exclusion_closes_an_old_preview() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = fixture.preview("a", 1)?;
    fixture.rig.f.select(&["a", "b"], "b", 1)?;
    assert!(matches!(
        fixture.request(confirm("a", 1, proof)),
        Ok(ResultView::Conflict {
            current_revision: Some(2)
        })
    ));
    assert!(matches!(
        fixture.request(confirm("b", 2, proof)),
        Err(HostError::Revoked)
    ));
    assert!(matches!(
        fixture.request(Request::RescanStatus { proof }),
        Err(HostError::Revoked)
    ));

    let proof = fixture.preview("b", 2)?;
    exclude(&fixture.rig.f)?;
    assert!(matches!(
        fixture.request(confirm("b", 2, proof)),
        Err(HostError::Revoked)
    ));
    assert!(fixture.preview("b", 2).is_err());
    Ok(())
}

#[tokio::test]
async fn confirming_a_fresh_preview_reserves_the_scan() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = fixture.preview("a", 1)?;
    assert!(matches!(
        fixture.request(confirm("a", 1, proof))?,
        ResultView::RescanPending { proof: report } if report == proof
    ));
    // This fixture has no mounted device grant to admit an actual model call.
    assert!(fixture.rig.f.state()?.candidates.is_empty());
    Ok(())
}

#[test]
fn duplicate_confirmation_and_status_replay_the_same_run() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = fixture.preview("a", 1)?;

    // The detached worker requires a separately mounted grant and provider.
    // Drive only its completion state here, leaving replay to the real API.
    let set_phase = |phase| -> TestResult {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets.values_mut().find(|ticket| ticket.proof == proof);
        ticket.ok_or("ticket")?.phase = phase;
        Ok(())
    };
    set_phase(Phase::Running {
        started: Instant::now(),
    })?;
    assert!(matches!(
        fixture.request(Request::PreviewRescan {
            space: "a".into(),
            expected: 1
        }),
        Err(HostError::Busy(_))
    ));
    for action in [confirm("a", 1, proof), Request::RescanStatus { proof }] {
        assert!(matches!(
            fixture.request(action)?,
            ResultView::RescanPending { proof: report } if report == proof
        ));
    }

    set_phase(Phase::Finished(Some(Counts {
        scanned: 3,
        skipped: 2,
        added: 1,
        existing: 0,
        limited: true,
        ..Counts::default()
    })))?;
    for action in [confirm("a", 1, proof), Request::RescanStatus { proof }] {
        assert!(matches!(
            fixture.request(action)?,
            ResultView::Rescanned {
                scanned: 3,
                skipped: 2,
                added: 1,
                existing: 0,
                limited: true
            }
        ));
    }
    assert!(fixture.rig.f.state()?.candidates.is_empty());

    for expire in [false, true] {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets.values_mut().find(|ticket| ticket.proof == proof);
        let ticket = ticket.ok_or("ticket")?;
        if expire {
            ticket.expires = Timestamp::UNIX_EPOCH;
        } else {
            ticket.phase = Phase::Finished(None);
        }
        drop(tickets);
        let result = fixture.request(confirm("a", 1, proof));
        if expire {
            assert!(matches!(result, Err(HostError::Revoked)));
        } else {
            assert!(matches!(result, Err(HostError::Denied(_))));
        }
    }
    Ok(())
}

#[test]
fn a_pending_reply_survives_its_own_write_but_keeps_exact_authority() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = fixture.preview("a", 1)?;
    let context = fixture.rig.f.context(true);
    let namespace = fixture.rig.f.namespace()?;
    let mut before = fixture.rig.f.state()?;
    let slot = context.identity.slot()?;
    let binding = digest(&(
        fixture.source.profile.as_str(),
        fixture.source.identity,
        context.record(),
    ))?;
    let enrollment = before.clients.get_mut(&slot).ok_or("enrollment")?;
    enrollment.binding = binding;
    let sharing = enrollment.revision;
    let target = approved_target(&before.clients[&slot], &before, &context)?;
    {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets
            .values_mut()
            .find(|row| row.proof == proof)
            .ok_or("ticket")?;
        ticket.phase = Phase::Running {
            started: Instant::now(),
        };
    }
    let transmit = |state: &State, (proof, sharing)| {
        let mut sent = false;
        let result = fixture.reviews.deliver_ticket(
            &fixture.source,
            &context,
            state,
            (proof, sharing),
            (false, false),
            &mut || {
                sent = true;
                Ok(())
            },
        );
        assert_eq!(sent, matches!(result, Ok(Poll::Ready(()))));
        result
    };
    assert!(matches!(
        fixture.request(Request::RescanStatus { proof })?,
        ResultView::RescanPending { proof: report } if report == proof
    ));
    assert_eq!(transmit(&before, (proof, sharing))?, Poll::Ready(()));
    {
        let mut store = store::Store::existing(context.instance, &namespace, true)?;
        let mut state = store.read()?;
        state.clients.get_mut(&slot).ok_or("enrollment")?.binding = binding;
        assert_eq!(
            learning::stage_review(
                &context,
                &mut state,
                &target,
                EXCERPT,
                &example_source(&context)
            )?,
            learning::Kept::Waiting
        );
        let next = mutations::increment(state.revision)?;
        let receipt = digest(&("rescan-test", proof, next))?;
        state.settle_candidate(
            receipt.to_string(),
            receipt,
            next,
            NonZeroU64::MIN,
            store.head(),
        )?;
        store.commit(&state, target.until, || Ok(()))?;
    }
    {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets
            .values_mut()
            .find(|row| row.proof == proof)
            .ok_or("ticket")?;
        ticket.phase = Phase::Finished(Some(Counts {
            added: 1,
            ..Counts::default()
        }));
    }
    let after = fixture.rig.f.state()?;
    assert_ne!(digest(&before)?, digest(&after)?);
    assert_eq!(transmit(&after, (proof, sharing))?, Poll::Ready(()));
    assert!(transmit(&after, (ContentDigest::of(b"different proof"), sharing)).is_err());
    fixture.destination("changed")?;
    assert!(transmit(&after, (proof, sharing)).is_err());
    fixture.destination("v1")?;
    let mut withdrawn = fixture.rig.f.state()?;
    withdrawn.clients.remove(&slot);
    assert!(transmit(&withdrawn, (proof, sharing)).is_err());
    fixture.rig.f.select(&["a", "b"], "b", 1)?;
    assert!(transmit(&fixture.rig.f.state()?, (proof, sharing)).is_err());
    Ok(())
}

fn publish_waiting(fixture: &ScanFixture) -> TestResult<(NonZeroU64, ContentDigest)> {
    let context = fixture.rig.f.context(true);
    let namespace = fixture.rig.f.namespace()?;
    {
        let mut store = store::Store::existing(context.instance, &namespace, true)?;
        let mut state = store.read()?;
        let enrollment = &state.clients[&context.identity.slot()?];
        let sharing = enrollment.revision;
        let target = approved_target(enrollment, &state, &context)?;
        assert_eq!(target.learning, AssistantMemoryLearning::ApprovedAutomatic);
        assert!(state.spaces["a"].records.is_empty() && state.saved.is_empty());
        assert!(learning::review_id(&context, &state, "a", EXCERPT)?.is_some());
        assert_eq!(
            learning::stage_review(
                &context,
                &mut state,
                &target,
                EXCERPT,
                &example_source(&context)
            )?,
            learning::Kept::Waiting
        );
        assert!(learning::review_id(&context, &state, "a", EXCERPT)?.is_none());
        assert_eq!(
            learning::stage_review(
                &context,
                &mut state,
                &target,
                EXCERPT,
                &example_source(&context)
            )?,
            learning::Kept::Duplicate
        );
        let row_id = state.candidates.values().next().ok_or("candidate")?.id;
        assert_eq!(state.candidates.len(), 1);
        let next = mutations::increment(state.revision)?;
        let receipt = digest(&("rescan-test", row_id, next))?;
        state.settle_candidate(
            receipt.to_string(),
            receipt,
            next,
            NonZeroU64::MIN,
            store.head(),
        )?;
        store.commit(&state, target.until, || Ok(()))?;
        Ok((sharing, row_id))
    }
}

#[test]
fn staging_under_automatic_learning_still_requires_owner_review() -> TestResult {
    let fixture = ScanFixture::new()?;
    let context = fixture.rig.f.context(true);
    let (sharing, row_id) = publish_waiting(&fixture)?;
    let grant = context.send.ok_or("device grant")?;
    let request = AssistantMemoryRequest {
        instance: fixture.source.instance.clone(),
        definition: context.record().definition.clone(),
        config_revision: context.record().config_revision,
        grant_revision: grant.revision,
        sharing_revision: Some(sharing),
        action: Request::Candidates {
            action: CandidateRequest::List { offset: 0 },
        },
    };
    let (reply, _) = provider::review(
        &context,
        digest(context.record())?,
        grant.expires_at,
        &request,
        || Ok(()),
    )?;
    let ResultView::Candidates { result } = reply.result else {
        return Err("expected waiting candidates".into());
    };
    // A caller lacking the original source witness cannot see the draft.
    assert!(result.rows.is_empty() && result.next_offset.is_none());
    let state = fixture.rig.f.state()?;
    let enrolled = &state.clients[&context.identity.slot()?];
    let mut deadline = enrolled.deadline(&context, grant.expires_at)?;
    let check = |source: &learning::ReviewSource| {
        (source == &example_source(&context))
            .then_some(())
            .ok_or(HostError::Revoked)
    };
    let mut guard = candidates::ReviewGuard::new(&check);
    let ResultView::Candidates { result } =
        enrolled.project(&state, &context, &request.action, &mut deadline, &mut guard)?
    else {
        return Err("expected authorized candidates".into());
    };
    assert!(guard.shown == [example_source(&context)]);
    let [row] = result.rows.as_slice() else {
        return Err("expected one waiting candidate".into());
    };
    assert_eq!(row.id, row_id);
    assert_eq!(row.draft.text, EXCERPT);
    assert_eq!(row.reason, AssistantMemoryCandidateReason::LookBack);
    assert!(result.saved.is_empty());
    let state = fixture.rig.f.state()?;
    assert!(state.spaces["a"].records.is_empty() && state.saved.is_empty());
    Ok(())
}

fn broad_preview(fixture: &ScanFixture) -> TestResult<ContentDigest> {
    let ResultView::BroadRescanPreview {
        proof,
        provider,
        model,
        ..
    } = fixture.request(Request::PreviewBroadRescan {
        space: "a".into(),
        expected: 1,
    })?
    else {
        return Err("expected a broad preview".into());
    };
    assert_eq!(
        (provider.as_str(), model.as_str()),
        ("fixture-provider", "fixture-model")
    );
    Ok(proof)
}

#[test]
fn broader_consent_proofs_cannot_be_used_for_normal_review_or_the_reverse() -> TestResult {
    let fixture = ScanFixture::new()?;
    let narrow = fixture.preview("a", 1)?;
    for action in [
        Request::BroadRescan {
            space: "a".into(),
            expected: 1,
            proof: narrow,
        },
        Request::BroadRescanStatus { proof: narrow },
        Request::CancelBroadRescan { proof: narrow },
    ] {
        assert!(matches!(fixture.request(action), Err(HostError::Revoked)));
    }
    let broad = broad_preview(&fixture)?;
    for action in [
        confirm("a", 1, broad),
        Request::RescanStatus { proof: broad },
    ] {
        assert!(matches!(fixture.request(action), Err(HostError::Revoked)));
    }
    assert!(matches!(
        fixture.request(Request::BroadRescanStatus { proof: broad }),
        Err(HostError::Revoked)
    ));
    Ok(())
}

#[test]
fn cancelling_a_preview_is_final_without_starting_a_worker() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = broad_preview(&fixture)?;
    for action in [
        Request::CancelBroadRescan { proof },
        Request::BroadRescan {
            space: "a".into(),
            expected: 1,
            proof,
        },
        Request::BroadRescanStatus { proof },
    ] {
        assert!(matches!(
            fixture.request(action)?,
            ResultView::BroadRescanned {
                added: 0,
                existing: 0,
                completed: 0,
                pages: 0,
                cancelled: true,
                ..
            }
        ));
    }
    assert!(fixture.rig.f.state()?.candidates.is_empty());
    Ok(())
}

#[test]
fn broad_progress_replays_and_cancel_does_not_restart_or_publish() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = broad_preview(&fixture)?;
    {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets
            .values_mut()
            .find(|row| row.proof == proof)
            .ok_or("ticket")?;
        ticket.phase = Phase::Running {
            started: Instant::now(),
        };
        ticket.run.set_pages(
            4,
            Counts {
                existing: 7,
                ..Counts::default()
            },
        )?;
        ticket.run.begin_page(0)?;
        ticket.run.page_completed(0)?;
    }
    for action in [
        Request::BroadRescanStatus { proof },
        Request::BroadRescan {
            space: "a".into(),
            expected: 1,
            proof,
        },
    ] {
        assert!(matches!(
            fixture.request(action)?,
            ResultView::BroadRescanPending {
                completed: 1,
                pages: 4,
                ..
            }
        ));
    }
    for action in [
        Request::CancelBroadRescan { proof },
        Request::BroadRescanStatus { proof },
        Request::BroadRescan {
            space: "a".into(),
            expected: 1,
            proof,
        },
    ] {
        assert!(matches!(
            fixture.request(action)?,
            ResultView::BroadRescanned {
                completed: 1,
                pages: 4,
                cancelled: true,
                added: 0,
                existing: 0,
                ..
            }
        ));
    }
    assert!(fixture.rig.f.state()?.candidates.is_empty());
    Ok(())
}

#[test]
fn a_completed_broad_review_wins_a_later_cancel() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = broad_preview(&fixture)?;
    {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets
            .values_mut()
            .find(|row| row.proof == proof)
            .ok_or("ticket")?;
        ticket.phase = Phase::Finished(Some(Counts {
            added: 2,
            completed: 4,
            pages: 4,
            ..Counts::default()
        }));
    }
    assert!(matches!(
        fixture.request(Request::CancelBroadRescan { proof })?,
        ResultView::BroadRescanned {
            added: 2,
            completed: 4,
            pages: 4,
            cancelled: false,
            ..
        }
    ));
    Ok(())
}

#[test]
fn four_pages_share_one_twenty_four_candidate_limit() -> TestResult {
    let fixture = ScanFixture::new()?;
    let context = fixture.rig.f.context(true);
    let mut state = fixture.rig.f.state()?;
    let enrollment = &state.clients[&context.identity.slot()?];
    let target = approved_target(enrollment, &state, &context)?;
    let proposals: Vec<_> = (0..96)
        .map(|i| chat_sources::Proposal {
            text: format!("I prefer tea blend {i:02}."),
            evidence: ContentDigest::of(format!("page-item-{i}").as_bytes()),
            source: example_source(&context),
        })
        .collect();
    let mut counts = Counts {
        completed: 4,
        pages: 4,
        ..Counts::default()
    };
    let evidence = stage_selection(
        &context,
        &mut state,
        &target,
        &proposals,
        &(0..96).collect::<Vec<_>>(),
        &mut counts,
    )?;
    assert_eq!(evidence.len(), 24);
    assert_eq!(counts.added, 24);
    assert!(counts.limited);
    assert_eq!(state.candidates.len(), 24);
    assert!(state.spaces["a"].records.is_empty() && state.saved.is_empty());
    // Staging is only in this private in-memory snapshot; publication remains
    // the caller's single atomic commit after final source revalidation.
    assert!(fixture.rig.f.state()?.candidates.is_empty());
    Ok(())
}

#[test]
fn a_prepared_broad_pending_frame_is_withheld_after_cancel() -> TestResult {
    let fixture = ScanFixture::new()?;
    let proof = broad_preview(&fixture)?;
    let context = fixture.rig.f.context(true);
    let mut state = fixture.rig.f.state()?;
    let slot = context.identity.slot()?;
    let enrollment = state.clients.get_mut(&slot).ok_or("enrollment")?;
    enrollment.binding = digest(&(
        fixture.source.profile.as_str(),
        fixture.source.identity,
        context.record(),
    ))?;
    let sharing = enrollment.revision;
    let run = {
        let mut tickets = fixture.reviews.tickets.lock().map_err(|_| "tickets")?;
        let ticket = tickets
            .values_mut()
            .find(|row| row.proof == proof)
            .ok_or("ticket")?;
        ticket.phase = Phase::Running {
            started: Instant::now(),
        };
        Arc::clone(&ticket.run)
    };
    let deliver = || {
        let mut sent = false;
        let result = fixture.reviews.deliver_ticket(
            &fixture.source,
            &context,
            &state,
            (proof, sharing),
            (true, false),
            &mut || {
                sent = true;
                Ok(())
            },
        );
        assert_eq!(sent, matches!(result, Ok(Poll::Ready(()))));
        result
    };
    assert_eq!(deliver()?, Poll::Ready(()));
    run.cancel()?;
    assert!(deliver().is_err());
    Ok(())
}

#[test]
fn page_metering_identity_binds_run_page_and_source_evidence() -> TestResult {
    let fixture = ScanFixture::new()?;
    let context = fixture.rig.f.context(true);
    let mut proposals = vec![chat_sources::Proposal {
        text: EXCERPT.into(),
        evidence: ContentDigest::of(b"original source"),
        source: example_source(&context),
    }];
    let proof = ContentDigest::of(b"confirmed broad run");
    let first = page_call_id(proof, 0, &proposals)?;
    assert_eq!(first, page_call_id(proof, 0, &proposals)?);
    assert_ne!(first, page_call_id(proof, 1, &proposals)?);
    assert_ne!(
        first,
        page_call_id(ContentDigest::of(b"another run"), 0, &proposals)?
    );
    proposals[0].evidence = ContentDigest::of(b"changed source");
    assert_ne!(first, page_call_id(proof, 0, &proposals)?);
    Ok(())
}
