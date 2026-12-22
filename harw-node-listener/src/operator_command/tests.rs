use std::num::NonZeroU64;
use std::sync::atomic::AtomicUsize;

use harw_protocol::fleet_process::{
    PreparedProcess, ProcessEffect, ProcessFuture, ProcessOffer, ProcessPlacement,
};
use harw_protocol::fleet_turn::FleetWorkerPeer;
use harw_protocol::operator_command::{CommandState, ExpressionSpec, OutputBlock};
use harw_types::{DeviceId, NodeId, TenantId};
use tokio::io::DuplexStream;
use tokio_tungstenite::tungstenite::protocol::Role;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;
const PROFILE: &str = "fleet-printf";
const TEXT: &str = "harw-fleet-fixture";
const REQUEST: &str = "0000000000000000000000000000c101";

#[test]
fn receipt_replay_and_unknown_outcome_do_not_report_new_admission() {
    let mut replay = Ok(OperatorCommandSubmission {
        status: harw_protocol::operator_command::CommandStatus {
            receipt: Receipt {
                request_id: REQUEST.into(),
                digest: [1; 32],
            },
            profile: PROFILE.into(),
            cwd: "/private".into(),
            state: CommandState::OutcomeUnknown,
            exit_code: None,
            signal: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_truncated: false,
            stderr_truncated: false,
        },
        run: None,
    });
    assert_eq!(command_event(&replay), ApplicationEvent::CommandReceiptOnly);
    // Even a current operator identity cannot turn a status receipt into
    // evidence of another command admission.
    for state in [
        CommandState::Running,
        CommandState::Refused,
        CommandState::Revoked,
    ] {
        if let Ok(receipt) = &mut replay {
            receipt.status.state = state;
        }
        assert_eq!(command_event(&replay), ApplicationEvent::CommandReceiptOnly);
    }
    assert_eq!(
        command_event(&Err(Refusal::Denied)),
        ApplicationEvent::CommandRefused
    );
    assert_eq!(
        command_event(&Err(Refusal::Unavailable)),
        ApplicationEvent::CommandUnavailable,
    );
}

struct FixtureGate(Arc<AtomicUsize>);
struct FixtureTicket(ProcessOffer, ProcessCurrent, Arc<AtomicUsize>);
struct FixturePermit(ProcessCurrent);

impl ProcessEffect for FixturePermit {
    fn current(&self) -> bool {
        (self.0)()
    }
    fn release_checks(&self) -> harw_protocol::fleet_process::ProcessRelease {
        harw_protocol::fleet_process::ProcessRelease {
            preflight: Arc::new(|| true),
            local: Arc::new(|| true),
            deadline: std::time::Instant::now() + Duration::from_secs(60),
        }
    }
}

impl PreparedProcess for FixtureTicket {
    fn offer(&self) -> &ProcessOffer {
        &self.0
    }
    fn current(&self) -> bool {
        (self.1)()
    }
    fn admit(&self) -> ProcessFuture<'_, ProcessAdmission> {
        Box::pin(async move {
            if !(self.1)() {
                return Err(Refusal::Denied);
            }
            Ok(if self.2.fetch_add(1, Ordering::AcqRel) == 0 {
                ProcessAdmission::Fresh(Box::new(FixturePermit(self.1.clone())))
            } else {
                ProcessAdmission::Existing
            })
        })
    }
}

impl ProcessAuthorizer for FixtureGate {
    fn offer(
        &self,
        origin: C1Origin,
        profile: ProfileInfo,
        receipt: Receipt,
        current: ProcessCurrent,
        _: ProcessCurrent,
    ) -> ProcessFuture<'_, Box<dyn PreparedProcess>> {
        Box::pin(async move {
            if !current()
                || origin.tenant.as_str() != "fleet-tenant"
                || origin.device.as_str() != "fleet-device"
                || origin.node.as_str() != "fleet-device-node"
                || origin.fingerprint != [82; 32]
            {
                return Err(Refusal::Denied);
            }
            let profile_fingerprint = profile.fingerprint()?;
            let offer = ProcessOffer {
                nonce: [91; 32],
                placement: ProcessPlacement {
                    fleet: "fixture".into(),
                    tenant: origin.tenant.as_str().into(),
                    worker: FleetWorkerPeer {
                        node: "fleet-worker-fixture".into(),
                        fingerprint: [93; 32],
                        onion: "control.onion:443".into(),
                    },
                    worker_epoch: NonZeroU64::MIN,
                    owner_epoch: NonZeroU64::MIN,
                    owner_instance: "fixture-instance".into(),
                    owner_onion: "session.onion:443".into(),
                    profile: profile.id,
                    account: profile.account,
                    profile_fingerprint,
                    receipt,
                },
            };
            Ok(Box::new(FixtureTicket(offer, current, self.0.clone())) as Box<dyn PreparedProcess>)
        })
    }
}

