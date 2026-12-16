#[cfg(target_os = "linux")]
fn main() -> std::io::Result<()> {
    harw_cloud_files::run_admin()
}
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Cloud Files publication requires Linux.");
    std::process::exit(1);
}
