#![forbid(unsafe_code)]

#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next(), args.next()) {
        (Some(flag), Some(path), None) if flag == "--config" => {
            harw_terminal::launcher::operator_command::serve(std::path::Path::new(&path))
        }
        _ => Err(std::io::Error::other(
            "usage: harw-operator-command-launcher --config <path>",
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::other(
        "the operator command launcher requires Linux",
    ))
}
