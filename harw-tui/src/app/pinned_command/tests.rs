use std::sync::atomic::{AtomicUsize, Ordering};

use harwness_sdk::{ConnectionProfile, NodeContext, NodeCredentials, NodeSigner, SigningError};

use super::*;

struct OfflineSigner;

impl NodeSigner for OfflineSigner {
    fn sign<'a>(&'a self, _: &'a str, _: &'a [u8]) -> BoxFuture<'a, Result<Vec<u8>, SigningError>> {
        Box::pin(async { panic!("offline fixture must not open a signing connection") })
    }
}

struct Source {
    client: OperatorCommandClient,
    preflight: Arc<AtomicUsize>,
}

impl CommandSource for Source {
    fn client(&self) -> &OperatorCommandClient {
        &self.client
    }

    fn check_current(&self) -> Result<(), String> {
        self.preflight.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn verify_enrollment(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async { self.check_current() })
    }

    fn save_receipt(&self, _: &OperatorCommandReceipt) -> Result<PathBuf, String> {
        Err("offline fixture could not save receipt".into())
    }
}

struct TestFactory {
    client: OperatorCommandClient,
    selects: AtomicUsize,
    preflight: Arc<AtomicUsize>,
}

impl CommandSourceFactory for TestFactory {
    fn select<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Box<dyn CommandSource>, String>> {
        self.selects.fetch_add(1, Ordering::SeqCst);
        Box::pin(async {
            Ok(Box::new(Source {
                client: self.client.clone(),
                preflight: Arc::clone(&self.preflight),
            }) as Box<dyn CommandSource>)
        })
    }
}

pub(crate) fn fixture_with_captured_output(text: &str) -> Result<Workspace, String> {
    let client = client("lab", "node-a", "11")?;
    let receipt = receipt(&client)?;
    let factory = Arc::new(TestFactory {
        client,
        selects: AtomicUsize::new(0),
        preflight: Arc::new(AtomicUsize::new(0)),
    });
    let workspace = Workspace::new(factory, Handle::current(), None);
    let mut stdout = Capture::default();
    stdout
        .push(0, text.as_bytes())
        .map_err(|()| "capture output")?;
    workspace.shared.state().run = Some(Run {
        alias: "lab".into(),
        node: "node-a".into(),
        receipt,
        saved_receipt: "/fixture/lab.receipt".into(),
        report: "fixture".into(),
        stdout,
        stderr: Capture::default(),
        share_allowed: true,
    });
    Ok(workspace)
}

#[tokio::test]
async fn withheld_or_unconfirmed_stream_output_cannot_be_shared_and_receipt_survives()
-> Result<(), String> {
    for state in [
        Ok(OperatorCommandState::Revoked),
        Ok(OperatorCommandState::OutcomeUnknown),
        Err(OperatorCommandError::StreamDenied),
        Err(OperatorCommandError::OutcomeUnknown),
    ] {
        let mut workspace = fixture_with_captured_output("private output")?;
        assert!(workspace.input("/command show").is_none());
        let mut cursor = LineCursor::default();
        let mut shown = Vec::new();
        workspace
            .write_line_updates(&mut cursor, &mut shown)
            .map_err(|error| error.to_string())?;
        assert!(String::from_utf8_lossy(&shown).contains("private output"));
        let receipt = {
            let mut view = workspace.shared.state();
            let run = view.run.as_mut().ok_or("missing fixture")?;
            run.share_allowed = false;
            run.stderr
                .push(0, b"private stderr")
                .map_err(|()| "capture stderr")?;
            assert!(run.share().is_none());
            run.settle_capture(state);
            assert!(run.stdout.text.is_empty() && run.stderr.text.is_empty());
            run.receipt.token()
        };
        assert!(workspace.input("/command share lab").is_none());
        let mut after = Vec::new();
        workspace
            .write_line_updates(&mut cursor, &mut after)
            .map_err(|error| error.to_string())?;
        assert!(!String::from_utf8_lossy(&after).contains("private output"));
        let view = workspace.shared.state();
        assert_eq!(
            view.run.as_ref().map(|run| run.receipt.token()),
            Some(receipt)
        );
    }
    Ok(())
}

