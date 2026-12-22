//! Faire Kind-Budgets: parallele Kinder kommen zusammen nie über das Budget
//! ihres Elternteils, und eine Wurzel setzt ein gemeinsames Limit je Auftrag.
//!
//! Die Läufe fahren den echten Pfad (`run_child_with_budget` gegen ein
//! Modell-Doppel mit Nutzungsangaben); wo es nur auf die Zulassung ankommt,
//! admittieren die Tests unter einer externen Wurzel.

use tokio::sync::Notify;

use super::*;

/// Was [`SpendModel`] nach seiner ersten Runde tut.
enum After {
    /// Gar keine zweite Runde: die erste schließt den Turn ab.
    Finish,
    /// Antwortet nie mehr.
    Hang,
    /// Scheitert.
    Fail,
    /// Wartet auf das Signal und arbeitet dann weiter.
    Wait(Notify),
}

/// Modell mit festem Verbrauch je Runde.
struct SpendModel {
    tokens: u64,
    after: After,
    calls: AtomicUsize,
}

impl SpendModel {
    fn new(tokens: u64, after: After) -> Arc<Self> {
        Arc::new(Self {
            tokens,
            after,
            calls: AtomicUsize::new(0),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ModelProvider for SpendModel {
    fn respond<'a>(&'a self, _request: ModelRequest) -> ModelFuture<'a> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        Box::pin(async move {
            if call > 1 {
                match &self.after {
                    After::Finish => {}
                    After::Hang => std::future::pending::<()>().await,
                    After::Fail => {
                        return Err(crate::model::ModelError::RequestFailed(
                            "provider unreachable".to_owned(),
                        ));
                    }
                    After::Wait(signal) if call == 2 => signal.notified().await,
                    After::Wait(_) => {}
                }
            }
            let tool_calls = if matches!(self.after, After::Finish) {
                Vec::new()
            } else {
                vec![ToolCall {
                    id: ToolCallId::new(),
                    name: ToolName::new("fs.read"),
                    arguments: serde_json::json!({ "path": format!("/src/f{call}.rs") }),
                }]
            };
            Ok(ModelResponse {
                message: Some(format!("Stand {call}")),
                tool_calls,
                usage: TokenUsage {
                    output_tokens: self.tokens,
                    ..TokenUsage::default()
                },
                ..Default::default()
            })
        })
    }
}

/// Registry-Factory mit einem Modell und je Rolle einer optionalen Agent-IR.
struct RoleRegistry {
    model: Arc<SpendModel>,
    irs: BTreeMap<String, ExecutableAgentIr>,
}

impl ChildRegistryFactory for RoleRegistry {
    fn build_registry(
        &self,
        _role: &str,
        _input: &SpawnInput,
        _suggestions: Option<&AgentSuggestions>,
    ) -> Result<ExtensionRegistry, AgentSpawnError> {
        Ok(ExtensionRegistryBuilder::default().build())
    }

    fn model_for(&self, _role: &str) -> Result<Arc<dyn ModelProvider>, AgentSpawnError> {
        Ok(self.model.clone())
    }

    fn executable_agent_ir(&self, role: &str) -> Option<&ExecutableAgentIr> {
        self.irs.get(role)
    }
}

fn tokens(max_tokens: u64) -> AgentBudget {
    AgentBudget {
        max_tokens: Some(max_tokens),
        ..AgentBudget::default()
    }
}

fn token_order(max_tokens: u64) -> RootOrderLimits {
    RootOrderLimits {
        max_tokens: Some(max_tokens),
        deadline: None,
    }
}

/// `count` lauffähige Kinder einer Wurzel, je mit Deckel `budget`.
fn root_children(
    model: &Arc<SpendModel>,
    count: usize,
    budget: AgentBudget,
) -> TestResult<(ManagedAgentSpawner, SessionId, Vec<SessionId>)> {
    let (spawner, children) = runnable_children(
        Arc::new(RoleRegistry {
            model: Arc::clone(model),
            irs: BTreeMap::new(),
        }),
        true,
        count,
        empty_registry,
    )?;
    for child in &children {
        set_declared_budget(&spawner, child, budget);
    }
    let root = spawner
        .child_record(&children[0])
        .ok_or(TestError::Missing("child record"))?
        .parent;
    Ok((spawner, root, children))
}

