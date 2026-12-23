//! Interaktiver, fail-closed Telegram-Setup- und Pairing-Flow.
//!
//! Der Bot-Token wird nie persistiert: die Channel-Konfiguration enthält nur
//! `env:HARW_TELEGRAM_BOT_TOKEN`. Pairing akzeptiert nur eine frische,
//! einmalige lokale Pairing-Referenz und bindet sie an die Telegram-ID der
//! Nachricht, die den Code tatsächlich gesendet hat.
//!
//! Wichtig: `harw connect --channel telegram --pair <Code>` liest die
//! Bot-Updates selbst per `getUpdates`. Solange der Gateway denselben Bot per
//! Long-Poll abfragt, dürfen beide nicht gleichzeitig laufen — Telegram
//! liefert jedes Update nur an einen Abrufer aus (parallele Abfragen enden
//! mit `409 Conflict` bzw. der Gateway „verbraucht“ die `/pair`-Nachricht).
//! Vor dem Pairing daher den Gateway stoppen oder das Pairing über den
//! laufenden Gateway (`security.allow_unpinned_pairing`) abwickeln.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use harw_channel::PairingStore;
use harw_config::{ChannelFileToml, SecretRef, TelegramChannelToml};
use harw_types::{ChannelId, PeerId, TenantId};
use jiff::Timestamp;
use serde::Deserialize;

const TOKEN_ENV: &str = "HARW_TELEGRAM_BOT_TOKEN";
const CHANNEL_ID: &str = "telegram:default";
const TENANT: &str = "default";
const PAIR_PREFIX: &str = "/pair ";
/// Gesamtfrist einer Telegram-Anfrage samt Antwort.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

pub fn run(home: &Path, channel: &str, pair_code: Option<&str>) -> Result<(), String> {
    if channel != "telegram" {
        return Err(format!(
            "unbekannter Channel {channel:?}; derzeit wird nur 'telegram' unterstützt"
        ));
    }
    crate::home::ensure_home(home).map_err(|error| error.to_string())?;
    if let Some(code) = pair_code {
        pair(home, code)
    } else {
        setup(home)
    }
}

fn setup(home: &Path) -> Result<(), String> {
    let token = token_from_environment()?;
    let bot = telegram_get_me(&token)?;
    let path = channel_path(home)?;
    if path.exists() {
        return Err(format!(
            "Telegram ist bereits konfiguriert ({}). Zum Pairing sende dem Bot '/pair <Code>' und führe 'harw connect --channel telegram --pair <Code>' aus.",
            path.display()
        ));
    }

    let channel = TelegramChannelToml {
        id: CHANNEL_ID.to_owned(),
        tenant_binding: TENANT.to_owned(),
        bot_token_ref: format!("env:{TOKEN_ENV}")
            .parse()
            .map_err(|e: harw_config::ConfigError| e.to_string())?,
        transport: "long_poll".to_owned(),
        // Bis zum Pairing ist der Gateway bewusst nicht startbar.
        enabled: false,
        transport_webhook: None,
        groups: Default::default(),
        topics: Default::default(),
        security: Default::default(),
        rate_limit: Default::default(),
        attachments: Default::default(),
        commands: Default::default(),
        workspaces: Vec::new(),
    };
    let mut document = ChannelFileToml::default();
    document.channel.telegram.push(channel);
    write_channel(&path, document)?;

    let code = issue_code(home)?;
    println!(
        "Telegram-Bot @{} wurde verifiziert.",
        bot.username.as_deref().unwrap_or("unbekannt")
    );
    println!("Telegram ist vorbereitet, aber noch deaktiviert.");
    println!("1. Schreibe dem Bot genau: {PAIR_PREFIX}{code}");
    println!("2. Führe danach aus: harw connect --channel telegram --pair {code}");
    println!(
        "Der Code ist einmalig und läuft nach kurzer Zeit ab. Der Bot-Token bleibt ausschließlich in ${TOKEN_ENV}."
    );
    Ok(())
}

fn pair(home: &Path, code: &str) -> Result<(), String> {
    let path = channel_path(home)?;
    let mut document = load_channel(&path)?;
    let binding = document.channel.telegram.iter_mut().find(|entry| entry.id == CHANNEL_ID)
        .ok_or_else(|| "keine Telegram-Standardbindung gefunden; zuerst 'harw connect --channel telegram' ausführen".to_owned())?;
    let token = resolve_token_ref(&binding.bot_token_ref)?;
    let peer = find_pair_message(&token, code)?;

    let store = PairingStore::new(&profile_dir(home)?.join("channel-state").join("pairing"));
    let channel: ChannelId = CHANNEL_ID
        .parse()
        .map_err(|_| "interne ungültige Channel-ID".to_owned())?;
    let peer_id: PeerId = peer
        .to_string()
        .parse()
        .map_err(|_| "ungültige Telegram-Peer-ID".to_owned())?;
    store
        .redeem_once(&channel, code, &peer_id, Timestamp::now())
        .map_err(|error| format!("Pairing wurde nicht übernommen: {error}"))?;

    if !binding.security.pinned_identities.contains(&peer) {
        binding.security.pinned_identities.push(peer);
    }
    binding.enabled = true;
    write_channel(&path, document)?;
    println!("Telegram-ID {peer} wurde gepairt und angepinnt. Starte jetzt: harw gateway");
    Ok(())
}

