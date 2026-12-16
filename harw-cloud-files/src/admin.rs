//! Local account administration. The network browse API has no policy mutations.
use crate::boundary::{Account, denied, owner_root_uid, unprivileged_uid};
use crate::browse::root_identity;
use crate::policy::{Export, Policy, Recipient, Revoke, valid_identity};
use clap::{Args, Parser, Subcommand};
use std::{
    fs, io,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};

#[derive(Parser)]
#[command(
    name = "harw-cloud-files",
    about = "Manage this Linux account's read-only Cloud Files exports"
)]
struct Cli {
    /// Owner-private policy directory. Must match the listener's cloud-files-v1 directory.
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Local node ID configured on the Onion listener.
    #[arg(long, global = true)]
    source: Option<String>,
    /// Explicitly administer /root publication, restricted by the gateway to Owner devices.
    #[arg(long, global = true)]
    owner_root: bool,
    #[command(subcommand)]
    command: Action,
}
#[derive(Args)]
struct Share {
    /// Tenant of every selected recipient.
    #[arg(long)]
    tenant: String,
    /// Enrolled device ID and its full BLAKE3 public-key fingerprint. Repeat per device.
    #[arg(long, required = true, value_name = "DEVICE=64_HEX_DIGITS")]
    recipient: Vec<String>,
    /// Apply this preview. Replaces this export's complete recipient set.
    #[arg(long)]
    confirm: bool,
}
#[derive(Subcommand)]
enum Action {
    /// Create an empty policy for this source identity.
    Init,
    /// Preview or share Home for selected devices.
    ShareDevice(Share),
    /// Preview or grant a separate, read-only filesystem root to selected Owner devices.
    ShareFilesystem(Share),
    /// Preview or share one selected folder within the publisher account's Home.
    ShareFolder {
        #[arg(long)]
        path: PathBuf,
        #[arg(long)]
        label: String,
        #[command(flatten)]
        share: Share,
    },
    /// List managed exports, including recipient devices and disabled scopes.
    List,
    /// Read recent source-local audit events.
    Audit,
    /// Withdraw Home and preserve independently selected folder grants.
    DisableHome,
    RevokeExport {
        #[arg(long)]
        export: String,
    },
    RevokeGrant {
        #[arg(long)]
        export: String,
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        device: String,
    },
    RevokeDevice {
        #[arg(long)]
        tenant: String,
        #[arg(long)]
        device: String,
    },
    RevokeAll,
}
pub fn run_admin() -> io::Result<()> {
    let args = Cli::parse();
    let state = args
        .state_dir
        .ok_or_else(|| io::Error::other("--state-dir is required"))?;
    let source = args
        .source
        .ok_or_else(|| io::Error::other("--source is required"))?;
    if !state.is_absolute() || !valid_identity(&source) {
        return Err(denied());
    }
    if args.owner_root {
        owner_root_uid()?;
    } else {
        unprivileged_uid()?;
    }
    let account = || {
        if args.owner_root {
            Account::owner_root(&state)
        } else {
            Account::current(&state)
        }
    };
    if matches!(args.command, Action::Init) {
        // Probe strict confinement before creating the initially empty store.
        root_identity(&account()?.open_root(Path::new(""))?)?;
        if !state.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&state)?;
        }
        Policy::initialize(&state, &source)?;
        println!("Initialized empty Cloud Files policy for {source}.");
        return Ok(());
    }
    let policy = Policy::open(&state, &source)?;
    match args.command {
        Action::Init => unreachable!(),
        Action::ShareDevice(share) => publish(&account()?, &policy, &source, None, "Home", &share),
        Action::ShareFilesystem(share) => {
            let filesystem = account()?.owner_filesystem()?;
            publish(&filesystem, &policy, &source, None, "Filesystem", &share)
        }
        Action::ShareFolder { path, label, share } => {
            publish(&account()?, &policy, &source, Some(&path), &label, &share)
        }
        Action::List | Action::Audit => {
            let rows = if matches!(args.command, Action::List) {
                policy.admin_list()?
            } else {
                policy.audit_list()?
            };
            for row in rows {
                println!("{row}");
            }
            Ok(())
        }
        Action::DisableHome => policy.revoke(Revoke::Home),
        Action::RevokeExport { export } => policy.revoke(Revoke::Export(&export)),
        Action::RevokeGrant {
            export,
            tenant,
            device,
        } => policy.revoke(Revoke::Grant {
            export: &export,
            tenant: &tenant,
            device: &device,
        }),
        Action::RevokeDevice { tenant, device } => policy.revoke(Revoke::Device {
            tenant: &tenant,
            device: &device,
        }),
        Action::RevokeAll => policy.revoke(Revoke::All),
    }
}