/// Spawner mit externer Wurzel; je Rolle ein optionales `[spawn.budget]`.
fn order_spawner(
    roles: &[(&str, Option<&str>)],
) -> TestResult<(ManagedAgentSpawner, SessionId, SandboxSpec)> {
    let (events, _receiver) = mpsc::unbounded_channel();
    let manager = Arc::new(Mutex::new(SessionManager::new(events)));
    let sandbox = test_sandbox(PermissionSet::from_policy([Permission::ReadWorkspace]))?;
    let mut irs = BTreeMap::new();
    for (role, budget) in roles {
        if let Some(budget) = budget {
            let ir = test_agent_ir(&format!("[spawn.budget]\n{budget}\n"))?;
            irs.insert((*role).to_owned(), ir);
        }
    }
    let factory: Arc<dyn ChildRegistryFactory> = Arc::new(RoleRegistry {
        model: SpendModel::new(0, After::Finish),
        irs,
    });
    let mut spawner = ManagedAgentSpawner::new(manager, ChildLimits::conservative());
    for (role, _) in roles {
        spawner = spawner.with_role(
            *role,
            AgentRole::Agent {
                name: (*role).to_owned(),
            },
            harw_agent_dsl::roles::AgentRoleId::Worker,
            Arc::clone(&factory),
        );
    }
    let root = SessionId::new();
    let spawner = spawner
        .with_external_root_parent(
            root.clone(),
            external_root_context(
                sandbox.clone(),
                harw_agent_dsl::roles::AgentRoleId::RootOrchestrator,
            ),
            None,
            SessionActivation::default(),
        )
        .map_err(ctx("trusted external root registers during construction"))?;
    Ok((spawner, root, sandbox))
}

fn tokens_left(spawner: &ManagedAgentSpawner, parent: &SessionId) -> Option<u64> {
    spawner
        .remaining_budget(parent)
        .and_then(|remaining| remaining.max_tokens)
}

fn token_cap(spawner: &ManagedAgentSpawner, child: &SessionId) -> Option<u64> {
    spawner
        .child_budget(child)
        .and_then(|budget| budget.max_tokens)
}

