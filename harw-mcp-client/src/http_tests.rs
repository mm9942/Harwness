use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread::JoinHandle,
    time::Duration,
};

use super::{MCP_PROTOCOL_VERSION, McpClient, McpError, endpoint_host};
use crate::test_support::{TestError, TestResult, ctx};
use serde_json::{Value, json};

type Request = (String, Option<Value>);
type Transcript = Vec<Request>;

fn response(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{headers}\r\n{body}",
        body.len()
    )
}

fn initialized() -> String {
    let result = json!({"jsonrpc":"2.0","id":1,"result":{"protocolVersion":MCP_PROTOCOL_VERSION}});
    response(
        "200 OK",
        "Mcp-Session-Id: fixture-session\r\n",
        &result.to_string(),
    )
}

fn server(responses: Vec<String>) -> TestResult<(String, JoinHandle<TestResult<Transcript>>)> {
    let socket = TcpListener::bind("127.0.0.1:0").map_err(ctx("fixture bind"))?;
    let port = socket.local_addr().map_err(ctx("fixture address"))?.port();
    let worker = std::thread::spawn(move || {
        let mut requests = Vec::new();
        for response in responses {
            let (mut stream, _) = socket.accept().map_err(ctx("fixture accept"))?;
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(ctx("fixture deadline"))?;
            let mut reader = BufReader::new(&stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if reader
                    .read_line(&mut headers)
                    .map_err(ctx("fixture headers"))?
                    == 0
                    || headers.len() > 8192
                {
                    return Err(TestError::Missing("bounded fixture headers"));
                }
            }
            headers.make_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(str::trim)
                .unwrap_or("0")
                .parse::<usize>()
                .map_err(ctx("fixture length"))?;
            if length > 65536 {
                return Err(TestError::Unexpected("fixture request too large".into()));
            }
            let mut body = vec![0; length];
            reader
                .read_exact(&mut body)
                .map_err(ctx("fixture request"))?;
            let body = if body.is_empty() {
                None
            } else {
                Some(serde_json::from_slice(&body).map_err(ctx("fixture JSON"))?)
            };
            requests.push((headers, body));
            stream
                .write_all(response.as_bytes())
                .map_err(ctx("fixture response"))?;
        }
        Ok(requests)
    });
    Ok((format!("http://localhost:{port}/mcp"), worker))
}

fn runtime() -> TestResult<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(ctx("runtime"))
}

#[test]
fn handshake_binds_only_validated_session_and_clears_after_delete() -> TestResult {
    let result = json!({"jsonrpc":"2.0","id":2,"result":{"content":[{"type":"text","text":"ok"}]}});
    let (url, worker) = server(vec![
        initialized(),
        response("202 Accepted", "", ""),
        response("200 OK", "", &result.to_string()),
        response("204 No Content", "", ""),
    ])?;
    let mut client = McpClient::new(&url, None)?;
    runtime()?.block_on(async {
        client.initialize("fixture", "1").await?;
        assert!(
            client.headers(true, client.session_id.as_deref())?["mcp-session-id"].is_sensitive()
        );
        client.call_tool("lookup", json!({"key":"two"})).await?;
        client.close().await?;
        assert!(matches!(
            client.list_all_tools().await,
            Err(McpError::NotInitialized)
        ));
        Ok::<(), McpError>(())
    })?;
    let requests = worker
        .join()
        .map_err(|_| TestError::Missing("fixture worker"))??;
    assert_eq!(requests.len(), 4);
    assert!(!requests[0].0.contains("mcp-session-id:"));
    assert!(!requests[0].0.contains("mcp-protocol-version:"));
    for (headers, _) in &requests[1..] {
        assert!(headers.contains("mcp-session-id: fixture-session"));
        assert!(headers.contains("mcp-protocol-version: 2025-06-18"));
        assert!(!headers.contains("authorization:"));
    }
    assert_eq!(
        requests[2].1.as_ref().and_then(|v| v["method"].as_str()),
        Some("tools/call")
    );
    assert!(requests[3].0.starts_with("delete /mcp "));
    Ok(())
}

#[test]
fn never_follows_a_redirect_or_renders_untrusted_error_text() -> TestResult {
    let other = TcpListener::bind("127.0.0.1:0").map_err(ctx("redirect target"))?;
    other.set_nonblocking(true).map_err(ctx("nonblocking"))?;
    let location = format!(
        "Location: http://{}/leak\r\n",
        other.local_addr().map_err(ctx("address"))?
    );
    let (url, worker) = server(vec![response(
        "307 Temporary Redirect",
        &location,
        "private-fixture",
    )])?;
    let mut client = McpClient::new(&url, None)?;
    let Err(error) = runtime()?.block_on(client.initialize("fixture", "1")) else {
        return Err(TestError::Unexpected("accepted redirect".into()));
    };
    assert!(matches!(
        error,
        McpError::UnexpectedStatus { status: 307, .. }
    ));
    assert!(!format!("{error} {error:?}").contains("private-fixture"));
    worker
        .join()
        .map_err(|_| TestError::Missing("fixture worker"))??;
    assert!(matches!(other.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock));
    Ok(())
}

