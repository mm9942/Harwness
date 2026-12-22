//! CLI-Komposition für entfernte MCP-Server.
//!
//! `harw mcp setup cloudflare` schreibt nur eine Secret-Referenz. Die
//! eigentliche Verbindung wird mit `harw mcp check cloudflare` geprüft.

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use harw_config::{ConfigSaveOutcome, ConfigWriter, McpServerToml, McpTransportToml};
use harw_mcp_client::McpClient;
use harw_types::ContentDigest;

use crate::cli::McpAction;
use crate::home::resolve_home;
use crate::mcp_auth::resolve_mcp_credential_for_home;

const CONFIG_NAME: &str = "cloudflare-api.toml";
const ENTRY: &str = "MCP-Eintrag im aktiven Profil fehlt, ist unvollständig oder nicht eindeutig. Mit harw mcp setup oder lokal prüfen.";
const ENTRY_CHANGED: &str = "MCP-Eintrag wurde nicht geändert. Aktuellen Stand prüfen.";

const CLOUDFLARE_ENDPOINT: &str = "https://mcp.cloudflare.com/mcp";
const CLOUDFLARE_TOKEN_ENV: &str = "CLOUDFLARE_API_TOKEN";

const CLOUDFLARE_CONFIG: &str = r#"name = "cloudflare-api"
description = "Cloudflare API through Cloudflare's managed MCP server."
transport = "streamable_http"
url = "https://mcp.cloudflare.com/mcp"
auth = "env:CLOUDFLARE_API_TOKEN"
tools = ["docs", "search", "execute"]
enabled = true
"#;

/// Routes the MCP setup/check subcommands.
pub fn run(home_override: Option<PathBuf>, action: McpAction) -> Result<(), String> {
    let home = resolve_home(home_override)?;
    match action {
        McpAction::Setup { server } => setup(&home, server.as_str()),
        McpAction::Check { server } => check(&home, server.as_str()),
    }
}

fn setup(home: &Path, server: &str) -> Result<(), String> {
    ensure_cloudflare_name(server)?;
    crate::home::ensure_home(home).map_err(|error| error.to_string())?;
    let (directory, path) = config_directory(home, true)?;
    let mut created = match harw_fsutil::open_beneath(
        directory.as_fd(),
        Path::new(CONFIG_NAME),
        harw_fsutil::OpenMode::write_create_new(0o600),
    ) {
        Ok(created) => created,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = read_config(&directory, CONFIG_NAME)?;
            if existing == CLOUDFLARE_CONFIG {
                println!(
                    "Cloudflare MCP ist bereits eingerichtet: {}",
                    path.display()
                );
                return Ok(());
            }
            return Err(format!(
                "MCP-Konfiguration existiert bereits und wird nicht überschrieben: {}",
                path.display()
            ));
        }
        Err(_) => return Err("Cloudflare MCP-Konfiguration konnte nicht angelegt werden.".into()),
    };
    created
        .write_all(CLOUDFLARE_CONFIG.as_bytes())
        .and_then(|_| created.sync_all())
        .and_then(|_| directory.sync_all())
        .map_err(|_| "Cloudflare MCP-Konfiguration konnte nicht gespeichert werden.".to_owned())?;
    println!("Cloudflare MCP eingerichtet: {}", path.display());
    println!("Token-Referenz: env:{CLOUDFLARE_TOKEN_ENV} (kein Token wurde gespeichert)");
    Ok(())
}

fn check(home: &Path, server: &str) -> Result<(), String> {
    ensure_cloudflare_name(server)?;
    let (directory, _) = config_directory(home, false)?;
    let raw = read_config(&directory, CONFIG_NAME)?;
    let config: McpServerToml =
        toml::from_str(&raw).map_err(|_| "invalid Cloudflare MCP configuration".to_owned())?;
    if !config.enabled {
        return Err("Cloudflare MCP is disabled".into());
    }
    if config.transport != McpTransportToml::StreamableHttp
        || config.command.is_some()
        || !config.args.is_empty()
    {
        return Err("Cloudflare MCP requires a streamable_http configuration".into());
    }
    let endpoint = config.url.as_deref().ok_or("Cloudflare MCP has no URL")?;
    if endpoint != CLOUDFLARE_ENDPOINT {
        return Err(format!(
            "Cloudflare MCP endpoint must be {CLOUDFLARE_ENDPOINT}"
        ));
    }
    let reference = config
        .auth
        .as_ref()
        .ok_or("Cloudflare MCP requires a configured credential")?;
    let token = resolve_mcp_credential_for_home(Some(home), reference, None)
        .map_err(|_| "Cloudflare MCP credential unavailable".to_owned())?;
    let mut client = McpClient::new(endpoint, Some(token)).map_err(|error| error.to_string())?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not start MCP check runtime: {error}"))?;
    let tools = runtime.block_on(async {
        client
            .initialize("harwness", env!("CARGO_PKG_VERSION"))
            .await?;
        let tools = client.list_all_tools().await;
        let closed = client.close().await;
        let tools = tools?;
        closed?;
        Ok::<_, harw_mcp_client::McpError>(tools)
    });
    let tools = tools.map_err(|error| error.to_string())?;
    println!("Cloudflare MCP erreichbar: {endpoint}");
    println!("MCP-Protokoll: {}", client.protocol_version());
    println!("Tools ({}):", tools.len());
    for tool in tools {
        println!("- {}", tool.name);
    }
    Ok(())
}