async fn wait_until(condition: impl Fn() -> bool) -> TestResult {
    for _ in 0..400 {
        if condition() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(TestError::Unexpected(
        "the expected state was not reached in time".to_owned(),
    ))
}

/// Treibt `run`, bis `condition` gilt; der Lauf darf vorher nicht enden.
async fn drive_until<T>(
    run: &mut (impl Future<Output = T> + Unpin),
    condition: impl Fn() -> bool,
) -> TestResult {
    tokio::select! {
        _ = run => Err(TestError::Unexpected("the run ended early".to_owned())),
        reached = wait_until(condition) => reached,
    }
}

// --- Reservierung und Anrechnung -------------------------------------------

#[test]
fn parallel_admissions_never_exceed_the_order_limit() -> TestResult {
    let (spawner, root, sandbox) = order_spawner(&[("worker", Some("max_tokens = 60000"))])?;
    spawner.begin_root_order(&root, token_order(100_000));

    let first = spawner
        .admit("worker", spawn_input(root.clone()), sandbox.clone(), None)
        .map_err(ctx("first child"))?;
    let second = spawner
        .admit("worker", spawn_input(root.clone()), sandbox.clone(), None)
        .map_err(ctx("second child"))?;
    assert_eq!(token_cap(&spawner, &first), Some(60_000));
    assert_eq!(token_cap(&spawner, &second), Some(40_000));
    assert_eq!(tokens_left(&spawner, &root), Some(0));

    let Err(error) = spawner.admit("worker", spawn_input(root), sandbox, None) else {
        return Err(TestError::Unexpected("nothing is left".to_owned()));
    };
    assert_eq!(
        error.message,
        "budget_exceeded: tokens (limit=100000, used=0, reserved=100000)"
    );
    Ok(())
}

#[tokio::test]
async fn a_running_parents_live_usage_and_its_children_reduce_the_remainder() -> TestResult {
    let model = SpendModel::new(30_000, After::Hang);
    let (spawner, _root, children) = root_children(&model, 2, tokens(100_000))?;
    let (parent, child) = (children[0].clone(), children[1].clone());
    edit_record(&spawner, &child, |record| {
        record.parent = parent.clone();
        record.budget = tokens(50_000);
    })?;
    let store = InMemoryStateStore::new();

    let mut run = Box::pin(spawner.run_child_with_budget(
        &parent,
        &store,
        None,
        TurnInput::user("work"),
        tokens(100_000),
    ));
    drive_until(&mut run, || model.calls() == 2).await?;
    assert_eq!(
        tokens_left(&spawner, &parent),
        Some(20_000),
        "100000 minus 30000 live minus 50000 reserved"
    );
    assert!(
        !spawner.narrow_child_budget(&parent, tokens(1)),
        "a running turn keeps its limits"
    );
    drop(run);
    assert_eq!(consumed_of(&spawner, &parent)?.tokens, 30_000);
    assert_eq!(tokens_left(&spawner, &parent), Some(20_000));
    Ok(())
}

#[tokio::test]
async fn completed_runs_release_their_reservation_and_are_charged_once() -> TestResult {
    let model = SpendModel::new(5_000, After::Finish);
    let (spawner, root, children) = root_children(&model, 1, tokens(40_000))?;
    let child = children[0].clone();
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();
    assert_eq!(tokens_left(&spawner, &root), Some(60_000));

    for spent in [5_000_u64, 10_000] {
        let result = spawner
            .run_child_with_budget(
                &child,
                &store,
                None,
                TurnInput::user("work"),
                tokens(40_000),
            )
            .await
            .map_err(ctx("child run completes"))?;
        assert_eq!(result.usage.tokens, 5_000);
        assert_eq!(consumed_of(&spawner, &child)?.tokens, spent);
        assert_eq!(spawner.root_order_tokens_used(&root), spent);
        assert_eq!(tokens_left(&spawner, &root), Some(100_000 - spent));
    }

    spawner.close_child(&child);
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));
    Ok(())
}

#[tokio::test]
async fn a_failed_run_is_charged_and_releases_its_reservation() -> TestResult {
    let model = SpendModel::new(10_000, After::Fail);
    let (spawner, root, children) = root_children(&model, 1, tokens(40_000))?;
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();

    let result = spawner
        .run_child_with_budget(
            &children[0],
            &store,
            None,
            TurnInput::user("work"),
            tokens(40_000),
        )
        .await;
    assert!(result.is_err(), "{result:?}");
    assert_eq!(consumed_of(&spawner, &children[0])?.tokens, 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));
    Ok(())
}

#[tokio::test]
async fn a_cancelled_run_is_charged_and_releases_its_reservation() -> TestResult {
    let model = SpendModel::new(10_000, After::Hang);
    let (spawner, root, children) = root_children(&model, 1, tokens(40_000))?;
    let child = children[0].clone();
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();

    let mut run = Box::pin(spawner.run_child_with_budget(
        &child,
        &store,
        None,
        TurnInput::user("work"),
        tokens(40_000),
    ));
    drive_until(&mut run, || model.calls() == 2).await?;
    assert_eq!(
        tokens_left(&spawner, &root),
        Some(60_000),
        "live usage lies inside the reservation"
    );
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);

    assert!(spawner.request_cancellation(&child));
    assert!(run.await.is_err());
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));
    Ok(())
}

