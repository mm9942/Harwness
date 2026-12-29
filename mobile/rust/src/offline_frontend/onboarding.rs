//! Immutable, build-owned release for the public first-run introduction.
//! No runtime path, network, model, user-supplied manifest or signing key.
use std::cell::Cell;

use harw_frontend_ir::{Span, Tag, bundle::required::Obligation};
use serde::Deserialize;

use super::{Approved, ContentDigest, Contract, Identity, Owner, Receipt, Review, Stamp,
    Syntax, Target, Verdict, compiler_revision, digest, publish, render};

const BUILD_PIN: Option<&str> = option_env!("HARW_ONBOARDING_RELEASE");
const BUILD_MANIFEST: Option<&str> = option_env!("HARW_ONBOARDING_MANIFEST");
const BUILD_SIGNATURE: Option<&str> = option_env!("HARW_ONBOARDING_SIGNATURE");
use harw_node_transport::{ML_DSA_65_PUBLIC_KEY_LEN, ML_DSA_65_SIGNATURE_LEN};

// Changing this public trust root requires a reviewed source revision. No
// package, environment variable or FFI call can enroll a publisher.
type PublisherKey = [u8; ML_DSA_65_PUBLIC_KEY_LEN];
const REVIEWED_PUBLIC_KEY: Option<&PublisherKey> = None;
const DOMAIN: &[u8] = b"dev.harw.mobile.first_run.onboarding_intro.release.v1\0";
const MAX_MANIFEST: usize = 64 * 1024;
const PREFIX: &str = "export default (<p><Text id=\"onboarding_intro\">";
const SUFFIX: &str = "</Text></p>);";

const _: () = match (BUILD_PIN, BUILD_MANIFEST, BUILD_SIGNATURE) {
    (None, None, None) => (),
    (Some(pin), Some(manifest), Some(signature)) => {
        assert!(REVIEWED_PUBLIC_KEY.is_some(), "missing reviewed onboarding publisher");
        assert!(signature.len() == 2 * ML_DSA_65_SIGNATURE_LEN);
        assert!(pin.len() == 64 && !manifest.is_empty() && manifest.len() <= MAX_MANIFEST);
        let mut i = 0;
        while i < 64 {
            let ch = pin.as_bytes()[i];
            assert!(ch.is_ascii_digit() || (ch >= b'a' && ch <= b'f'));
            i += 1;
        }
    }
    _ => panic!("onboarding release requires pin, manifest and detached signature"),
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum IntroAdmission {
    NotInstalled,
    Unavailable,
    Verified,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    schema: u32,
    compiler: ContentDigest,
    checker: ContentDigest,
    en: Entry,
    de: Entry,
    es: Entry,
    fr: Entry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    source: String,
    source_digest: ContentDigest,
    source_revision: u64,
    generated_revision: u64,
    policy: ContentDigest,
    profile: ContentDigest,
    case_ref: ContentDigest,
    expected_payload: String,
    envelope_hex: String,
    receipt: Check,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Check {
    checker: ContentDigest,
    profile: ContentDigest,
    artifact: ContentDigest,
    case_ref: ContentDigest,
    verdict: String,
}

// The approved release is immutable for the lifetime of the installed app.
// Keep the verified candidate local until the consumer accepts the same bytes.
struct IntroOwner<'a> {
    source: &'a str,
    payload: &'a [u8],
    obligation: Obligation<'a>,
    stamp: Stamp,
    receipt: Receipt,
    envelope: &'a [u8],
    published: Cell<bool>,
}

impl Owner for IntroOwner<'_> {
    fn approved(&self) -> Option<Approved<'_>> {
        Some(Approved {
            review: Review {
                contract: Contract {
                    identity: self.stamp.identity,
                    obligations: std::slice::from_ref(&self.obligation),
                },
                original: self.source,
                expected_payload: self.payload,
            },
            stamp: self.stamp,
            receipts: std::slice::from_ref(&self.receipt),
        })
    }

    fn publish_if_current(&self, stamp: Stamp, envelope: &[u8]) -> bool {
        stamp == self.stamp && self.envelope == envelope && !self.published.replace(true)
    }

    fn render_if_current(&self, stamp: Stamp, target: Target, envelope: &[u8]) -> bool {
        self.published.replace(false) && target == Target::Html && stamp == self.stamp
            && envelope == self.envelope && digest(envelope) == stamp.artifact
    }
}