fn config_directory(home: &Path, create: bool) -> Result<(File, PathBuf), String> {
    let profile = harw_home::active_profile_name(home);
    let path = harw_home::profile_dir(home, &profile)
        .map_err(|error| error.to_string())?
        .join("mcps");
    let relative = path
        .strip_prefix(home)
        .map_err(|_| "invalid profile directory")?;
    let open = || -> std::io::Result<File> {
        let mut directory = File::from(harw_fsutil::open_dir_nofollow(home)?);
        harw_fsutil::ensure_owned_directory(&directory)?;
        for component in relative.iter() {
            if create {
                harw_fsutil::mkdir_at(directory.as_fd(), Path::new(component), 0o700)?;
            }
            directory = harw_fsutil::open_dir_at(directory.as_fd(), Path::new(component))?;
            harw_fsutil::ensure_owned_directory(&directory)?;
        }
        Ok(directory)
    };
    let directory = open().map_err(|_| "trusted MCP profile directory unavailable".to_owned())?;
    Ok((directory, path.join(CONFIG_NAME)))
}

fn read_config(directory: &File, name: &str) -> Result<String, String> {
    let file = harw_fsutil::open_beneath(
        directory.as_fd(),
        Path::new(name),
        harw_fsutil::OpenMode::read_only(),
    )
    .map_err(|_| "Cloudflare MCP configuration unavailable".to_owned())?;
    let metadata = file.metadata().map_err(|_| "invalid MCP configuration")?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o022 != 0
        || metadata.uid()
            != directory
                .metadata()
                .map_err(|_| "invalid MCP profile")?
                .uid()
    {
        return Err("untrusted MCP configuration".into());
    }
    let mut result = String::new();
    file.take(65537)
        .read_to_string(&mut result)
        .map_err(|_| "invalid MCP configuration")?;
    if result.len() > 65536 {
        return Err("MCP configuration too large".into());
    }
    Ok(result)
}

fn ensure_cloudflare_name(server: &str) -> Result<(), String> {
    if matches!(server, "cloudflare" | "cloudflare-api") {
        Ok(())
    } else {
        Err(format!(
            "unbekannter MCP-Server '{server}'; unterstützt wird 'cloudflare'"
        ))
    }
}

/// One configured server as the guided setup shows it. No `Debug` and no
/// `Serialize`: command, arguments, URL and credential stay out of it.
pub(crate) struct ServerView {
    pub(crate) name: String,
    pub(crate) enabled: bool,
    pub(crate) transport: McpTransportToml,
    pub(crate) tools: Vec<String>,
    pub(crate) has_credential_reference: bool,
    pub(crate) program: Option<String>,
    /// Over the bytes of the file.
    pub(crate) digest: ContentDigest,
    /// Over the same file with only `enabled` set.
    pub(crate) enabled_digest: ContentDigest,
}

/// Whether the entry names everything its transport needs. No connection,
/// no name resolution, no credential lookup.
pub(crate) fn is_complete(config: &McpServerToml) -> bool {
    match config.transport {
        McpTransportToml::Stdio => {
            config
                .command
                .as_deref()
                .is_some_and(|command| !command.trim().is_empty())
                && config.url.is_none()
                && config.auth.is_none()
        }
        McpTransportToml::StreamableHttp => {
            config.command.is_none()
                && config.args.is_empty()
                && config
                    .url
                    .as_deref()
                    .is_some_and(|url| harw_mcp_client::endpoint_host(url, false).is_ok())
        }
    }
}

// The file name, its unchanged text and the parsed entry. The name may
// occur in no other file, because the profile keeps one entry per name.
fn server_entry(directory: &File, name: &str) -> Result<(String, String, McpServerToml), String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
    {
        return Err(ENTRY.into());
    }
    let parse = |file: &str| -> Result<(String, McpServerToml), String> {
        let raw = read_config(directory, file).map_err(|_| ENTRY)?;
        let config = toml::from_str(&raw).map_err(|_| ENTRY)?;
        Ok((raw, config))
    };
    let file = format!("{name}.toml");
    let (raw, config) = parse(&file)?;
    if config.name != name || !is_complete(&config) {
        return Err(ENTRY.into());
    }
    for other in harw_fsutil::read_dir_names(directory.as_fd()).map_err(|_| ENTRY)? {
        let Some(other) = other.to_str() else {
            continue;
        };
        if other != file && other.ends_with(".toml") && parse(other)?.1.name == name {
            return Err(ENTRY.into());
        }
    }
    Ok((file, raw, config))
}