#[tokio::test]
async fn a_dropped_run_is_charged_and_releases_its_reservation() -> TestResult {
    let model = SpendModel::new(10_000, After::Hang);
    let (spawner, root, children) = root_children(&model, 1, tokens(40_000))?;
    let child = children[0].clone();
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();

    let mut run = Box::pin(spawner.run_child_with_budget(
        &child,
        &store,
        None,
        TurnInput::user("work"),
        tokens(40_000),
    ));
    drive_until(&mut run, || model.calls() == 2).await?;
    drop(run);
    assert_eq!(consumed_of(&spawner, &child)?.tokens, 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));

    spawner.close_child(&child);
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));
    Ok(())
}

#[tokio::test]
async fn a_child_released_during_its_run_is_charged_once() -> TestResult {
    let model = SpendModel::new(10_000, After::Hang);
    let (spawner, root, children) = root_children(&model, 1, tokens(40_000))?;
    let child = children[0].clone();
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();

    let mut run = Box::pin(spawner.run_child_with_budget(
        &child,
        &store,
        None,
        TurnInput::user("work"),
        tokens(40_000),
    ));
    drive_until(&mut run, || model.calls() == 2).await?;
    spawner.close_child(&child);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));

    assert!(run.await.is_err());
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);
    assert_eq!(tokens_left(&spawner, &root), Some(90_000));
    Ok(())
}

#[test]
fn every_release_frees_the_reservation_and_a_pause_keeps_it() -> TestResult {
    let model = SpendModel::new(0, After::Finish);
    let (spawner, root, children) = root_children(&model, 4, tokens(20_000))?;
    spawner.begin_root_order(&root, token_order(100_000));
    assert_eq!(tokens_left(&spawner, &root), Some(20_000));

    spawner.close_child(&children[0]);
    assert_eq!(tokens_left(&spawner, &root), Some(40_000));
    spawner
        .release_child(&children[1])
        .map_err(ctx("release"))?;
    assert_eq!(tokens_left(&spawner, &root), Some(60_000));

    // Lease-Ablauf; ein noch offener Verbrauch geht dabei nicht verloren.
    let now = Timestamp::now();
    edit_record(&spawner, &children[2], |record| {
        record.lease_expires_at = now;
        record.consumed.tokens = 1_000;
    })?;
    assert_eq!(spawner.reap_expired(now).len(), 1);
    assert_eq!(tokens_left(&spawner, &root), Some(79_000));

    edit_record(&spawner, &children[3], |record| {
        record.status = ChildStatus::Paused;
    })?;
    assert_eq!(tokens_left(&spawner, &root), Some(79_000));
    assert!(spawner.request_cancellation(&children[3]));
    assert_eq!(tokens_left(&spawner, &root), Some(99_000));
    Ok(())
}

#[tokio::test]
async fn a_second_run_gets_only_what_the_order_still_has() -> TestResult {
    let model = SpendModel::new(5_000, After::Finish);
    let (spawner, root, children) = root_children(&model, 2, tokens(40_000))?;
    let (child, sibling) = (children[0].clone(), children[1].clone());
    set_declared_budget(&spawner, &sibling, tokens(93_000));
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();
    let run = || {
        spawner.run_child_with_budget(
            &child,
            &store,
            None,
            TurnInput::user("work"),
            tokens(40_000),
        )
    };
    run().await.map_err(ctx("first run"))?;

    // Beendet reserviert das Kind nichts mehr; dem Auftrag bleiben 2000.
    let Err(error) = run().await else {
        return Err(TestError::Unexpected(
            "a second run must not exceed the order".to_owned(),
        ));
    };
    assert!(
        error
            .message()
            .starts_with("budget_exceeded: tokens (limit=100000, used=5000, reserved=93000)"),
        "{}",
        error.message()
    );
    assert_eq!(model.calls(), 1);
    assert_eq!(consumed_of(&spawner, &child)?.tokens, 5_000);

    assert!(spawner.narrow_child_budget(&sibling, tokens(60_000)));
    run().await.map_err(ctx("second run fits again"))?;
    assert_eq!(consumed_of(&spawner, &child)?.tokens, 10_000);
    Ok(())
}

