use super::*;
use harw_onion::OnionPlane;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone)]
struct Publisher {
    live: Arc<AtomicBool>,
    plane: OnionPlane,
    service: &'static str,
    locator: &'static str,
    generation: u64,
}

impl Publisher {
    fn new() -> Self {
        Self {
            live: Arc::new(AtomicBool::new(true)),
            plane: OnionPlane::Client,
            service: "chat",
            locator: "candidate:443",
            generation: 2,
        }
    }

    fn retire(&self) {
        self.live.store(false, Ordering::Release);
    }
}

impl Launch for Publisher {
    fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.live, &other.live)
    }
    fn same_service(&self, other: &Self) -> bool {
        (self.plane, self.service, self.locator, self.generation)
            == (other.plane, other.service, other.locator, other.generation)
    }
    fn while_live<T>(&self, effect: impl FnOnce() -> T) -> Option<T> {
        self.live.load(Ordering::Acquire).then(effect)
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_secs(2)
}

fn withheld(gate: &Gate<Publisher>, publisher: &Publisher) -> bool {
    matches!(gate.admission(publisher), Admission::Reject)
}

#[tokio::test]
async fn a_proof_is_exclusive_to_the_original_launch_until_durable_commit() -> TestResult {
    let gate = Gate::new()?;
    let original = Publisher::new();
    let restarted = Publisher::new();
    assert!(withheld(&gate, &original));
    assert!(gate.committed(&original).is_err());
    let flight = gate.begin(&original, deadline())?;
    assert!(!gate.is_verified());
    assert!(gate.begin(&original, deadline()).is_err());
    assert!(withheld(&gate, &restarted));
    let Admission::Probe(ticket) = gate.admission(&original) else {
        return Err("no ticket".into());
    };
    let (mut malformed, reader) = duplex(64);
    malformed.write_all(b"short").await?;
    malformed.shutdown().await?;
    gate.reply(&ticket, &original, reader).await;
    assert_eq!(malformed.read(&mut [0u8; 1]).await?, 0);
    let (caller, responder) = duplex(64);
    let (result, ()) = tokio::join!(
        flight.confirm(caller, || Ok(())),
        gate.reply(&ticket, &original, responder),
    );
    result?;
    assert!(gate.is_verified());
    assert!(matches!(gate.admission(&original), Admission::Application));
    assert!(withheld(&gate, &restarted));
    assert!(gate.committed(&restarted).is_err());
    original.retire();
    assert!(!gate.is_verified());
    assert!(withheld(&gate, &original));
    gate.committed(&original)?;
    gate.committed(&original)?;
    assert!(gate.is_verified());
    assert!(withheld(&gate, &original));
    assert!(matches!(gate.admission(&restarted), Admission::Application));
    for foreign in [
        Publisher {
            plane: OnionPlane::Internal,
            ..Publisher::new()
        },
        Publisher {
            service: "elsewhere",
            ..Publisher::new()
        },
        Publisher {
            locator: "candidate:444",
            ..Publisher::new()
        },
        Publisher {
            locator: "different:443",
            ..Publisher::new()
        },
        Publisher {
            generation: 3,
            ..Publisher::new()
        },
    ] {
        assert!(withheld(&gate, &foreign));
    }
    Ok(())
}

#[tokio::test]
async fn a_reflection_fails_and_cancellation_destroys_the_attempt() -> TestResult {
    let launch = Publisher::new();
    let gate = Gate::new()?;
    let flight = gate.begin(&launch, deadline())?;
    let (caller, mut reflecting) = duplex(64);
    let (result, reflected) = tokio::join!(flight.confirm(caller, || Ok(())), async {
        let mut input = [0; 32];
        reflecting.read_exact(&mut input).await?;
        reflecting.write_all(&input).await
    },);
    reflected?;
    assert!(result.is_err());
    assert!(withheld(&gate, &launch));
    assert!(!gate.is_verified());
    assert!(gate.begin(&launch, deadline()).is_err());
    let gate = Gate::new()?;
    let flight = gate.begin(&launch, deadline())?;
    let (caller, _unanswered) = duplex(64);
    drop(flight.confirm(caller, || Ok(())));
    assert!(withheld(&gate, &launch));
    assert!(gate.committed(&launch).is_err());
    let expired = Gate::new()?;
    assert!(expired.begin(&launch, Instant::now()).is_err());
    assert!(expired.begin(&launch, deadline()).is_err());
    Ok(())
}