fn admission(
    pin: Option<&str>, manifest: Option<&str>, app_pin: &str, locale: &str, resource: &str,
) -> IntroAdmission {
    use IntroAdmission::*;
    let (pin, manifest) = match (pin, manifest) {
        (None, None) if app_pin.is_empty() => return NotInstalled,
        (Some(pin), Some(manifest)) if pin == app_pin && manifest.len() <= MAX_MANIFEST =>
            (pin, manifest),
        _ => return Unavailable,
    };
    // Authenticate the entire release before interpreting even its locale.
    if ContentDigest::of(manifest.as_bytes()).to_string() != pin || resource.len() > 4096 {
        return Unavailable;
    }
    let Ok(release) = serde_json::from_str::<Release>(manifest) else { return Unavailable };
    if release.schema != 1 || release.compiler.as_bytes() != &compiler_revision() {
        return Unavailable;
    }
    let entries = [("en", &release.en), ("de", &release.de),
        ("fr", &release.fr), ("es", &release.es)];
    let mut selected = false;
    let mut seen = std::collections::BTreeSet::new();
    for (language, entry) in entries {
        let Some(text) = entry.source.strip_prefix(PREFIX)
            .and_then(|body| body.strip_suffix(SUFFIX)) else { return Unavailable };
        if text.trim().is_empty() || text.len() > 4096
            || !seen.insert(*entry.case_ref.as_bytes())
            || entry.source_revision == 0 || entry.generated_revision == 0
            || entry.policy != release.en.policy
            || verify_entry(&release, entry, language, text) != Verified
        {
            return Unavailable;
        }
        if locale == language {
            selected = resource == text;
        }
    }
    if selected { Verified } else { Unavailable }
}

fn verify_entry(release: &Release, entry: &Entry, locale: &str, resource: &str) -> IntroAdmission {
    use IntroAdmission::*;
    let source = format!("{PREFIX}{resource}{SUFFIX}");
    if entry.source != source || entry.expected_payload != format!("<p>{resource}</p>")
        || entry.receipt.verdict != "accepted" || entry.receipt.profile != entry.profile
        || entry.receipt.checker != release.checker || entry.receipt.case_ref != entry.case_ref
    {
        return Unavailable;
    }
    let Ok(envelope) = hex::decode(&entry.envelope_hex) else { return Unavailable };
    let identity = Identity {
        profile: *entry.profile.as_bytes(),
        scope: digest(format!("dev.harw.mobile.first_run.onboarding_intro.v1/{locale}").as_bytes()),
        policy: *entry.policy.as_bytes(),
        source_digest: *entry.source_digest.as_bytes(),
        source_revision: entry.source_revision,
        generated_revision: entry.generated_revision,
        syntax: Syntax::Jsx, target: Target::Html,
    };
    let stamp = Stamp {
        identity,
        compiler: *release.compiler.as_bytes(),
        artifact: *entry.receipt.artifact.as_bytes(),
        checker: *release.checker.as_bytes(),
    };
    let obligation = Obligation {
        slot_key: "onboarding_intro",
        value_span: Span { start: PREFIX.len(), end: PREFIX.len() + resource.len() },
        parent: Tag::Paragraph,
        case_ref: *entry.case_ref.as_bytes(),
    };
    let owner = IntroOwner {
        source: &entry.source,
        payload: entry.expected_payload.as_bytes(),
        obligation, stamp,
        receipt: Receipt {
            stamp,
            case_ref: *entry.receipt.case_ref.as_bytes(),
            verdict: Verdict::Accepted,
        },
        envelope: &envelope,
        published: Cell::new(false),
    };
    let declaration = Contract { identity, obligations: std::slice::from_ref(&obligation) };
    if publish(&owner, &source, Some(&declaration)).is_err() || render(&owner, &envelope).is_err() {
        return Unavailable;
    }
    Verified
}