// --- Aufteilung -------------------------------------------------------------

#[test]
fn the_split_is_full_when_it_fits_and_weighted_otherwise() {
    assert_eq!(split_dimension(100, &[Some(60), Some(30)]), [60, 30]);
    assert_eq!(split_dimension(60, &[Some(60), Some(30)]), [40, 20]);
    assert_eq!(split_dimension(50, &[Some(100)]), [50]);
    assert_eq!(split_dimension(0, &[Some(5), None]), [0, 0]);
    assert_eq!(split_dimension(100, &[None]), [50]);
    assert_eq!(split_dimension(10_000, &[None, None]), [3_333, 3_333]);
    assert_eq!(
        split_dimension(u64::MAX, &[Some(u64::MAX), Some(u64::MAX)]),
        [u64::MAX / 2, u64::MAX / 2]
    );
    assert!(split_dimension(10, &[]).is_empty());
}

#[test]
fn a_wave_gets_its_role_budgets_or_weighted_shares() -> TestResult {
    let (spawner, root, sandbox) = order_spawner(&[
        ("large", Some("max_tokens = 90000")),
        ("small", Some("max_tokens = 30000")),
    ])?;
    let roles = ["large", "small"];
    let full = vec![tokens(90_000), tokens(30_000)];
    assert_eq!(spawner.split_remaining_budget(&root, &roles), full);
    spawner.begin_root_order(&root, token_order(200_000));
    assert_eq!(spawner.split_remaining_budget(&root, &roles), full);

    spawner.begin_root_order(&root, token_order(60_000));
    let shares = spawner.split_remaining_budget(&root, &roles);
    assert_eq!(shares, vec![tokens(45_000), tokens(15_000)]);
    spawner
        .verify_budget_split(&root, &roles, &shares)
        .map_err(ctx("both shares suffice"))?;
    for (role, share) in roles.iter().zip(&shares) {
        let child = spawner
            .admit(role, spawn_input(root.clone()), sandbox.clone(), None)
            .map_err(ctx("wave child"))?;
        assert!(spawner.narrow_child_budget(&child, *share));
        assert_eq!(spawner.child_budget(&child), Some(*share));
    }
    assert_eq!(tokens_left(&spawner, &root), Some(0));
    Ok(())
}

#[test]
fn roles_without_a_limit_reach_their_share_in_every_admission() -> TestResult {
    let (spawner, root, sandbox) = order_spawner(&[("open", None)])?;
    spawner.begin_root_order(&root, token_order(40_000));
    let roles = ["open"; 3];
    let shares = spawner.split_remaining_budget(&root, &roles);
    assert_eq!(shares, vec![tokens(10_000); 3]);
    for share in &shares {
        let child = spawner
            .admit("open", spawn_input(root.clone()), sandbox.clone(), None)
            .map_err(ctx("wave child"))?;
        assert!(spawner.narrow_child_budget(&child, *share));
        assert_eq!(token_cap(&spawner, &child), Some(10_000));
    }
    Ok(())
}

#[test]
fn a_wave_that_is_too_small_is_refused_as_a_whole_with_numbers() -> TestResult {
    let (spawner, root, sandbox) =
        order_spawner(&[("open", None), ("tiny", Some("max_tokens = 1000"))])?;
    spawner.begin_root_order(&root, token_order(11_000));
    spawner
        .admit("tiny", spawn_input(root.clone()), sandbox, None)
        .map_err(ctx("a role below 4000 tokens starts with its own limit"))?;

    let roles = ["open"; 3];
    let shares = spawner.split_remaining_budget(&root, &roles);
    let Err(error) = spawner.verify_budget_split(&root, &roles, &shares) else {
        return Err(TestError::Unexpected("the shares are too small".to_owned()));
    };
    assert_eq!(
        error.message,
        "budget_exceeded: tokens (limit=11000, used=0, reserved=1000): too little is left for 3 \
         new agent(s), each needs at least 4000 tokens. Nothing was started; 1 of them would fit."
    );
    assert_eq!(spawner.active_children_for(&root), 1);

    let Err(error) = spawner.verify_budget_split(&root, &roles, &shares[..2]) else {
        return Err(TestError::Unexpected("the lengths differ".to_owned()));
    };
    assert!(error.message.contains("2 of 3"), "{}", error.message);
    Ok(())
}