async fn request(socket: &mut WebSocketStream<DuplexStream>, frame: Client) -> TestResult {
    socket
        .send(Message::Text(serde_json::to_string(&frame)?.into()))
        .await?;
    Ok(())
}

async fn message(socket: &mut WebSocketStream<DuplexStream>) -> TestResult<Message> {
    Ok(timeout(Duration::from_secs(45), socket.next())
        .await?
        .ok_or("closed fixture socket")??)
}

async fn control(socket: &mut WebSocketStream<DuplexStream>) -> TestResult<Server> {
    let Message::Text(text) = message(socket).await? else {
        return Err("expected command control".into());
    };
    decode(text.as_bytes()).map_err(|error| format!("invalid command control: {error:?}").into())
}

async fn prepare(
    socket: &mut WebSocketStream<DuplexStream>,
    exact: &ProfileInfo,
) -> TestResult<ProcessOffer> {
    request(socket, Client::Hello).await?;
    let Server::Ready { profiles } = control(socket).await? else {
        return Err("actual C1 launcher is not ready".into());
    };
    assert!(profiles.contains(exact));
    request(
        socket,
        Client::FleetPrepareV1 {
            profile: PROFILE.into(),
            request_id: REQUEST.into(),
        },
    )
    .await?;
    let Server::FleetOfferV1 { offer } = control(socket).await? else {
        return Err("expected fixed fleet offer".into());
    };
    Ok(offer)
}

