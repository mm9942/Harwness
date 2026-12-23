//! Local MCP credential resolution at the composition boundary.
//!
//! Config only carries a [`harw_config::SecretRef`]. This module is the first
//! runtime consumer: supported local references are resolved here and every
//! unsupported backend fails closed rather than turning a reference into an
//! accidental plaintext credential.

use std::path::Path;

use harw_config::SecretRef;
use harw_provider_http::SecretResolver;
use secrecy::ExposeSecret as _;

#[derive(Debug, harw_macros::HarwError)]
pub enum McpCredentialError {
    #[msg("MCP credential environment variable '{name}' is not set")]
    MissingEnvironment { name: String },
    #[msg("MCP credential '{reference}' resolved to an empty value")]
    EmptyCredential { reference: String },
    #[msg(
        "MCP credential must be a private regular file below the selected home secrets directory"
    )]
    FileRead,
    #[msg("invalid MCP bearer credential")]
    InvalidCredential,
    #[msg("MCP credential backend is not available: {reference}")]
    UnsupportedReference { reference: String },
    #[msg("MCP keyring credential reference must be service/account: {reference}")]
    InvalidKeyringReference { reference: String },
    #[msg("could not access MCP keyring credential '{reference}'")]
    KeyringAccess { reference: String },
    #[msg("could not resolve MCP credential '{reference}': {reason}")]
    SecretResolution { reference: String, reason: String },
}

/// Resolves a local MCP credential, optionally using a sealed-secret resolver.
///
/// `secrets:` references fail closed when no resolver is injected.
pub fn resolve_mcp_credential_with_resolver(
    reference: &SecretRef,
    resolver: Option<&dyn SecretResolver>,
) -> Result<Vec<u8>, McpCredentialError> {
    resolve_mcp_credential_for_home(None, reference, resolver)
}

/// File credentials always need a trusted home. Unlike inference adapters,
/// an MCP login never inherits an external CLI credential exception.
pub fn resolve_mcp_credential_for_home(
    home: Option<&Path>,
    reference: &SecretRef,
    resolver: Option<&dyn SecretResolver>,
) -> Result<Vec<u8>, McpCredentialError> {
    let reference_string = match reference {
        SecretRef::File(_) | SecretRef::FileJson { .. } => "file:<redacted>".to_owned(),
        _ => reference.as_ref_string(),
    };
    let value = match reference {
        SecretRef::Env(name) => std::env::var(name)
            .map_err(|_| McpCredentialError::MissingEnvironment { name: name.clone() })?,
        SecretRef::File(_) | SecretRef::FileJson { .. } => {
            harw_provider_http::resolve_local_credential_file(home, reference)
                .map_err(|_| McpCredentialError::FileRead)?
                .expose_secret()
                .to_owned()
        }
        SecretRef::Secrets(name) => resolver
            .ok_or_else(|| McpCredentialError::UnsupportedReference {
                reference: reference_string.clone(),
            })?
            .resolve(name)
            .map_err(|_| McpCredentialError::SecretResolution {
                reference: reference_string.clone(),
                reason: "sealed secret resolver unavailable".to_owned(),
            })?
            .expose_secret()
            .to_owned(),
        SecretRef::Keyring(keyring_reference) => {
            let (service, account) =
                parse_keyring_reference(keyring_reference).ok_or_else(|| {
                    McpCredentialError::InvalidKeyringReference {
                        reference: reference_string.clone(),
                    }
                })?;
            let entry = keyring::Entry::new(service, account).map_err(|_| {
                McpCredentialError::KeyringAccess {
                    reference: reference_string.clone(),
                }
            })?;
            entry
                .get_password()
                .map_err(|_| McpCredentialError::KeyringAccess {
                    reference: reference_string.clone(),
                })?
        }
    };
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(McpCredentialError::EmptyCredential {
            reference: reference_string,
        });
    }
    if trimmed.len() > 8192 || !trimmed.as_bytes().iter().all(u8::is_ascii_graphic) {
        return Err(McpCredentialError::InvalidCredential);
    }
    Ok(trimmed.as_bytes().to_vec())
}

fn parse_keyring_reference(reference: &str) -> Option<(&str, &str)> {
    let (service, account) = reference.split_once('/')?;
    (!service.is_empty() && !account.is_empty() && !account.contains('/'))
        .then_some((service, account))
}

/// Resolves MCP credentials without a sealed-secret resolver.
///
/// This compatibility wrapper preserves the fail-closed behavior for
/// `secrets:` references.
// Vorgesehener Aufrufer: `harw doctor` (main.rs, fn `doctor`), sobald die
// Konfigurationsprüfung credential_ref-Auflösung ohne Secret-Store abdeckt.
#[allow(dead_code)]
pub fn resolve_mcp_credential(reference: &SecretRef) -> Result<Vec<u8>, McpCredentialError> {
    resolve_mcp_credential_with_resolver(reference, None)
}

#[cfg(test)]
mod tests {
    use harw_config::SecretRef;
    use harw_provider_http::SecretResolver;
    use secrecy::{ExposeSecret as _, SecretString};