#[test]
fn a_poisoned_registry_leaves_nothing_to_split() -> TestResult {
    let (spawner, root, _sandbox) = order_spawner(&[("open", None)])?;
    let poisoned = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let _guard = spawner.active.lock();
                std::panic::resume_unwind(Box::new("poison the registry"));
            })
            .join()
            .is_err()
    });
    assert!(poisoned);
    let shares = spawner.split_remaining_budget(&root, &["open"]);
    assert_eq!(shares.len(), 1);
    assert_eq!(shares[0].max_tokens, Some(0));
    assert_eq!(shares[0].max_tool_calls, Some(0));
    assert!(
        spawner
            .verify_budget_split(&root, &["open"], &shares)
            .is_err()
    );
    Ok(())
}

// --- Admission --------------------------------------------------------------

#[test]
fn two_spawns_of_a_role_without_a_limit_both_start() -> TestResult {
    let (spawner, root, sandbox) = order_spawner(&[("open", None)])?;
    spawner.begin_root_order(&root, token_order(20_000));
    let mut caps = Vec::new();
    for _ in 0..2 {
        let child = spawner
            .admit("open", spawn_input(root.clone()), sandbox.clone(), None)
            .map_err(ctx("open child"))?;
        caps.push(token_cap(&spawner, &child));
    }
    assert_eq!(caps, [Some(10_000), Some(5_000)]);

    let Err(error) = spawner.admit("open", spawn_input(root), sandbox, None) else {
        return Err(TestError::Unexpected("2500 tokens are too few".to_owned()));
    };
    assert_eq!(
        error.message,
        "budget_exceeded: tokens (limit=20000, used=0, reserved=15000): too little is left, a \
         new agent needs at least 4000 tokens. Nothing was started."
    );
    Ok(())
}

#[test]
fn tool_calls_are_reserved_and_shared_like_tokens() -> TestResult {
    let calls = |max_tool_calls: u32| AgentBudget {
        max_tool_calls: Some(max_tool_calls),
        ..AgentBudget::default()
    };
    let model = SpendModel::new(0, After::Finish);
    let (spawner, _root, children) = root_children(&model, 2, calls(5))?;
    let (parent, child) = (children[0].clone(), children[1].clone());
    set_declared_budget(&spawner, &parent, calls(10));
    let cap = |own: AgentBudget| {
        let active = spawner
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        spawner
            .cap_admitted_budget(&active, &parent, own)
            .map(|budget| budget.max_tool_calls)
            .map_err(|error| TestError::Unexpected(error.message))
    };
    assert_eq!(cap(AgentBudget::default())?, Some(5));
    edit_record(&spawner, &child, |record| record.parent = parent.clone())?;
    assert_eq!(
        cap(AgentBudget::default())?,
        Some(3),
        "half of 5, rounded up"
    );
    assert_eq!(cap(calls(9))?, Some(5));
    Ok(())
}

#[test]
fn a_role_that_declares_less_than_the_minimum_still_starts() -> TestResult {
    let (spawner, root, sandbox) = order_spawner(&[("tiny", Some("max_tokens = 1000"))])?;
    spawner.begin_root_order(&root, token_order(1_500));
    let shares = spawner.split_remaining_budget(&root, &["tiny"]);
    assert_eq!(shares, vec![tokens(1_000)]);
    spawner
        .verify_budget_split(&root, &["tiny"], &shares)
        .map_err(ctx("the role's own limit is enough"))?;
    let child = spawner
        .admit("tiny", spawn_input(root), sandbox, None)
        .map_err(ctx("tiny child"))?;
    assert_eq!(token_cap(&spawner, &child), Some(1_000));
    Ok(())
}