#[tokio::test]
async fn the_ticket_cannot_answer_twice_or_on_another_ingress() -> TestResult {
    let launch = Publisher::new();
    let other = Publisher::new();
    let gate = Gate::new()?;
    let flight = gate.begin(&launch, deadline())?;
    let Admission::Probe(ticket) = gate.admission(&launch) else {
        return Err("no ticket".into());
    };
    let (caller, mut peer) = duplex(64);
    let exercise = async {
        let mut request = [0; 32];
        peer.read_exact(&mut request).await?;
        let mut response = Vec::new();
        for ingress in [&other, &launch, &launch] {
            let (mut writer, reader) = duplex(64);
            writer.write_all(&request).await?;
            gate.reply(&ticket, ingress, reader).await;
            let mut reply = Vec::new();
            writer.read_to_end(&mut reply).await?;
            if !response.is_empty() || ingress.same(&other) {
                assert!(reply.is_empty());
            } else {
                assert_eq!(reply.len(), 32);
                response = reply;
            }
        }
        assert!(!gate.is_verified());
        assert!(withheld(&gate, &launch));
        peer.write_all(&response).await
    };
    let (result, io) = tokio::join!(flight.confirm(caller, || Ok(())), exercise);
    io?;
    result?;
    assert!(gate.is_verified());
    Ok(())
}

#[tokio::test]
async fn retirement_and_storage_replacement_both_win_the_final_check() -> TestResult {
    for retirement in [false, true] {
        let gate = Gate::new()?;
        let launch = Publisher::new();
        let flight = gate.begin(&launch, deadline())?;
        let Admission::Probe(ticket) = gate.admission(&launch) else {
            return Err("no ticket".into());
        };
        let (caller, responder) = duplex(64);
        let (result, ()) = tokio::join!(
            flight.confirm(caller, || {
                if retirement {
                    launch.retire();
                    Ok(())
                } else {
                    Err("directory changed")
                }
            }),
            gate.reply(&ticket, &launch, responder),
        );
        assert!(result.is_err());
        assert!(!gate.is_verified());
        assert!(gate.committed(&launch).is_err());
    }
    Ok(())
}

fn private_root() -> TestResult<(tempfile::TempDir, PrivateDirectory)> {
    let root = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let journal = PrivateDirectory::open(&root.path().canonicalize()?)?;
    Ok((root, journal))
}

#[test]
fn the_two_planes_keep_separate_private_roots_and_detect_a_replaced_cache() -> TestResult {
    let (_root, journal) = private_root()?;
    let client = ProbeRoots::prepare(&journal, OnionPlane::Client)?;
    let config = client.config(&journal)?;
    assert_ne!(config.state_dir, config.cache_dir);
    assert!(ProbeRoots::prepare(&journal, OnionPlane::Client).is_err());
    let other = ProbeRoots::prepare(&journal, OnionPlane::Internal)?;
    let internal = other.config(&journal)?;
    assert_ne!(config.cache_dir, internal.cache_dir);
    assert_ne!(config.state_dir, internal.state_dir);
    std::fs::rename(&config.cache_dir, config.cache_dir.with_extension("old"))?;
    std::fs::create_dir(&config.cache_dir)?;
    std::fs::set_permissions(&config.cache_dir, std::fs::Permissions::from_mode(0o700))?;
    assert!(client.current(&journal).is_err());
    other.current(&journal)?;
    drop(client);
    let next = ProbeRoots::prepare(&journal, OnionPlane::Client)?;
    assert_eq!(config, next.config(&journal)?);
    Ok(())
}

#[test]
fn probe_storage_denies_symlinks_and_group_modes() -> TestResult {
    let (root, journal) = private_root()?;
    let outside = tempfile::tempdir()?;
    symlink(outside.path(), root.path().join("reachability-internal-v1"))?;
    assert!(ProbeRoots::prepare(&journal, OnionPlane::Internal).is_err());
    assert_eq!(std::fs::read_dir(outside.path())?.count(), 0);
    let client = ProbeRoots::prepare(&journal, OnionPlane::Client)?;
    let config = client.config(&journal)?;
    std::fs::set_permissions(&config.state_dir, std::fs::Permissions::from_mode(0o750))?;
    assert!(client.current(&journal).is_err());
    drop(client);
    assert!(ProbeRoots::prepare(&journal, OnionPlane::Client).is_err());
    Ok(())
}