fn signed_admission(
    root: Option<&PublisherKey>, signature: Option<&str>,
    pin: Option<&str>, manifest: Option<&str>, app_pin: &str, locale: &str, resource: &str,
) -> IntroAdmission {
    use aws_lc_rs::signature::{ML_DSA_65, UnparsedPublicKey};
    use IntroAdmission::*;
    if pin.is_none() && manifest.is_none() && signature.is_none() && app_pin.is_empty() {
        return NotInstalled;
    }
    let (Some(key), Some(proof), Some(bytes), Some(expected)) = (root, signature, manifest, pin)
        else { return Unavailable };
    if expected != app_pin || bytes.is_empty() || bytes.len() > MAX_MANIFEST
        || proof.len() != ML_DSA_65_SIGNATURE_LEN * 2
        || proof.as_bytes().iter().any(u8::is_ascii_uppercase)
    {
        return Unavailable;
    }
    let Ok(proof) = hex::decode(proof) else { return Unavailable };
    let message = [DOMAIN, bytes.as_bytes()].concat();
    if UnparsedPublicKey::new(&ML_DSA_65, key.as_slice()).verify(&message, &proof).is_err() {
        return Unavailable;
    }
    admission(pin, manifest, app_pin, locale, resource)
}

/// The Compose caller draws only this exact immutable string. The approved
/// manifest and pin never come from the caller or the package being checked.
#[uniffi::export]
pub fn check_onboarding_intro(
    app_pin: String,
    locale: String,
    resource: String,
) -> IntroAdmission {
    signed_admission(REVIEWED_PUBLIC_KEY, BUILD_SIGNATURE, BUILD_PIN, BUILD_MANIFEST,
        &app_pin, &locale, &resource)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::offline_frontend::profile_reference;
    use harw_frontend_ir::bundle::required;
    use serde_json::{Value, json};

    // Synthetic release-channel input for this unit only. The FFI entry
    // point accepts neither a manifest nor an override of the native pin.
    fn entry(locale: &str, text: &str) -> Value {
        let source = format!("{PREFIX}{text}{SUFFIX}");
        let payload = format!("<p>{text}</p>");
        let cases = [Obligation {
            slot_key: "onboarding_intro",
            value_span: Span { start: PREFIX.len(), end: PREFIX.len() + text.len() },
            parent: Tag::Paragraph,
            case_ref: digest(locale.as_bytes()),
        }];
        let identity = Identity {
            profile: [0; 32],
            scope: digest(format!("dev.harw.mobile.first_run.onboarding_intro.v1/{locale}").as_bytes()),
            policy: [7; 32],
            source_digest: digest(source.as_bytes()),
            source_revision: 12,
            generated_revision: 29,
            syntax: Syntax::Jsx,
            target: Target::Html,
        };
        let mut review = Review {
            contract: Contract { identity, obligations: &cases },
            original: &source,
            expected_payload: payload.as_bytes(),
        };
        let profile = profile_reference(&review, compiler_revision());
        review.contract.identity.profile = profile;
        let bytes = required::compile(&source, Some(&review.contract), &review).unwrap();
        json!({
            "source": source, "source_digest": hex::encode(identity.source_digest),
            "source_revision": 12, "generated_revision": 29,
            "policy": hex::encode(identity.policy), "profile": hex::encode(profile),
            "case_ref": hex::encode(cases[0].case_ref),
            "expected_payload": payload, "envelope_hex": hex::encode(bytes.as_bytes()),
            "receipt": {
                "checker": hex::encode([9u8; 32]), "artifact": hex::encode(digest(bytes.as_bytes())),
                "profile": hex::encode(profile), "case_ref": hex::encode(cases[0].case_ref),
                "verdict": "accepted",
            },
        })
    }

    fn manifest() -> Value {
        json!({
            "schema": 1, "compiler": hex::encode(compiler_revision()), "checker": hex::encode([9u8; 32]),
            "en": entry("en", "Welcome"), "de": entry("de", "Grüße"),
            "es": entry("es", "Hola"), "fr": entry("fr", "Bonjour"),
        })
    }

    #[test]
    fn approved_intro_binds_exact_resource_and_both_build_pins() {
        use IntroAdmission::*;
        let bytes = manifest().to_string();
        let pin = hex::encode(digest(bytes.as_bytes()));
        for (locale, text) in [("en", "Welcome"), ("de", "Grüße"), ("es", "Hola"), ("fr", "Bonjour")] {
            assert_eq!(admission(Some(&pin), Some(&bytes), &pin, locale, text), Verified);
        }
        assert_eq!(admission(None, None, "", "en", "Welcome"), NotInstalled);
        assert_eq!(admission(None, None, &pin, "en", "Welcome"), Unavailable);
        assert_eq!(admission(Some(&pin), None, &pin, "en", "Welcome"), Unavailable);
        assert_eq!(admission(None, Some(&bytes), &pin, "en", "Welcome"), Unavailable);
        assert_eq!(admission(Some(&pin), Some(&bytes), "", "en", "Welcome"), Unavailable);
        assert_eq!(admission(Some(&pin), Some(&bytes), &pin, "en", "Changed"), Unavailable);
        assert_eq!(admission(Some(&pin), Some(&bytes), &pin, "it", "Welcome"), Unavailable);
        let altered = format!("{bytes} ");
        assert_eq!(admission(Some(&pin), Some(&altered), &pin, "en", "Welcome"), Unavailable);
    }

    #[test]
    fn malformed_or_replayed_release_never_draws_intro() {
        let baseline = manifest();
        for (path, replacement) in [
            ("/schema", json!(2)),
            ("/de", Value::Null),
            ("/en", baseline["de"].clone()),
            ("/compiler", json!(hex::encode([1u8; 32]))),
            ("/en/source", json!("foreign")),
            ("/en/source_digest", json!(hex::encode([1u8; 32]))),
            ("/en/source_revision", json!(13)),
            ("/en/generated_revision", json!(30)),
            ("/en/policy", json!(hex::encode([1u8; 32]))),
            ("/en/expected_payload", json!("<p>changed</p>")),
            ("/en/envelope_hex", baseline["de"]["envelope_hex"].clone()),
            ("/en/receipt/artifact", baseline["fr"]["receipt"]["artifact"].clone()),
            ("/en/receipt/profile", baseline["es"]["receipt"]["profile"].clone()),
            ("/en/receipt/case_ref", baseline["de"]["case_ref"].clone()),
            ("/en/receipt/checker", json!(hex::encode([1u8; 32]))),
            ("/en/receipt/verdict", json!("rejected")),
            ("/en/receipt/verdict", json!("abstained")),
        ] {
            let mut changed = baseline.clone();
            *changed.pointer_mut(path).unwrap() = replacement;
            let bytes = changed.to_string();
            // Even a correctly pinned manifest cannot bypass compiler checks.
            let pin = hex::encode(digest(bytes.as_bytes()));
            assert_eq!(admission(Some(&pin), Some(&bytes), &pin, "en", "Welcome"),
                IntroAdmission::Unavailable, "{path}");
        }
    }
    #[test]
    fn release_cannot_enroll_itself_or_swap_an_unselected_locale() {
        use aws_lc_rs::signature::{KeyPair, PqdsaKeyPair, ML_DSA_65_SIGNING};
        use IntroAdmission::*;
        let author = PqdsaKeyPair::from_seed(&ML_DSA_65_SIGNING, &[37; 32]).unwrap();
        let key: [u8; ML_DSA_65_PUBLIC_KEY_LEN] = author.public_key().as_ref().try_into().unwrap();
        let mut data = manifest();
        let original = data.to_string();
        let sign = |bytes: &str| {
            let mut proof = vec![0; ML_DSA_65_SIGNATURE_LEN];
            let len = author.sign(&[DOMAIN, bytes.as_bytes()].concat(), &mut proof).unwrap();
            hex::encode(&proof[..len])
        };
        let proof = sign(&original);
        let check = |root: Option<&PublisherKey>, sig: Option<&str>, bytes: &str| {
            let pin = hex::encode(digest(bytes.as_bytes()));
            signed_admission(root, sig, Some(&pin), Some(bytes), &pin, "en", "Welcome")
        };
        assert_eq!(check(Some(&key), Some(&proof), &original), Verified);
        assert_eq!(check(None, Some(&proof), &original), Unavailable);
        assert_eq!(check(Some(&key), None, &original), Unavailable);
        assert_eq!(check(Some(&key), Some(&proof), &format!("{original} ")), Unavailable);
        data["de"]["receipt"]["verdict"] = json!("abstain");
        let changed = data.to_string();
        assert_eq!(check(Some(&key), Some(&sign(&changed)), &changed), Unavailable);
        assert_eq!(signed_admission(None, None, None, None, "", "en", "Welcome"), NotInstalled);
    }

}
