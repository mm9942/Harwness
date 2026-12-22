//! `harw-oauth` — Setup-Token-/OAuth-PKCE-Flow und Token-Store für Claude,
//! sowie ein eigenständiger Refresh-Mechanismus für die ChatGPT-/Codex-Login.
//!
//! ## Verantwortung
//! Diese Crate besitzt den **Paste-basierten** PKCE-Setup-Token-Flow gegen
//! Anthropic (Claude), das Ableiten der PKCE-Challenge, den Token-Exchange und
//! das sichere Ablegen des Tokens als 0600-Datei mit `SecretRef`. Sie kennt
//! keine CLI und keinen Terminal-Code — das ist Aufgabe von `harw-cli`.
//!
//! Zusätzlich übernimmt sie den **proaktiven/reaktiven Refresh** der
//! ChatGPT-/Codex-OAuth-Tokens in `~/.codex/auth.json` (Modul
//! [`codex_refresh`]) — bisher besaß nur die Codex-CLI diesen Flow; `harw`
//! erneuert das kurzlebige Access-Token nun selbst, statt auf ein rechtzeitig
//! erneuertes externes Token zu warten.
//!
//! ## Schlüssel-Typen
//! - [`PkcePair`] / [`generate_pkce`] / [`challenge_from_verifier`] — PKCE.
//! - [`authorize_url`] / [`split_callback`] / [`exchange_code`] — Anthropic-Flow.
//! - [`save_token`] — Token-Store (0600) → [`harw_config::SecretRef`].
//! - [`refresh_codex_tokens`] / [`jwt_needs_refresh`] / [`jwt_exp_unix_seconds`]
//!   — Codex-/ChatGPT-Token-Refresh.
//! - [`OAuthError`] — handgeschriebener Fehlertyp (kein `anyhow`/`thiserror`).
//!
//! ## Nebenläufigkeit
//! PKCE- und Store-Funktionen sind zustandslos. [`exchange_code`] ist `async`
//! und treibt genau eine HTTP-Anfrage. [`refresh_codex_tokens`] ist `async`
//! und serialisiert parallele Refreshes über einen OS-Advisory-Lock neben der
//! Credential-Datei (siehe [`codex_refresh`]-Moduldokumentation). Es treibt
//! höchstens eine per Timeout begrenzte HTTP-Anfrage; keine nur dann, wenn ein
//! anderer Lock-Halter das Access-Token rotiert hat, während dieser Aufruf auf
//! den Lock wartete.
//!
//! ## Sicherheit
//! Tokens tragen `secrecy::SecretString` und werden nur beim Schreiben in die
//! 0600-Datei bzw. beim Setzen des Auth-Headers offengelegt — nie geloggt.
//! Token-, Device- und Refresh-Anfragen gehen nur an `https` oder an `http`
//! auf einem Loopback-Host und folgen keinem Redirect.
//!
//! # Examples
//! ```rust,no_run
//! use harw_oauth::{generate_pkce, authorize_url};
//! let pkce = generate_pkce();
//! let url = authorize_url(&pkce.challenge, "state-123");
//! println!("Öffne im Browser: {url}");
//! ```

#![forbid(unsafe_code)]

#[cfg(unix)]
pub mod chatgpt_plan;
mod codex_refresh;
mod endpoint;
mod error;
mod flow;
#[cfg(unix)]
pub mod oidc_login;
mod pkce;
mod store;

pub use codex_refresh::{
    RefreshedCodexTokens, jwt_exp_unix_seconds, jwt_needs_refresh, refresh_codex_tokens,
};
pub use error::{OAuthError, OAuthResult};
pub use flow::{authorize_url, client_id, exchange_code, redirect_uri, scopes, split_callback};
pub use pkce::{PkcePair, challenge_from_verifier, generate_pkce};
pub use store::save_token;

// Test-Fehlertyp (Bible R087/R165/R182), nur für Tests.
#[cfg(test)]
mod test_support;