    use crate::test_support::{TestError, TestResult, ctx};

    use super::{
        McpCredentialError, parse_keyring_reference, resolve_mcp_credential,
        resolve_mcp_credential_with_resolver,
    };

    struct FakeSecretResolver {
        result: Result<SecretString, String>,
    }

    impl SecretResolver for FakeSecretResolver {
        fn resolve(&self, _reference: &str) -> Result<SecretString, String> {
            match &self.result {
                Ok(secret) => Ok(SecretString::new(secret.expose_secret().to_owned().into())),
                Err(reason) => Err(reason.clone()),
            }
        }
    }

    #[test]
    fn injected_resolver_resolves_and_trims_sealed_secret() -> TestResult {
        let resolver = FakeSecretResolver {
            result: Ok(SecretString::new("  sealed-mcp-token\n".into())),
        };

        let credential = resolve_mcp_credential_with_resolver(
            &SecretRef::Secrets("tenant/mcp-token".to_owned()),
            Some(&resolver),
        )
        .map_err(ctx(
            "injected resolver should resolve a sealed MCP credential",
        ))?;

        assert_eq!(credential, b"sealed-mcp-token");
        Ok(())
    }

    #[test]
    fn secrets_reference_without_resolver_is_rejected() -> TestResult {
        let Err(error) = resolve_mcp_credential(&SecretRef::Secrets("tenant/mcp-token".to_owned()))
        else {
            return Err(TestError::Unexpected(
                "secrets references must fail closed without a resolver".into(),
            ));
        };

        assert!(matches!(
            error,
            McpCredentialError::UnsupportedReference { .. }
        ));
        Ok(())
    }

    #[test]
    fn resolver_failure_keeps_safe_diagnostic_without_secret_value() -> TestResult {
        let secret = "must-not-appear-in-error";
        let resolver = FakeSecretResolver {
            result: Err(format!("sealed secret resolver unavailable {secret}")),
        };

        let Err(error) = resolve_mcp_credential_with_resolver(
            &SecretRef::Secrets("tenant/mcp-token".to_owned()),
            Some(&resolver),
        ) else {
            return Err(TestError::Unexpected(
                "resolver failures must reject the MCP credential".into(),
            ));
        };

        let diagnostic = error.to_string();
        assert!(matches!(error, McpCredentialError::SecretResolution { .. }));
        assert!(diagnostic.contains("sealed secret resolver unavailable"));
        assert!(!diagnostic.contains(secret));
        Ok(())
    }

    #[test]
    fn empty_sealed_secret_is_rejected_after_trimming() -> TestResult {
        let resolver = FakeSecretResolver {
            result: Ok(SecretString::new(" \t\n ".into())),
        };

        let Err(error) = resolve_mcp_credential_with_resolver(
            &SecretRef::Secrets("tenant/mcp-token".to_owned()),
            Some(&resolver),
        ) else {
            return Err(TestError::Unexpected(
                "empty sealed credentials must be rejected".into(),
            ));
        };

        assert!(matches!(error, McpCredentialError::EmptyCredential { .. }));
        Ok(())
    }

    #[test]
    fn rejects_bearer_controls_and_arbitrary_file_paths() -> TestResult {
        let resolver = FakeSecretResolver {
            result: Ok(SecretString::new("one\r\ntwo".into())),
        };
        assert!(matches!(
            resolve_mcp_credential_with_resolver(
                &SecretRef::Secrets("mcp".to_owned()),
                Some(&resolver),
            ),
            Err(McpCredentialError::InvalidCredential)
        ));
        let home = tempfile::tempdir().map_err(ctx("fixture home"))?;
        let path = home.path().join("unrelated");
        std::fs::write(&path, "unrelated-fixture").map_err(ctx("fixture file"))?;
        let reference = SecretRef::File(path.display().to_string());
        assert!(
            super::resolve_mcp_credential_for_home(Some(home.path()), &reference, None).is_err()
        );
        assert!(resolve_mcp_credential(&reference).is_err());
        Ok(())
    }

    #[test]
    fn keyring_reference_parses_exact_service_and_account() {
        assert_eq!(
            parse_keyring_reference("harwness/mcp-token"),
            Some(("harwness", "mcp-token"))
        );
    }

    #[test]
    fn keyring_reference_rejects_missing_or_ambiguous_parts() {
        for reference in [
            "",
            "service",
            "/account",
            "service/",
            "service/account/extra",
        ] {
            assert_eq!(
                parse_keyring_reference(reference),
                None,
                "reference {reference:?} should be rejected"
            );
        }
    }

    #[test]
    fn invalid_keyring_reference_fails_before_os_keyring_access() -> TestResult {
        let Err(error) =
            resolve_mcp_credential(&SecretRef::Keyring("service/account/extra".to_owned()))
        else {
            return Err(TestError::Unexpected(
                "ambiguous keyring references must be rejected".into(),
            ));
        };

        assert!(matches!(
            error,
            McpCredentialError::InvalidKeyringReference { .. }
        ));
        Ok(())
    }
}
