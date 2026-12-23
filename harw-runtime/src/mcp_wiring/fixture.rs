//! Root discovery fixture. The server records its own calls. It does not need
//! write access to the agent's workspace, profile, or inherited environment.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    thread::JoinHandle,
    time::Duration,
};

use crate::test_support::{TestError, TestResult, ctx};
use serde_json::{Value, json};

pub(crate) struct Server {
    address: SocketAddr,
    worker: Option<JoinHandle<TestResult>>,
}

impl Server {
    pub(crate) fn start(home: &Path, invocation: &Path) -> TestResult<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        let profile = home.join("profiles/default");
        writeln!(
            std::fs::OpenOptions::new()
                .append(true)
                .open(profile.join("config.toml"))?,
            "\n[network]\nallow_hosts = [\"127.0.0.1\"]\nallow_private = true\nresearch_web = \"allowlist\""
        )?;
        let directory = profile.join("mcps");
        std::fs::create_dir_all(&directory)?;
        std::fs::write(
            directory.join("fixture.toml"),
            format!(
                r#"
name = "fixture"
enabled = true
transport = "streamable_http"
url = "http://{address}/mcp"
tools = ["lookup"]
"#
            ),
        )?;
        let invocation = invocation.to_owned();
        let worker = std::thread::spawn(move || {
            loop {
                let (mut socket, _) = listener.accept()?;
                socket.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                if reader.read_line(&mut line)? == 0 {
                    return Ok(());
                }
                if !line.starts_with("POST /mcp ") {
                    return Err(TestError::Unexpected("fixture request".into()));
                }
                let mut length: Option<usize> = None;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 {
                        return Err(TestError::Missing("fixture headers"));
                    }
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((header, value)) = line.split_once(':') {
                        if header.eq_ignore_ascii_case("content-length") {
                            length = value.trim().parse().ok();
                        }
                        if header.eq_ignore_ascii_case("authorization") {
                            return Err(TestError::Unexpected("loopback credential".into()));
                        }
                    }
                }
                let mut body = vec![
                    0;
                    length
                        .filter(|bytes| *bytes <= 64 * 1024)
                        .ok_or(TestError::Missing("bounded request"))?
                ];
                reader.read_exact(&mut body)?;
                let message: Value =
                    serde_json::from_slice(&body).map_err(ctx("fixture message"))?;
                let result = match message["method"].as_str() {
                    Some("initialize") => {
                        json!({"protocolVersion": "2025-06-18", "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fixture", "version": "1"}})
                    }
                    Some("notifications/initialized") => {
                        socket.write_all(b"HTTP/1.1 202 Accepted\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")?;
                        continue;
                    }
                    Some("tools/list") => json!({"tools": [
                        {"name": "lookup", "description": "Fixture complete help and access condition.",
                        "inputSchema": {"type": "object", "additionalProperties": false,
                        "required": ["key"], "properties": {
                            "key": {"type": "string", "enum": ["one", "two"], "default": "one"}
                        }}},
                        {"name": "excluded", "inputSchema": {"type": "object"}}]}),
                    Some("tools/call") => {
                        let params = &message["params"];
                        writeln!(
                            std::fs::OpenOptions::new()
                                .create(true)
                                .append(true)
                                .open(&invocation)?,
                            "{params}"
                        )?;
                        let key = params["arguments"]["key"]
                            .as_str()
                            .ok_or(TestError::Missing("fixture key"))?;
                        json!({"content": [{"type": "text", "text": format!("fixture lookup: {key}")}]})
                    }
                    _ => return Err(TestError::Unexpected("unexpected fixture call".into())),
                };
                let response =
                    json!({"jsonrpc": "2.0", "id": message["id"], "result": result}).to_string();
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{response}",
                    response.len()
                )?;
            }
        });
        Ok(Self {
            address,
            worker: Some(worker),
        })
    }

    pub(crate) fn finish(&mut self) -> TestResult {
        if let Some(worker) = self.worker.take() {
            drop(TcpStream::connect_timeout(
                &self.address,
                Duration::from_secs(1),
            ));
            worker
                .join()
                .map_err(|_| TestError::Unexpected("fixture worker stopped".into()))??;
        }
        Ok(())
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