fn publish(
    account: &Account,
    policy: &Policy,
    source: &str,
    folder: Option<&Path>,
    label: &str,
    selection: &Share,
) -> io::Result<()> {
    if !valid_identity(&selection.tenant) || selection.recipient.len() > 64 {
        return Err(denied());
    }
    if !crate::policy::valid_label(label) {
        return Err(io::Error::other("invalid export label"));
    }
    let rel = match folder {
        None => Path::new(""),
        Some(path) => {
            let r = path.strip_prefix(&account.home).map_err(|_| denied())?;
            if r.components()
                .all(|c| matches!(c, std::path::Component::CurDir))
            {
                return Err(io::Error::other("select Home with share-device"));
            }
            r
        }
    };
    // Directory spellings such as Documents//Guides and Documents/./Guides
    // must select the same persisted export. Parent components remain denied.
    let normalized: PathBuf = rel.components().collect();
    let rel = normalized.as_path();
    let selected = account.open_root(rel)?;
    let filesystem = account.home == Path::new("/");
    let e = Export {
        id: String::new(),
        label: label.into(),
        relative: if filesystem {
            account.home.clone()
        } else {
            rel.into()
        },
        identity: root_identity(&selected)?,
        generation: String::new(),
    };
    let mut recipients = Vec::new();
    for selection_item in &selection.recipient {
        let (device, digest) = selection_item.split_once('=').ok_or_else(denied)?;
        let mut fingerprint = [0; 32];
        hex::decode_to_slice(digest, &mut fingerprint)
            .map_err(|_| io::Error::other("expected a full 64-digit public-key fingerprint"))?;
        if !valid_identity(device)
            || fingerprint == [0; 32]
            || recipients.iter().any(|r: &Recipient| r.device == device)
        {
            return Err(denied());
        }
        recipients.push(Recipient {
            tenant: selection.tenant.clone(),
            device: device.into(),
            fingerprint,
        });
    }
    println!(
        "Read-only {} export {label:?} on {source}",
        if filesystem {
            "filesystem"
        } else if folder.is_none() {
            "Home"
        } else {
            "folder"
        }
    );
    println!("Selected root {:?}", account.home.join(rel));
    println!(
        "Recipients in tenant {} (replaces previous grants)",
        selection.tenant
    );
    for r in &recipients {
        println!("  {} {}", r.device, hex::encode(r.fingerprint));
    }
    println!(
        "Scope excludes private Harw state, configuration directories, known credential names, symlinks, mounts and multiply linked files."
    );
    println!("Ordinary documents can contain secrets. Recipients can retain completed copies.");
    if selection.confirm {
        println!("Enabled export {}", policy.share(&e, &recipients)?);
    } else {
        println!("Preview only. Repeat with --confirm to publish.");
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn confirm_preview(args: &[&str]) -> io::Result<bool> {
        let mut input = vec!["harw-cloud-files"];
        input.extend_from_slice(args);
        input.extend(["--tenant", "t", "--recipient", "phone=fixture"]);
        let cli = Cli::try_parse_from(input).map_err(io::Error::other)?;
        match cli.command {
            Action::ShareDevice(share) | Action::ShareFolder { share, .. } => Ok(share.confirm),
            _ => Err(denied()),
        }
    }
    #[test]
    fn publish_commands_require_explicit_confirmation() {
        assert!(confirm_preview(&["share-device"]).is_ok_and(|v| !v));
        assert!(
            confirm_preview(&[
                "share-folder",
                "--path",
                "/home/u/Documents",
                "--label",
                "Documents",
                "--confirm"
            ])
            .is_ok_and(|v| v)
        );
    }
}