// The same edit as `ConfigWriter::set_value`, so that the reviewed result
// can be compared before anything is locked or written.
fn enabled_document(raw: &str) -> Result<String, String> {
    let mut document: toml_edit::DocumentMut = raw.parse().map_err(|_| ENTRY)?;
    let mut value = toml_edit::value(true);
    let table = document.as_table_mut();
    if let Some(old) = table.get_mut("enabled") {
        let decor = old.as_value().ok_or(ENTRY)?.decor().clone();
        *value.as_value_mut().ok_or(ENTRY)?.decor_mut() = decor;
        *old = value;
    } else {
        table.insert("enabled", value);
    }
    Ok(document.to_string())
}

/// Reads one server of the active profile. Writes and connects nothing.
pub(crate) fn setup_server(home: &Path, name: &str) -> Result<ServerView, String> {
    let (directory, _) = config_directory(home, false).map_err(|_| ENTRY)?;
    let (_, raw, config) = server_entry(&directory, name)?;
    Ok(ServerView {
        digest: ContentDigest::of(raw.as_bytes()),
        enabled_digest: if config.enabled {
            ContentDigest::of(raw.as_bytes())
        } else {
            ContentDigest::of(enabled_document(&raw)?.as_bytes())
        },
        name: config.name,
        enabled: config.enabled,
        transport: config.transport,
        tools: config.tools,
        has_credential_reference: config.auth.is_some(),
        program: config.command,
    })
}

/// Sets only `enabled` in the reviewed file. Comments and all other fields
/// stay, and a file changed since the review is left alone.
pub(crate) fn enable_server(
    home: &Path,
    name: &str,
    expected: ContentDigest,
) -> Result<(), String> {
    let (directory, path) = config_directory(home, false).map_err(|_| ENTRY)?;
    let (file, raw, config) = server_entry(&directory, name)?;
    if ContentDigest::of(raw.as_bytes()) != expected || config.enabled {
        return Err(ENTRY_CHANGED.into());
    }
    check_sidecars(&directory, &file)?;
    let mut writer =
        ConfigWriter::open_locked(&path.with_file_name(&file)).map_err(|_| ENTRY_CHANGED)?;
    if writer.document() != raw {
        return Err(ENTRY_CHANGED.into());
    }
    writer
        .set_value("enabled", toml_edit::value(true))
        .map_err(|_| ENTRY_CHANGED)?;
    let rendered = writer.document();
    let candidate: McpServerToml = toml::from_str(&rendered).map_err(|_| ENTRY_CHANGED)?;
    let wanted = McpServerToml {
        enabled: true,
        ..config
    };
    if rendered != enabled_document(&raw)?
        || serde_json::to_value(&candidate).map_err(|_| ENTRY_CHANGED)?
            != serde_json::to_value(&wanted).map_err(|_| ENTRY_CHANGED)?
    {
        return Err(ENTRY_CHANGED.into());
    }
    check_sidecars(&directory, &file)?;
    if server_entry(&directory, name)?.1 != raw {
        return Err(ENTRY_CHANGED.into());
    }
    match writer.save_with_outcome().map_err(|_| ENTRY_CHANGED)? {
        ConfigSaveOutcome::Committed => Ok(()),
        ConfigSaveOutcome::DurabilityUncertain(_) => {
            Err("MCP-Eintrag nicht sicher synchronisiert. Aktuellen Stand prüfen.".into())
        }
    }
}

// The writer owns the lock and the backups next to the file. A link placed
// there beforehand must not become a write destination.
fn check_sidecars(directory: &File, file: &str) -> Result<(), String> {
    let lock = format!("{file}.lock");
    let backup = format!("{file}.bak.");
    for name in harw_fsutil::read_dir_names(directory.as_fd()).map_err(|_| ENTRY_CHANGED)? {
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == lock || name.starts_with(&backup) {
            read_config(directory, name).map_err(|_| ENTRY_CHANGED)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use std::os::unix::fs::symlink;

    #[test]
    fn setup_and_check_confine_the_selected_config_without_following_links() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("fixture home"))?;
        let (directory, path) = config_directory(home.path(), true).map_err(ctx("profile"))?;
        let other = home.path().join("unrelated");
        std::fs::write(&other, CLOUDFLARE_CONFIG).map_err(ctx("outside config"))?;
        symlink(&other, &path).map_err(ctx("symlink"))?;
        assert!(read_config(&directory, CONFIG_NAME).is_err());
        assert!(check(home.path(), "cloudflare").is_err());
        std::fs::remove_file(&path).map_err(ctx("remove link"))?;
        std::fs::write(&path, "name = \"cloudflare-api\"\nenabled = true\ntransport = \"streamable_http\"\nurl = \"https://other.invalid/mcp\"\n")
            .map_err(ctx("changed endpoint"))?;
        assert!(check(home.path(), "cloudflare").is_err());
        Ok(())
    }
}