#[test]
fn failed_notification_never_admits_tool_calls() -> TestResult {
    let (url, worker) = server(vec![
        initialized(),
        response("403 Forbidden", "", "private-fixture"),
    ])?;
    let mut client = McpClient::new(&url, None)?;
    runtime()?.block_on(async {
        assert!(client.initialize("fixture", "1").await.is_err());
        assert!(matches!(
            client.list_all_tools().await,
            Err(McpError::NotInitialized)
        ));
    });
    worker
        .join()
        .map_err(|_| TestError::Missing("fixture worker"))??;
    Ok(())
}

#[test]
fn endpoint_and_credential_validation_precedes_resolution() -> TestResult {
    for denied in [
        "https://127.0.0.1:8080/mcp",
        "http://localhost:9000/mcp",
        "http://[::1]:1234/mcp",
        "http://10.0.0.1/mcp",
        "https://192.168.10.1/mcp",
        "https://example.com./mcp",
        "https://service.local/mcp",
        "https://user:password@example.com/mcp",
        "https://example.com/mcp?token=hidden",
        "https://example.com/#fragment",
        "https://example.com\\@untrusted.org/mcp",
        "https://example.com:0/mcp",
    ] {
        assert!(endpoint_host(denied, true).is_err());
        assert!(McpClient::new(denied, Some(b"fixture".to_vec())).is_err());
    }
    assert_eq!(endpoint_host("http://[::1]:9000/mcp", false)?, "::1");
    assert!(McpClient::new("https://mcp.example.com/mcp", Some(b"bad\r\n".to_vec())).is_err());
    let client = McpClient::new("https://mcp.example.com/mcp", Some(b"fixture".to_vec()))?;
    assert!(client.headers(true, None)?["authorization"].is_sensitive());
    assert!(client.http.is_none());
    let listener = McpClient::local_listener(
        "127.0.0.1:1337".parse().map_err(ctx("local address"))?,
        b"listener-token".to_vec(),
    )?;
    assert_eq!(listener.endpoint().as_str(), "http://127.0.0.1:1337/mcp");
    assert!(listener.headers(true, None)?["authorization"].is_sensitive());
    assert!(
        McpClient::local_listener(
            "10.0.0.1:1337".parse().map_err(ctx("wrong address"))?,
            b"listener-token".to_vec(),
        )
        .is_err()
    );
    Ok(())
}

/// Keep this source-review inventory useful when dispatch moves. A complete
/// graph still requires a workspace-wide review of unclassified constructors.
#[test]
fn native_egress_inventory_names_processors_and_current_constructors() -> TestResult {
    use std::collections::BTreeSet;
    use std::path::Path;

    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .ok_or(TestError::Missing("workspace root"))?;
    let bytes =
        std::fs::read(root.join("docs/planning/pr180-persistent-uia/provider-mcp-egress.json"))
            .map_err(ctx("egress inventory"))?;
    let inventory: Value =
        serde_json::from_slice(&bytes).map_err(ctx("egress inventory schema"))?;
    assert_eq!(inventory["schema"], "harw.enc09.egress.v1");
    assert!(
        inventory["limits"]
            .as_array()
            .is_some_and(|limits| !limits.is_empty())
    );
    let edges = inventory["edges"]
        .as_array()
        .ok_or(TestError::Missing("egress edges"))?;
    let mut ids = BTreeSet::new();
    for edge in edges {
        let id = edge["id"].as_str().ok_or(TestError::Missing("edge ID"))?;
        assert!(ids.insert(id), "duplicate inventory ID {id}");
        for key in [
            "producer",
            "processor",
            "intermediary",
            "credential",
            "policy",
            "protocol",
            "storage",
        ] {
            assert!(
                edge[key]
                    .as_str()
                    .is_some_and(|field| !field.trim().is_empty()),
                "unclassified {id} {key}"
            );
        }
        let (file, constructor) = edge["constructor"]
            .as_str()
            .and_then(|value| value.split_once('#'))
            .ok_or(TestError::Missing("constructor reference"))?;
        assert!(
            Path::new(file)
                .components()
                .all(|c| matches!(c, std::path::Component::Normal(_)))
                && file.ends_with(".rs")
        );
        let source =
            std::fs::read_to_string(root.join(file)).map_err(ctx("inventory source anchor"))?;
        assert!(
            source.contains(&format!("fn {constructor}(")),
            "missing constructor for {id}"
        );
    }
    assert_eq!(
        ids,
        BTreeSet::from([
            "provider-ordinary",
            "provider-account",
            "provider-exact",
            "provider-discovery",
            "uia-credential",
            "uia-private-text",
            "uia-memory-peer",
            "ocr-upload",
            "mcp-http",
            "mcp-local",
            "mcp-listen",
            "mcp-check",
            "mcp-stdio",
            "mcp-stdio-library",
            "mcp-bridge",
        ])
    );
    Ok(())
}