fn issue_code(home: &Path) -> Result<String, String> {
    let mut entropy = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut entropy))
        .map_err(|_| {
            "sicherer Zufall für den Pairing-Code konnte nicht gelesen werden".to_owned()
        })?;
    let store = PairingStore::new(&profile_dir(home)?.join("channel-state").join("pairing"));
    let channel: ChannelId = CHANNEL_ID
        .parse()
        .map_err(|_| "interne ungültige Channel-ID".to_owned())?;
    let tenant: TenantId = TENANT
        .parse()
        .map_err(|_| "interne ungültige Tenant-ID".to_owned())?;
    store
        .issue_code(&channel, &tenant, &entropy, Timestamp::now())
        .map_err(|error| format!("Pairing-Code konnte nicht angelegt werden: {error}"))
}

fn profile_dir(home: &Path) -> Result<PathBuf, String> {
    harw_home::profile_dir(home, &harw_home::active_profile_name(home))
        .map_err(|error| error.to_string())
}
fn channel_path(home: &Path) -> Result<PathBuf, String> {
    Ok(profile_dir(home)?.join("channels").join("telegram.toml"))
}
fn load_channel(path: &Path) -> Result<ChannelFileToml, String> {
    let source = fs::read_to_string(path).map_err(|_| {
        format!(
            "Channel-Datei {} konnte nicht gelesen werden",
            path.display()
        )
    })?;
    toml::from_str(&source).map_err(|error| {
        format!(
            "Channel-Datei ist ungültig: {}",
            harw_config::ConfigError::toml_reason(&source, error.span(), error.message())
        )
    })
}
fn write_channel(path: &Path, document: ChannelFileToml) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| "Channel-Pfad hat kein Elternverzeichnis".to_owned())?;
    fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let rendered = toml::to_string_pretty(&document).map_err(|error| error.to_string())?;
    fs::write(path, rendered)
        .map_err(|error| format!("Channel-Konfiguration konnte nicht geschrieben werden: {error}"))
}
fn token_from_environment() -> Result<String, String> {
    std::env::var(TOKEN_ENV).ok().filter(|value| !value.trim().is_empty()).ok_or_else(|| format!("{TOKEN_ENV} ist nicht gesetzt. Setze den BotFather-Token vor dem Setup als Umgebungsvariable; Tokens werden nicht in Konfigurationen gespeichert."))
}
fn resolve_token_ref(reference: &SecretRef) -> Result<String, String> {
    match reference {
        SecretRef::Env(name) => std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .ok_or_else(|| format!("Telegram-Token aus env:{name} ist nicht verfügbar")),
        _ => Err("Telegram-Setup unterstützt ausschließlich env:-Token-Referenzen".to_owned()),
    }
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    ok: bool,
    /// Fehlt bei einer Ablehnung.
    result: Option<T>,
    error_code: Option<i64>,
}
#[derive(Deserialize)]
struct Bot {
    username: Option<String>,
}
#[derive(Deserialize)]
struct Update {
    message: Option<Message>,
}
#[derive(Deserialize)]
struct Message {
    text: Option<String>,
    chat: Chat,
    from: Option<User>,
}
#[derive(Deserialize)]
struct Chat {
    id: i64,
}
#[derive(Deserialize)]
struct User {
    id: i64,
}

fn telegram_get_me(token: &str) -> Result<Bot, String> {
    telegram_request(token, "getMe", None)
}
fn find_pair_message(token: &str, code: &str) -> Result<i64, String> {
    let updates: Vec<Update> = telegram_request(
        token,
        "getUpdates",
        Some("timeout=0&allowed_updates=%5B%22message%22%5D"),
    )?;
    let expected = format!("{PAIR_PREFIX}{code}");
    updates.into_iter().rev().find_map(|update| {
        let message = update.message?;
        (message.text.as_deref() == Some(expected.as_str()) && message.from.as_ref().is_some_and(|user| user.id == message.chat.id)).then_some(message.chat.id)
    }).ok_or_else(|| format!("keine private Telegram-Nachricht mit {expected:?} gefunden. Sende sie dem Bot und wiederhole den Befehl; der Gateway darf während des Pairings nicht pollen."))
}
fn telegram_request<T: for<'de> Deserialize<'de>>(
    token: &str,
    method: &str,
    query: Option<&str>,
) -> Result<T, String> {
    let url = match query {
        Some(query) => format!("https://api.telegram.org/bot{token}/{method}?{query}"),
        None => format!("https://api.telegram.org/bot{token}/{method}"),
    };
    fetch(&url, REQUEST_TIMEOUT)
}