#[test]
fn narrowing_never_widens_and_is_refused_while_running() -> TestResult {
    let model = SpendModel::new(0, After::Finish);
    let (spawner, _root, children) = root_children(&model, 1, tokens(10_000))?;
    let child = children[0].clone();
    assert!(spawner.narrow_child_budget(&child, tokens(20_000)));
    assert_eq!(token_cap(&spawner, &child), Some(10_000));
    assert!(spawner.narrow_child_budget(&child, AgentBudget::default()));
    assert_eq!(token_cap(&spawner, &child), Some(10_000));
    assert!(spawner.narrow_child_budget(&child, tokens(5_000)));
    assert_eq!(token_cap(&spawner, &child), Some(5_000));

    edit_record(&spawner, &child, |record| {
        record.status = ChildStatus::Running;
    })?;
    assert!(!spawner.narrow_child_budget(&child, tokens(1)));
    assert_eq!(token_cap(&spawner, &child), Some(5_000));
    assert!(!spawner.narrow_child_budget(&SessionId::new(), tokens(1)));
    Ok(())
}

// --- Auftrag der Wurzel -----------------------------------------------------

#[tokio::test]
async fn the_order_limit_spans_waves_and_resets_with_the_next_order() -> TestResult {
    let model = SpendModel::new(5_000, After::Finish);
    let (spawner, root, children) = root_children(&model, 3, tokens(20_000))?;
    // Das letzte Kind bleibt über beide Aufträge hinweg offen.
    set_declared_budget(&spawner, &children[2], tokens(40_000));
    assert_eq!(
        spawner.root_order_tokens_used(&root),
        0,
        "no order, no count"
    );
    spawner.begin_root_order(&root, token_order(100_000));
    let store = InMemoryStateStore::new();
    for (child, left) in children.iter().zip([35_000_u64, 50_000]) {
        spawner
            .run_child_with_declared_budget(child, &store, None, TurnInput::user("work"))
            .await
            .map_err(ctx("wave child"))?;
        assert_eq!(tokens_left(&spawner, &root), Some(left));
    }
    assert_eq!(spawner.root_order_tokens_used(&root), 10_000);

    spawner.begin_root_order(&root, token_order(100_000));
    assert_eq!(spawner.root_order_tokens_used(&root), 0);
    assert_eq!(
        tokens_left(&spawner, &root),
        Some(60_000),
        "the open child keeps its reservation"
    );

    spawner.begin_root_order(&root, RootOrderLimits::default());
    assert_eq!(spawner.remaining_budget(&root), None);
    assert_eq!(
        spawner.split_remaining_budget(&root, &["worker"]),
        vec![AgentBudget::default()]
    );
    Ok(())
}

#[test]
fn a_root_deadline_caps_waves_but_not_a_plain_admission() -> TestResult {
    for (left_secs, cap_ms) in [(600, 540_000), (120, 60_000), (60, 30_000), (0, 0)] {
        assert_eq!(
            wall_cap_before_deadline_ms(Duration::from_secs(left_secs)),
            cap_ms,
            "{left_secs} s"
        );
    }

    let (spawner, root, sandbox) =
        order_spawner(&[("open", None), ("short", Some("max_wall_secs = 30"))])?;
    let roles = ["open", "short"];
    spawner.begin_root_order(
        &root,
        RootOrderLimits {
            max_tokens: None,
            deadline: Some(Instant::now() + Duration::from_secs(600)),
        },
    );
    let shares = spawner.split_remaining_budget(&root, &roles);
    assert!(
        shares[0]
            .max_wall_time_ms
            .is_some_and(|cap| (400_000..=540_000).contains(&cap)),
        "{shares:?}"
    );
    assert_eq!(shares[0].max_tokens, None, "a deadline is no token limit");
    assert_eq!(shares[1].max_wall_time_ms, Some(30_000));
    let child = spawner
        .admit("open", spawn_input(root.clone()), sandbox, None)
        .map_err(ctx("background child"))?;
    assert_eq!(spawner.child_budget(&child), Some(AgentBudget::default()));

    spawner.begin_root_order(
        &root,
        RootOrderLimits {
            max_tokens: None,
            deadline: Some(Instant::now()),
        },
    );
    let shares = spawner.split_remaining_budget(&root, &roles);
    let Err(error) = spawner.verify_budget_split(&root, &roles, &shares) else {
        return Err(TestError::Unexpected("the deadline has passed".to_owned()));
    };
    assert_eq!(
        error.message,
        "budget_exceeded: wall_time: no time is left before the turn's deadline. Nothing was \
         started."
    );
    Ok(())
}