// Test-only inlet and fleet authorization; the C1 root-owned config, grant,
// UID-pinned local channel, traced exec, cgroup and receipt are real.
#[tokio::test]
#[ignore = "requires two disposable nonroot C1 accounts and a delegated fixed launcher"]
async fn fleet_commit_executes_the_actual_fixed_c1_owner() -> TestResult {
    let path =
        std::env::var_os("HARW_C1_FLEET_FIXTURE_CONFIG").ok_or("fixture config is required")?;
    let service = OperatorCommandService::from_file(std::path::Path::new(&path))?;
    let tenant = TenantId::try_from_str("fleet-tenant")?;
    let peer = NodeId::try_from_str("fleet-device-node")?;
    let device = DeviceId::try_from_str("fleet-device")?;
    let worker = NodeId::try_from_str("fleet-worker-fixture")?;
    assert_eq!(service.node(), &worker);
    let exact = ProfileInfo {
        id: PROFILE.into(),
        account: "fleet-executor".into(),
        cwd: "fixture-cwd".into(),
        argv: vec!["/usr/bin/printf".into(), TEXT.into()],
    };
    let origin = || C1Origin {
        tenant: tenant.clone(),
        device: device.clone(),
        node: peer.clone(),
        fingerprint: [82; 32],
    };
    let enrolled = || OperatorCommandIdentity {
        tenant: tenant.clone(),
        device: device.clone(),
        peer_node: peer.clone(),
        key_fingerprint: [82; 32],
        node: worker.clone(),
    };
    let accepted = Arc::new(AtomicUsize::new(0));
    let gate: Arc<dyn ProcessAuthorizer> = Arc::new(FixtureGate(accepted.clone()));
    let lookup = service
        .admit(enrolled(), Arc::new(|| true))
        .map_err(|error| format!("fixture lookup admission: {error:?}"))?;

    // This fixture has no expression catalog. Every hello gets the plain list,
    // and an expression is refused whether or not the hello asked for one.
    let spec = ExpressionSpec {
        node: worker.clone(),
        profile: PROFILE.into(),
        cwd: exact.cwd.clone(),
        profile_fingerprint: [1; 32],
        expression: "id".into(),
    };
    let receipt = Receipt {
        request_id: REQUEST.into(),
        digest: spec
            .digest()
            .map_err(|error| format!("fixture expression: {error:?}"))?,
    };
    for hello in [Hello::default(), Hello::with_shell_expressions()] {
        let access = service
            .admit(enrolled(), Arc::new(|| true))
            .map_err(|error| format!("fixture command admission: {error:?}"))?
            .with_shell_expressions();
        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (_live, closed) = watch::channel(false);
        let task = tokio::spawn(serve(
            server,
            access,
            closed,
            Arc::new(|| true),
            None,
            false,
            ApplicationAudit::default(),
        ));
        client
            .send(Message::Text(serde_json::to_string(&hello)?.into()))
            .await?;
        assert!(matches!(
            control(&mut client).await?,
            Server::Ready { profiles } if profiles.contains(&exact)
        ));
        request(
            &mut client,
            Client::SubmitExpressionV1 {
                spec: spec.clone(),
                receipt: receipt.clone(),
            },
        )
        .await?;
        assert!(matches!(
            control(&mut client).await?,
            Server::Error {
                code: Refusal::Denied
            }
        ));
        assert_eq!(lookup.status(&receipt), Err(Refusal::NotFound));
        timeout(Duration::from_secs(2), task).await??;
    }

    for (phase, correct) in [false, true, true].into_iter().enumerate() {
        let scope = FleetIngress {
            authorizer: gate.clone(),
            origin: origin(),
            current: Arc::new(|| true),
            target: worker.clone(),
        };
        let access = service
            .admit(enrolled(), Arc::new(|| true))
            .map_err(|error| format!("fixture command admission: {error:?}"))?;
        let (client, server) = tokio::io::duplex(64 * 1024);
        let mut client = WebSocketStream::from_raw_socket(client, Role::Client, None).await;
        let server = WebSocketStream::from_raw_socket(server, Role::Server, None).await;
        let (_live, closed) = watch::channel(false);
        let task = tokio::spawn(serve(
            server,
            access,
            closed,
            Arc::new(|| true),
            Some(scope),
            false,
            ApplicationAudit::default(),
        ));
        let offer = prepare(&mut client, &exact).await?;
        let receipt = offer.placement.receipt;
        assert_eq!(receipt.request_id, REQUEST);
        request(
            &mut client,
            Client::FleetCommitV1 {
                nonce: if correct { offer.nonce } else { [1; 32] },
            },
        )
        .await?;
        let initial = control(&mut client).await?;
        if !correct {
            assert!(matches!(
                initial,
                Server::Error {
                    code: Refusal::Invalid
                }
            ));
            assert_eq!(lookup.status(&receipt), Err(Refusal::NotFound));
            assert_eq!(accepted.load(Ordering::Acquire), 0);
        } else {
            let Server::Submitted { status, streaming } = initial else {
                return Err(format!("actual C1 submission: {initial:?}").into());
            };
            assert_eq!(status.receipt, receipt);
            assert_eq!(
                streaming,
                phase == 1,
                "only the first authorized attempt launches"
            );
            if streaming {
                let mut stdout = Vec::new();
                let finished = loop {
                    match message(&mut client).await? {
                        Message::Binary(bytes) => {
                            let output = OutputBlock::decode(&bytes)
                                .map_err(|error| format!("actual C1 output: {error:?}"))?;
                            assert_eq!(
                                output.channel,
                                harw_protocol::operator_command::Channel::Stdout
                            );
                            stdout.extend(output.bytes);
                        }
                        Message::Text(text) => match decode(text.as_bytes()) {
                            Ok(Server::Finished { status }) => break status,
                            other => {
                                return Err(
                                    format!("unexpected command completion: {other:?}").into()
                                );
                            }
                        },
                        other => return Err(format!("unexpected command frame: {other:?}").into()),
                    }
                };
                assert_eq!(stdout, TEXT.as_bytes());
                assert_eq!(finished.exit_code, Some(0));
                assert_eq!(finished.state, CommandState::Exited);
            } else {
                assert_eq!(status.state, CommandState::Exited);
                assert_eq!(status.exit_code, Some(0));
            }
            assert_eq!(
                lookup
                    .status(&receipt)
                    .map_err(|error| format!("actual C1 receipt: {error:?}"))?
                    .exit_code,
                Some(0)
            );
        }
        timeout(Duration::from_secs(2), task).await??;
    }
    assert_eq!(accepted.load(Ordering::Acquire), 2);
    Ok(())
}