#[tokio::test]
async fn operator_command_pane_reaches_stderr_after_full_stdout() -> Result<(), String> {
    let mut workspace = fixture_with_captured_output(&"\n".repeat(64 * 1024))?;
    {
        let mut state = workspace.shared.state();
        state
            .run
            .as_mut()
            .ok_or("missing fixture")?
            .stderr
            .push(0, b"stderr-sentinel")
            .map_err(|()| "capture stderr")?;
    }
    assert_eq!(workspace.input("/command show"), None);
    assert_eq!(
        workspace.input(&format!("/command page {}", usize::MAX)),
        None
    );

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 36))
        .map_err(|error| error.to_string())?;
    terminal
        .draw(|frame| {
            let area = frame.area();
            let _ = workspace.draw(frame, area);
        })
        .map_err(|error| error.to_string())?;
    let buffer = terminal.backend().buffer();
    assert!((0..18).any(|y| {
        (0..80)
            .map(|x| buffer[(x, y)].symbol())
            .collect::<String>()
            .contains("stderr-sentinel")
    }));
    Ok(())
}

#[tokio::test]
async fn failed_receipt_persistence_leaves_no_submission_candidate() -> Result<(), String> {
    let client = client("lab", "node-a", "11")?;
    let receipt = receipt(&client)?;
    let source = Source {
        client,
        preflight: Arc::new(AtomicUsize::new(0)),
    };
    let result = Run::retain(&source, "lab", "ops", "lab (node-a)", &receipt);
    assert_eq!(
        result.err().as_deref(),
        Some("offline fixture could not save receipt")
    );
    Ok(())
}

#[tokio::test]
async fn a_retained_receipt_is_published_even_when_line_output_is_hidden() -> Result<(), String> {
    let mut workspace = fixture_with_captured_output("private output")?;
    workspace.hide();
    let mut cursor = LineCursor::default();
    let mut out = Vec::new();
    workspace
        .write_line_updates(&mut cursor, &mut out)
        .map_err(|error| error.to_string())?;
    let visible = String::from_utf8_lossy(&out);
    assert!(visible.contains("saved in /fixture/lab.receipt"));
    assert!(visible.contains("command1:node-a"));
    assert!(!visible.contains("private output"));
    Ok(())
}

fn client(alias: &str, node: &str, pin_value: &str) -> Result<OperatorCommandClient, String> {
    let descriptor = serde_json::json!({
        "version": 1,
        "label": alias,
        "server_node_id": node,
        "server_public_key_hex": pin_value.repeat(1952),
        "onion": "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443",
    });
    let profile =
        ConnectionProfile::from_json(&descriptor.to_string()).map_err(|error| error.to_string())?;
    let credentials = NodeCredentials::new("local-caller", vec![4; 1952], OfflineSigner)
        .map_err(|error| error.to_string())?;
    NodeContext::new(credentials, std::slice::from_ref(&profile))
        .and_then(|context| context.operator_commands(&profile))
        .map_err(|error| error.to_string())
}

fn receipt(client: &OperatorCommandClient) -> Result<OperatorCommandReceipt, String> {
    client
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .map(|intent| intent.receipt())
        .map_err(|error| error.to_string())
}

#[test]
fn accepts_only_the_explicit_alias_and_catalog_selectors() {
    assert_eq!(
        parse("/command run lab ops"),
        Some(Action::Run("lab", "ops"))
    );
    assert_eq!(
        parse("/command profiles lab"),
        Some(Action::Profiles("lab"))
    );
    assert_eq!(
        parse("/command cancel lab"),
        Some(Action::Lookup(Lookup::Cancel, "lab", None)),
    );
    for raw in [
        "/command run ops",
        "/command run lab ops /bin/sh",
        "/command run lab ops\ntrue",
        "/command run lab ops --stdin",
        "/command cancel lab saved extra",
    ] {
        assert_eq!(parse(raw), Some(Action::Help));
    }
    assert_eq!(parse("!true"), None);
    assert_eq!(parse("/commanding run lab ops"), None);
}

