use std::path::PathBuf;
use std::time::{Duration, Instant};

fn main() -> std::io::Result<()> {
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| std::io::Error::other("isolated Cargo target directory missing"))?;
    std::fs::write(target.join(".fleet-compile-waiting"), b"1")?;
    let release = target.join(".fleet-compile-release");
    let deadline = Instant::now() + Duration::from_secs(600);
    while Instant::now() < deadline {
        if std::fs::read(&release).is_ok_and(|contents| contents == b"1") {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(std::io::Error::other(
        "fixture did not release this actual build after handover",
    ))
}
