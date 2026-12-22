//! Test-Fehlertyp dieses Crates (siehe `harw-test-support`): ersetzt
//! `panic!`/`unwrap`/`expect` in Tests (Rust Coding Bible R087/R165/R182).

harw_test_support::define_test_error!(pub(crate));

/// Startet einen Loopback-Endpoint, der eine Anfrage mit `307` auf ein
/// Klartext-Ziel außerhalb dieser Maschine beantwortet (TEST-NET-1, RFC 5737).
/// Liefert die Endpoint-URL und über den Join-Handle den Request-Body.
pub(crate) fn spawn_plaintext_redirect_stub()
-> TestResult<(String, std::thread::JoinHandle<TestResult<String>>)> {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};

    let listener =
        std::net::TcpListener::bind("127.0.0.1:0").map_err(ctx("Redirect-Stub binden"))?;
    let addr = listener
        .local_addr()
        .map_err(ctx("Redirect-Stub-Adresse lesen"))?;
    let handle = std::thread::spawn(move || -> TestResult<String> {
        let (mut stream, _) = listener.accept().map_err(ctx("Anfrage annehmen"))?;
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .map_err(ctx("Lese-Timeout setzen"))?;
        let mut reader = BufReader::new(&mut stream);
        let mut length = 0_usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).map_err(ctx("Header lesen"))?;
            if line == "\r\n" || line.is_empty() {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                length = value
                    .trim()
                    .parse::<usize>()
                    .map_err(ctx("Content-Length lesen"))?;
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).map_err(ctx("Body lesen"))?;
        stream
            .write_all(
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://192.0.2.1/token\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .map_err(ctx("Redirect schreiben"))?;
        Ok(String::from_utf8_lossy(&body).into_owned())
    });
    Ok((format!("http://{addr}/token"), handle))
}