// --- Orchestrator: Verbrauch seiner Kinder ---------------------------------

fn charge_leaf(spawner: &ManagedAgentSpawner, leaf: &SessionId, tokens: u64) {
    spawner.charge_run_usage(
        leaf,
        ChildUsage {
            tokens,
            ..ChildUsage::default()
        },
    );
}

#[tokio::test]
async fn an_orchestrator_stops_when_its_children_used_the_rest() -> TestResult {
    let model = SpendModel::new(1_000, After::Wait(Notify::new()));
    let (spawner, _root, children) = root_children(&model, 2, tokens(100_000))?;
    let spawner = spawner.with_budget_handoff(crate::child_handoff::BudgetHandoffMode::LastAnswer);
    let (parent, leaf) = (children[0].clone(), children[1].clone());
    edit_record(&spawner, &leaf, |record| record.parent = parent.clone())?;
    let store = InMemoryStateStore::new();

    let run = spawner.run_child_with_budget(
        &parent,
        &store,
        None,
        TurnInput::user("orchestrate"),
        tokens(100_000),
    );
    let delegate = async {
        wait_until(|| model.calls() == 2).await?;
        charge_leaf(&spawner, &leaf, 98_000);
        if let After::Wait(signal) = &model.after {
            signal.notify_one();
        }
        Ok::<(), TestError>(())
    };
    let (result, delegated) = tokio::join!(run, delegate);
    delegated?;
    let result = result.map_err(ctx("a budget end is a partial result"))?;

    assert!(result.budget_exhausted, "{:?}", result.outcome);
    assert_eq!(model.calls(), 2, "no further model call");
    assert_eq!(result.usage.tokens, 2_000, "own usage only");
    assert_eq!(consumed_of(&spawner, &parent)?.tokens, 100_000);
    Ok(())
}

#[tokio::test]
async fn a_second_orchestrator_run_starts_with_its_childrens_usage() -> TestResult {
    let model = SpendModel::new(5_000, After::Finish);
    let (spawner, _root, children) = root_children(&model, 2, tokens(100_000))?;
    let spawner = spawner.with_budget_handoff(crate::child_handoff::BudgetHandoffMode::LastAnswer);
    let (parent, leaf) = (children[0].clone(), children[1].clone());
    edit_record(&spawner, &leaf, |record| record.parent = parent.clone())?;
    let store = InMemoryStateStore::new();
    let run = || {
        spawner.run_child_with_declared_budget(
            &parent,
            &store,
            None,
            TurnInput::user("orchestrate"),
        )
    };
    let first = run().await.map_err(ctx("first run"))?;
    assert!(!first.budget_exhausted);

    charge_leaf(&spawner, &leaf, 95_000);
    let second = run()
        .await
        .map_err(ctx("a budget end is a partial result"))?;
    assert!(second.budget_exhausted, "{:?}", second.outcome);
    assert_eq!(model.calls(), 1, "no model call without a remainder");
    assert_eq!(second.usage.tokens, 0);
    assert_eq!(consumed_of(&spawner, &parent)?.tokens, 100_000);
    Ok(())
}
