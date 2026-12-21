//! Local Owner review of one exact, sanitized conversation avatar.

use std::{io::Read, path::PathBuf};

use harw_fsutil::{OpenMode, open_nofollow};
use harw_session_host::{
    HostError,
    uia_catalog::{MAX_AVATAR_INPUT_BYTES, PersonalAvatar},
};
use harw_types::{ContentDigest, DeviceId, PermissionTier};
use serde_json::json;

use crate::{
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::{Target, active_device},
};

const INVALID: &str =
    "Bitte die Personal-UIA-Instanz, die Owner-Berechtigung und das Bild erneut prüfen.";
const FORMAT: &str = "Nur lokale PNGs bis 128 × 128 Pixel, 8-Bit-RGB oder RGBA ohne Interlacing, höchstens 256 KiB Eingabe und 64 KiB nach Bereinigung.";

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Registriertes Owner-Gerät mit Freigaberecht.
    #[arg(long)]
    device: String,
    /// Exakte Instanz-ID aus der Einrichtung.
    #[arg(long)]
    instance: String,
    /// Lokale, statische PNG-Datei bis 128 × 128 Pixel.
    #[arg(long, required_unless_present = "clear", conflicts_with = "clear")]
    png: Option<PathBuf>,
    /// Bild entfernen und Initialen verwenden.
    #[arg(long)]
    clear: bool,
    /// Bestätigung der angezeigten Vorschau.
    #[arg(long)]
    confirm: Option<String>,
}

fn proposal(args: &Args) -> Result<Option<PersonalAvatar>, String> {
    let path = match (&args.png, args.clear) {
        (None, true) => return Ok(None),
        (Some(path), false) => path,
        _ => return Err(FORMAT.into()),
    };
    let file = open_nofollow(path, OpenMode::read_only()).map_err(|_| FORMAT)?;
    let meta = file.metadata().map_err(|_| FORMAT)?;
    if !meta.is_file() || meta.len() > MAX_AVATAR_INPUT_BYTES as u64 {
        return Err(FORMAT.into());
    }
    let mut bytes = Vec::new();
    file.take(MAX_AVATAR_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| FORMAT)?;
    if bytes.len() as u64 != meta.len() {
        return Err(FORMAT.into());
    }
    PersonalAvatar::from_png(&bytes)
        .map(Some)
        .map_err(|_| FORMAT.into())
}

pub(crate) fn run(global: &GlobalArgs, args: Args) -> Result<(), String> {
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(args.device.as_str()).map_err(|_| INVALID)?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| INVALID)?;
    let target = runtime.block_on(Target::open(&home, &device, Some(&args.instance)))?;
    if global
        .profile
        .as_ref()
        .is_some_and(|p| p != target.profile_name())
    {
        return Err(INVALID.into());
    }
    let selected = proposal(&args)?;
    let proposed = selected.as_ref().map(PersonalAvatar::digest);
    let bytes = selected.as_ref().map_or(0, PersonalAvatar::size);
    let (version, review) = target
        .with_current_catalog(|catalog, record| {
            let member = target.member();
            let authority = active_device(target.remote_dir(), member)?;
            if authority.tier != PermissionTier::Owner
                || !authority.approve_optin
                || harw_home::active_profile_name(&home) != target.profile_name()
            {
                return Err(HostError::Revoked);
            }
            record.require_active()?;
            let previous = catalog.avatar_state(record)?;
            let payload = serde_json::to_vec(&(
                "harw.inbox.avatar.v1",
                target.profile_name(),
                record,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
                previous,
                proposed,
            ))
            .map_err(|_| HostError::Revoked)?;
            let review = ContentDigest::of(&payload).to_string();
            let version = match &args.confirm {
                None => previous.0,
                Some(proof) if *proof == review => {
                    catalog.set_avatar(record, previous, selected.as_ref())?
                }
                Some(_) => return Err(HostError::Revoked),
            };
            Ok((version, review))
        })
        .map_err(|_| INVALID)?;
    let mut text = format!(
        "UIA {} · Gerät {} · Bildrevision {version}\n",
        args.instance.escape_default(),
        args.device.escape_default()
    );
    match proposed {
        Some(digest) => text.push_str(&format!("Bereinigtes PNG · {bytes} Bytes · {digest}\nFreigegeben für Geräte mit Leserecht für dieses Gespräch.")),
        None => text.push_str("Bild entfernen. Geräte zeigen wieder die Initialen."),
    }
    if args.confirm.is_none() {
        text.push_str(&format!(
            "\nZum Übernehmen erneut mit --confirm {review} ausführen."
        ));
    } else {
        text.push_str("\nGespeichert.");
    }
    Printer::new(global.output()).value(&text, json!({
        "instance":args.instance, "device":args.device, "avatar_revision":version, "digest":proposed,
        "bytes":bytes, "applied":args.confirm.is_some(), "confirmation":args.confirm.is_none().then_some(review),
    }))
}
