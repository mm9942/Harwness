//! Same tenant, device, model, UIA identifier, session, fact and turn.
//! Change only the account in the binding and watch the actual fact reads.

use super::*;

const ACCOUNT_MARKER: &str = "AC08-USER-D72B";
const CANARIES: [&str; 4] = [MARKERS[0], MARKERS[1], MARKERS[2], ACCOUNT_MARKER];

fn assert_disclosed(text: &str, expected: Option<&str>) {
    for marker in CANARIES {
        assert_eq!(text.contains(marker), expected == Some(marker));
    }
}

#[test]
fn same_tenant_accounts_cannot_exchange_named_recall_or_prepared_disclosure() -> TestResult {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let timeout = Duration::from_secs(30);
    let model = serve_model(&runtime, "fixture-model", QUESTION, "none", timeout)
        .map_err(|error| error.to_string())?;
    let (sink, requests) = mpsc::sync_channel(4);
    model
        .probe
        .after_work
        .set(Box::new(move |request| {
            let messages = request["messages"].to_string();
            let reply = CANARIES
                .into_iter()
                .find(|marker| messages.contains(*marker))
                .unwrap_or("none");
            sink.try_send(request).map_err(|_| "unexpected dispatch")?;
            Ok(reply)
        }))
        .map_err(|_| "duplicate model responder")?;

    let root = tempfile::tempdir()?;
    let base = root.path().canonicalize()?;
    let home = base.join("home");
    let profile = home.join("profiles/default");
    profile_at(&profile, model.endpoint)?;
    let policy = ProcessorRoutePolicy::new(&home, &profile)?;
    let [a, sibling, tenant] = fixtures(&home, &profile, &policy)?;

    let other_home = base.join("second-home");
    let other_profile = other_home.join("profiles/default");
    profile_at(&other_profile, model.endpoint)?;
    let other_policy = ProcessorRoutePolicy::new(&other_home, &other_profile)?;
    let account = seed_scoped(
        &other_profile.join(STATE_DIR_NAME).join("remote"),
        "second-owner",
        a.record.instance.instance_id.as_str(),
        &format!("My compass is marked {ACCOUNT_MARKER}."),
        a.expires_at,
        Policy {
            tenant: a.member.tenant.as_str(),
            definition: a.record.definition.clone(),
            session: a.record.canonical_session.clone(),
            route: &a.route,
        },
    )?;
    let mut expected = a.binding();
    expected.instance.key.scope.user_id = account.member.user_id.clone();
    assert!(a.member.user_id != account.member.user_id && expected == account.binding());
    let first = PersonalFactNamespace::from_instance(&a.record.instance);
    let second = PersonalFactNamespace::from_instance(&account.record.instance);
    assert!(first.owner != second.owner && first.space != second.space);

    let all = [&a, &sibling, &tenant, &account];
    for (target, marker) in all.into_iter().zip(CANARIES) {
        let data = observed(all, Some(target), || target.query(target, QUESTION))?
            .ok_or("missing approved control")?;
        assert_disclosed(&data, Some(marker));
    }

    let _entered = runtime.enter();
    let composer = |target: &Fixture, profile: &ProcessorRoutePolicy| {
        build_personal_uia_composer(
            &target.binding().instance,
            &target.record,
            profile.spec().clone(),
            ModelSource::Configured,
            None,
        )
    };
    let mut primary = composer(&a, &policy)?;
    let mut other = composer(&account, &other_policy)?;
    assert!(primary.recall_processor_route() == Some(a.route.as_str()));
    assert!(other.recall_processor_route() == primary.recall_processor_route());
    let purpose = PersonalTurnPurpose::Converse;
    let head = Cursor::start(1);
    let id = ItemId::new();
    let message = || PersonalTurnMessage {
        id: id.clone(),
        text: QUESTION.to_owned(),
    };
    let selected = selection(QUESTION)?.fact.ok_or("missing fact selector")?;
    assert_eq!(selected, FACT);

    // Keep A's store but present the other account's valid grant. Denial
    // must precede even a read of A that would later fail the digest check.
    let mut swapped = a.recall_input(selected)?;
    swapped.authority = account.recall_input(selected)?.authority;
    let error = observed(all, None, || {
        runtime
            .block_on(primary.prepare_recall(head, purpose, &message(), swapped))
            .err()
            .ok_or_else(|| "wrong account disclosure accepted".into())
    })?;
    assert!(matches!(&error, harw_core::CoreError::TurnRejected(_)));
    assert_disclosed(&format!("{error:?}"), None);

    // A prepared projection is still private to the original binding even
    // when the entire turn, including its message id and head, is identical.
    let prepared = observed(all, Some(&account), || {
        let input = account.recall_input(selected)?;
        Ok(runtime.block_on(other.prepare_recall(head, purpose, &message(), input))?)
    })?;
    let transcript = InMemoryStateStore::new();
    let binding = a.binding();
    let lease = LocalLease(&transcript, &binding);
    let error = observed(all, None, || {
        runtime
            .block_on(Box::pin(primary.compose_with_recall(
                &lease,
                head,
                purpose,
                message(),
                CancelToken::new(),
                prepared,
            )))
            .err()
            .ok_or_else(|| "cross-account prepared recall accepted".into())
    })?;
    assert!(matches!(&error, harw_core::CoreError::TurnRejected(_)));
    assert_disclosed(&format!("{error:?}"), None);
    assert_eq!(model.probe.requests.load(Ordering::SeqCst), 0);
    let denied_history = runtime.block_on(transcript.load_history(&binding.canonical_session))?;
    assert!(denied_history.items().is_empty());

    // Each account can make the same approved request with its own grant.
    for (target, mut active, marker) in
        [(&a, primary, MARKERS[0]), (&account, other, ACCOUNT_MARKER)]
    {
        let binding = target.binding();
        let transcript = InMemoryStateStore::new();
        let lease = LocalLease(&transcript, &binding);
        observed(all, Some(target), || {
            let input = target.recall_input(selected)?;
            assert!(input.store.path_for(selected)? == target.file);
            let run = async {
                let turn = message();
                let prepared = active.prepare_recall(head, purpose, &turn, input).await?;
                let outcome = active
                    .compose_with_recall(&lease, head, purpose, turn, CancelToken::new(), prepared)
                    .await?;
                assert!(matches!(outcome, TurnOutcome::Completed));
                let history = transcript.load_history(&binding.canonical_session).await?;
                let reply = history.items().last().ok_or("missing authorized reply")?;
                assert!(matches!(reply, TurnItem::AssistantMessage(_)));
                assert_disclosed(&serde_json::to_string(reply)?, Some(marker));
                assert_disclosed(&serde_json::to_string(history.items())?, Some(marker));
                Ok(())
            };
            runtime.block_on(tokio::time::timeout(timeout, Box::pin(run)))?
        })?;
        let request = requests.try_recv()?;
        let messages = request["messages"].to_string();
        assert!(messages.contains(QUESTION));
        assert!(messages.contains(&format!("My compass is marked {marker}.")));
        assert_disclosed(&request.to_string(), Some(marker));
    }
    assert_eq!(model.probe.requests.load(Ordering::SeqCst), 2);
    assert!(matches!(
        requests.try_recv(),
        Err(mpsc::TryRecvError::Empty)
    ));
    Ok(())
}