/// Ruft `url` ab und liefert das `result` der Telegram-Antwort.
///
/// `url` enthält den Bot-Token, und ein `reqwest::Error` nennt die URL: er darf
/// in keiner Form in eine Meldung, siehe [`request_failure`].
fn fetch<T: for<'de> Deserialize<'de>>(url: &str, timeout: Duration) -> Result<T, String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Telegram-Laufzeit konnte nicht erzeugt werden: {error}"))?;
    let not_reached = |error: &reqwest::Error| {
        format!(
            "Telegram API konnte nicht erreicht werden: {}",
            request_failure(error)
        )
    };
    let payload = runtime.block_on(async {
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| not_reached(&error))?;
        let response = client
            .get(url)
            .send()
            .await
            .map_err(|error| not_reached(&error))?;
        let status = response.status().as_u16();
        response.json::<ApiResponse<T>>().await.map_err(|error| {
            // Eine Frist, die beim Lesen abläuft, gilt reqwest auch als `decode`.
            if error.is_decode() && !error.is_timeout() {
                format!("ungültige Antwort von Telegram (HTTP {status})")
            } else {
                not_reached(&error)
            }
        })
    })?;
    accept(payload)
}

/// Fester Text zur Ursache, ohne die URL und damit ohne den Bot-Token.
fn request_failure(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "Zeitüberschreitung"
    } else if error.is_connect() {
        "keine Verbindung (Netz, DNS, TLS oder Proxy)"
    } else {
        "Übertragungsfehler"
    }
}

/// Trennt eine Ablehnung von einer unbrauchbaren Antwort. Telegrams
/// `description` ist fremder Text und wird nicht ausgegeben.
fn accept<T>(payload: ApiResponse<T>) -> Result<T, String> {
    if payload.ok {
        return payload
            .result
            .ok_or_else(|| "ungültige Antwort von Telegram".to_owned());
    }
    Err(match payload.error_code {
        Some(code @ (401 | 404)) => format!("Telegram hat den Bot-Token abgelehnt (Code {code})"),
        Some(409) => "ein anderer Prozess fragt diesen Bot bereits ab (Code 409); \
                      stoppe zuerst den Gateway"
            .to_owned(),
        Some(code) => format!("Telegram API hat die Anfrage abgelehnt (Code {code})"),
        None => "Telegram API hat die Anfrage abgelehnt".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn answer(json: &str) -> Result<Result<Option<String>, String>, serde_json::Error> {
        let payload: ApiResponse<Bot> = serde_json::from_str(json)?;
        Ok(accept(payload).map(|bot| bot.username))
    }

    #[test]
    fn a_refusal_names_its_cause_but_not_the_description() -> TestResult {
        assert_eq!(
            answer(r#"{"ok":true,"result":{"username":"demo_bot"}}"#)?,
            Ok(Some("demo_bot".to_owned()))
        );
        assert_eq!(
            answer(r#"{"ok":true}"#)?,
            Err("ungültige Antwort von Telegram".to_owned())
        );
        for (json, expected) in [
            (
                r#"{"ok":false,"error_code":401,"description":"FREMD"}"#,
                "Bot-Token abgelehnt (Code 401)",
            ),
            (
                r#"{"ok":false,"error_code":409,"description":"FREMD"}"#,
                "stoppe zuerst den Gateway",
            ),
            (
                r#"{"ok":false,"error_code":429,"description":"FREMD"}"#,
                "Anfrage abgelehnt (Code 429)",
            ),
            (
                r#"{"ok":false,"description":"FREMD"}"#,
                "Telegram API hat die Anfrage abgelehnt",
            ),
        ] {
            let Err(message) = answer(json)? else {
                return Err(format!("Ablehnung erwartet: {json}").into());
            };
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("FREMD"), "{message}");
        }
        Ok(())
    }

    #[test]
    fn a_silent_server_times_out_without_naming_the_token() -> TestResult {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/botSECRET/getMe", listener.local_addr()?);
        let Err(message) = fetch::<Bot>(&url, Duration::from_millis(200)) else {
            return Err("Zeitüberschreitung erwartet".into());
        };
        assert!(message.contains("Zeitüberschreitung"), "{message}");
        assert!(!message.contains("SECRET"), "{message}");
        Ok(())
    }

    #[test]
    fn a_closed_port_is_an_error_without_the_token() -> TestResult {
        let address = TcpListener::bind("127.0.0.1:0")?.local_addr()?;
        let url = format!("http://{address}/botSECRET/getMe");
        let Err(message) = fetch::<Bot>(&url, Duration::from_secs(5)) else {
            return Err("Verbindungsfehler erwartet".into());
        };
        assert!(message.contains("nicht erreicht"), "{message}");
        assert!(!message.contains("SECRET"), "{message}");
        Ok(())
    }
}