#[tokio::test]
async fn rejects_repointed_alias_and_same_node_with_changed_pin_before_connect()
-> Result<(), String> {
    let original = client("lab", "node-a", "11")?;
    let saved = receipt(&original)?;
    for (node, pin) in [("node-b", "11"), ("node-a", "22")] {
        let factory = TestFactory {
            client: client("lab", node, pin)?,
            selects: AtomicUsize::new(0),
            preflight: Arc::new(AtomicUsize::new(0)),
        };
        for operation in [Lookup::Status, Lookup::Cancel] {
            assert_eq!(
                lookup(
                    &factory,
                    "lab",
                    &saved,
                    operation,
                    harw_config::UiLanguage::English,
                )
                .await,
                Err(OperatorCommandError::ForeignSource.to_string()),
            );
        }
        assert_eq!(factory.preflight.load(Ordering::SeqCst), 0);
    }
    Ok(())
}

#[tokio::test]
async fn cancel_selects_one_connection_for_the_original_receipt() -> Result<(), String> {
    let client = client("lab", "node-a", "11")?;
    let receipt = receipt(&client)?;
    let factory = Arc::new(TestFactory {
        client,
        selects: AtomicUsize::new(0),
        preflight: Arc::new(AtomicUsize::new(0)),
    });
    let mut workspace = Workspace::new(factory.clone(), Handle::current(), None);
    workspace.shared.state().run = Some(Run {
        alias: "lab".into(),
        node: "node-a".into(),
        receipt: receipt.clone(),
        saved_receipt: "/fixture/lab.receipt".into(),
        report: receipt_error(OperatorCommandError::OutcomeUnknown),
        stdout: Capture::default(),
        stderr: Capture::default(),
        share_allowed: false,
    });

    assert_eq!(workspace.input("/command cancel other"), None);
    assert_eq!(factory.selects.load(Ordering::SeqCst), 0);
    assert_eq!(workspace.input("/command cancel lab"), None);
    tokio::time::timeout(std::time::Duration::from_secs(2), workspace.changed())
        .await
        .map_err(|error| error.to_string())?;
    assert_eq!(factory.selects.load(Ordering::SeqCst), 1);
    // SDK connection fails offline before any socket can be opened.
    assert_eq!(factory.preflight.load(Ordering::SeqCst), 1);
    assert_eq!(workspace.input("/command show"), None);
    let state = workspace.shared.state();
    let run = state.run.as_ref().ok_or("lost receipt")?;
    assert_eq!(run.receipt.token(), receipt.token());
    assert!(run.report.contains("Outcome unknown"));
    Ok(())
}

#[tokio::test]
async fn only_an_explicit_share_returns_bounded_untrusted_text_without_receipt()
-> Result<(), String> {
    let client = client("lab", "node-a", "11")?;
    let receipt = receipt(&client)?;
    let factory = Arc::new(TestFactory {
        client,
        selects: AtomicUsize::new(0),
        preflight: Arc::new(AtomicUsize::new(0)),
    });
    let mut workspace = Workspace::new(factory.clone(), Handle::current(), None);
    let mut stdout = Capture::default();
    let mut bytes = b"\x1b]52;some terminal text\n".to_vec();
    bytes.extend("€".repeat(SHARE_BYTES_PER_STREAM).as_bytes());
    stdout.push(0, &bytes).map_err(|()| "capture output")?;
    workspace.shared.state().run = Some(Run {
        alias: "lab".into(),
        node: "node-a".into(),
        receipt: receipt.clone(),
        saved_receipt: "/fixture/lab.receipt".into(),
        report: String::new(),
        stdout,
        stderr: Capture::default(),
        share_allowed: true,
    });
    for line in [
        "/command show",
        "/command receipt",
        "/command hide",
        "/command share wrong-host",
    ] {
        assert_eq!(workspace.input(line), None);
    }
    let text = workspace
        .input("/command share lab")
        .ok_or("no explicit share")?;
    assert!(text.starts_with("Untrusted operator command output from lab (node-a)"));
    assert!(text.contains("excerpt truncated"));
    assert!(text.len() < 3 * SHARE_BYTES_PER_STREAM);
    assert!(!text.contains('\x1b'));
    assert!(!text.contains(&receipt.token()));
    assert_eq!(factory.selects.load(Ordering::SeqCst), 0);
    Ok(())
}
