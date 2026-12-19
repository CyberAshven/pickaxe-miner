//! Which releases install by themselves (docs/updates.md).
//!
//! A GitHub release alone is not trusted: the account that publishes them
//! was used to push malicious code in 2026, so whoever holds it can publish
//! a release too.
//!
//! When offline minisign keys are compiled into `TRUSTED_KEYS`, a release is
//! trusted only when its checksum file (`SHA256SUMS.txt`) carries a valid
//! minisign signature (`SHA256SUMS.txt.minisig`) from one of those keys
//! (never downgrading to keyless). Otherwise, when `PICKAXE_SIGSTORE` is
//! configured, Pickaxe verifies `SHA256SUMS.txt.sigstore.json` against
//! Sigstore's embedded production trusted root and enforces the GitHub Actions
//! workflow OIDC identity, repository ID, owner ID, allowed refs and
//! `github-hosted` runner claims. The archive must then match the checksum
//! the verified checksum file gives.
//!
//! Without any trust policy configured, or without a valid signature on a
//! release, Pickaxe still checks for releases and shows them, but installs
//! one only when asked, after saying it is unsigned and why.

use sigstore_verify::trust_root::{TrustedRoot, SIGSTORE_PRODUCTION_TRUSTED_ROOT};
use sigstore_verify::types::{Artifact, Bundle, SignatureContent};
use sigstore_verify::{Error as SigstoreError, SubjectAltName, VerificationPolicy, Verifier};
use std::sync::OnceLock;

/// Minisign public keys whose signatures Pickaxe trusts: the second line of
/// `minisign.pub` (it starts with `RW`), one string per key. Non-empty:
/// offline minisign is required and never downgrades to keyless Sigstore.
pub const TRUSTED_KEYS: &[&str] = &[];

/// The same for P2Pool's releases (`p2pool::release`), when they publish a
/// signed `SHA256SUMS`. Empty: P2Pool installs as before, checked against
/// its published SHA-256 only, and shows as unsigned.
pub const P2POOL_TRUSTED_KEYS: &[&str] = &[];

/// Policy for keyless Sigstore/Cosign verification over a release checksum
/// file (`SHA256SUMS.txt.sigstore.json`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SigstorePolicy {
    pub oidc_issuer: &'static str,
    pub repository_uri: &'static str,
    pub repository_id: &'static str,
    pub owner_id: &'static str,
    pub workflow_path: &'static str,
    pub allowed_refs: &'static [&'static str],
}

/// Keyless Sigstore/Cosign verification policy for Pickaxe's own GitHub
/// release workflow (`release.yml` on GitHub-hosted runners).
pub const PICKAXE_SIGSTORE: Option<SigstorePolicy> = Some(SigstorePolicy {
    oidc_issuer: "https://token.actions.githubusercontent.com",
    repository_uri: "https://github.com/CyberAshven/pickaxe-miner",
    repository_id: "1378762437",
    owner_id: "130158492",
    workflow_path: ".github/workflows/release.yml",
    allowed_refs: &["refs/heads/master"],
});

/// Keyless Sigstore/Cosign policy for P2Pool's releases (`p2pool::release`).
pub const P2POOL_SIGSTORE: Option<SigstorePolicy> = Some(SigstorePolicy {
    oidc_issuer: "https://token.actions.githubusercontent.com",
    repository_uri: "https://github.com/CyberAshven/BitcoinCash-p2poolv2",
    repository_id: "1492386698",
    owner_id: "130158492",
    workflow_path: ".github/workflows/release-sign.yml",
    allowed_refs: &["refs/heads/main"],
});

/// The checksum file a release publishes beside its archives, and the
/// older name it may have.
pub const SUMS_NAMES: [&str; 2] = ["SHA256SUMS.txt", "SHA256SUMS"];

/// The minisign signature file for a checksum file.
pub fn signature_name(sums: &str) -> String {
    format!("{sums}.minisig")
}

/// The Sigstore/Cosign bundle file for a checksum file.
pub fn bundle_name(sums: &str) -> String {
    format!("{sums}.sigstore.json")
}

/// Whether this build trusts any key or Sigstore workflow for Pickaxe's
/// releases.
pub fn has_key() -> bool {
    !TRUSTED_KEYS.is_empty() || PICKAXE_SIGSTORE.is_some()
}

/// Whether this build trusts any key or Sigstore workflow for P2Pool's
/// releases.
pub fn p2pool_has_key() -> bool {
    !P2POOL_TRUSTED_KEYS.is_empty() || P2POOL_SIGSTORE.is_some()
}

/// What a release's signature says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trust {
    /// Signed by one of the trusted minisign keys (the start of the key, to
    /// tell keys apart).
    Signed {
        key: String,
    },
    /// Signed by a trusted keyless Sigstore/Cosign bundle (the signing
    /// certificate's SAN identity).
    SignedSigstore {
        identity: String,
    },
    Unsigned(Unsigned),
}

impl Trust {
    pub fn is_signed(&self) -> bool {
        matches!(self, Self::Signed { .. } | Self::SignedSigstore { .. })
    }

    /// One short word or phrase for status lines.
    pub fn label(&self) -> &'static str {
        match self {
            Self::Signed { .. } => "signed",
            Self::SignedSigstore { .. } => "signed (Sigstore)",
            Self::Unsigned(_) => "unsigned",
        }
    }
}

/// Why a release counts as unsigned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsigned {
    /// This build has no key or workflow policy to check a signature with.
    NoKey,
    /// The release publishes no signature file.
    NoSignature,
    /// The signature is from a key this build does not trust.
    UnknownKey,
    /// The Sigstore certificate is valid, but does not match the expected
    /// release workflow identity or runner claims.
    UntrustedIdentity,
    /// The signature does not match the checksum file: the file was changed
    /// after it was signed, or the signature was made for another file.
    BadSignature,
    /// The signature file could not be decoded.
    Unreadable,
}

impl Unsigned {
    /// Why, in a sentence a person can act on.
    pub fn why(&self) -> &'static str {
        match self {
            Self::NoKey => {
                "this build has no signing key or release workflow to check this release with, \
                 so it cannot tell a release the owner made from one anyone with access to the \
                 GitHub account could publish"
            }
            Self::NoSignature => {
                "the release has no signature from the signing key or release workflow this build \
                 trusts, so it cannot be told from an unverified upload"
            }
            Self::UnknownKey => "the release is signed with a key this build does not trust",
            Self::UntrustedIdentity => {
                "the release's Sigstore certificate is not from the release workflow this build \
                 trusts on GitHub-hosted runners"
            }
            Self::BadSignature => {
                "the release's signature does not match its checksum file: the file was changed \
                 after it was signed"
            }
            Self::Unreadable => "the release's signature file is not a readable signature",
        }
    }
}

/// Checks `signature` (a `.minisig` file's text) over `sums` against
/// `keys`. Only minisign's default, pre-hashed signatures count.
pub fn verify(sums: &[u8], signature: Option<&str>, keys: &[&str]) -> Trust {
    use minisign_verify::{Error, PublicKey, Signature};
    if keys.is_empty() {
        return Trust::Unsigned(Unsigned::NoKey);
    }
    let Some(signature) = signature else {
        return Trust::Unsigned(Unsigned::NoSignature);
    };
    let Ok(signature) = Signature::decode(signature) else {
        return Trust::Unsigned(Unsigned::Unreadable);
    };
    let mut why = Unsigned::UnknownKey;
    for key in keys {
        // A key that does not decode trusts nothing.
        let Ok(public) = PublicKey::from_base64(key.trim()) else {
            continue;
        };
        match public.verify(sums, &signature, false) {
            Ok(()) => {
                return Trust::Signed {
                    key: key.trim().chars().take(12).collect(),
                }
            }
            Err(Error::UnexpectedKeyId) => {}
            Err(_) => why = Unsigned::BadSignature,
        }
    }
    Trust::Unsigned(why)
}

fn production_verifier() -> Result<&'static Verifier, &'static str> {
    static VERIFIER: OnceLock<Result<Verifier, String>> = OnceLock::new();
    VERIFIER
        .get_or_init(|| {
            let root = TrustedRoot::from_json(SIGSTORE_PRODUCTION_TRUSTED_ROOT)
                .map_err(|error| error.to_string())?;
            Verifier::new(&root).map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(String::as_str)
}

/// Verifies `bundle_json` (`SHA256SUMS.txt.sigstore.json`) over `sums`
/// against Sigstore's embedded production trusted root and `policy`. Only
/// detached blob message signatures are accepted.
pub fn verify_sigstore(
    sums: &[u8],
    bundle_json: Option<&str>,
    tag: &str,
    policy: &SigstorePolicy,
) -> Trust {
    let Some(bundle_json) = bundle_json else {
        return Trust::Unsigned(Unsigned::NoSignature);
    };
    let Ok(bundle) = Bundle::from_json(bundle_json) else {
        return Trust::Unsigned(Unsigned::Unreadable);
    };
    if !matches!(bundle.content, SignatureContent::MessageSignature(_)) {
        return Trust::Unsigned(Unsigned::BadSignature);
    }
    verify_bundle_with_policy(sums, &bundle, tag, policy)
}

fn verify_bundle_with_policy<'a>(
    artifact: impl Into<Artifact<'a>>,
    bundle: &Bundle,
    tag: &str,
    policy: &SigstorePolicy,
) -> Trust {
    let Ok(verifier) = production_verifier() else {
        return Trust::Unsigned(Unsigned::BadSignature);
    };
    let verification_policy = VerificationPolicy::any_identity().require_issuer(policy.oidc_issuer);
    let result = match verifier.verify(artifact, bundle, &verification_policy) {
        Ok(result) => result,
        Err(SigstoreError::IssuerMismatch { .. } | SigstoreError::IdentityMismatch { .. }) => {
            return Trust::Unsigned(Unsigned::UntrustedIdentity);
        }
        Err(_) => return Trust::Unsigned(Unsigned::BadSignature),
    };
    if !(result.certificate_verified() && result.sct_verified() && result.tlog_verified()) {
        return Trust::Unsigned(Unsigned::BadSignature);
    }
    if result.issuer() != Some(policy.oidc_issuer) {
        return Trust::Unsigned(Unsigned::UntrustedIdentity);
    }
    let Some(cert) = result.certificate() else {
        return Trust::Unsigned(Unsigned::UntrustedIdentity);
    };
    let Some(SubjectAltName::Uri(san)) = result.identity() else {
        return Trust::Unsigned(Unsigned::UntrustedIdentity);
    };
    let tag_ref = format!("refs/tags/{tag}");
    let matched_ref = std::iter::once(tag_ref.as_str())
        .chain(policy.allowed_refs.iter().copied())
        .find(|git_ref| {
            let expected = format!(
                "{}/{}@{git_ref}",
                policy.repository_uri, policy.workflow_path
            );
            san == &expected
        });
    let Some(matched_ref) = matched_ref else {
        return Trust::Unsigned(Unsigned::UntrustedIdentity);
    };
    let claims = &cert.ci_claims;
    if claims.build_signer_uri.as_deref() != Some(san.as_str())
        || claims.runner_environment.as_deref() != Some("github-hosted")
        || claims.source_repository_uri.as_deref() != Some(policy.repository_uri)
        || claims.source_repository_identifier.as_deref() != Some(policy.repository_id)
        || claims.source_repository_owner_identifier.as_deref() != Some(policy.owner_id)
        || claims.source_repository_ref.as_deref() != Some(matched_ref)
    {
        return Trust::Unsigned(Unsigned::UntrustedIdentity);
    }
    Trust::SignedSigstore {
        identity: san.clone(),
    }
}

/// Checks a release checksum file: compiled-in offline minisign keys take
/// precedence and never downgrade to keyless Sigstore; otherwise Sigstore is
/// checked when `sigstore` is configured.
pub fn verify_release(
    sums: &[u8],
    minisig: Option<&str>,
    sigstore_bundle: Option<&str>,
    tag: &str,
    minisign_keys: &[&str],
    sigstore: Option<&SigstorePolicy>,
) -> Trust {
    if !minisign_keys.is_empty() {
        return verify(sums, minisig, minisign_keys);
    }
    if let Some(policy) = sigstore {
        return verify_sigstore(sums, sigstore_bundle, tag, policy);
    }
    Trust::Unsigned(Unsigned::NoKey)
}

/// The SHA-256 a checksum file (`sha256sum` output: `HEX  NAME` or
/// `HEX *NAME` per line) gives for the file named exactly `asset`.
pub fn sums_entry(sums: &str, asset: &str) -> Result<[u8; 32], String> {
    let mut found = None;
    for line in sums.lines() {
        let Some((hex_text, name)) = line.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let name = name.trim_start();
        let name = name.strip_prefix('*').unwrap_or(name);
        if name != asset {
            continue;
        }
        if found.is_some() {
            return Err(format!("the checksum file names {asset} twice"));
        }
        let bytes = hex::decode(hex_text).map_err(|_| format!("bad SHA-256 for {asset}"))?;
        found = Some(<[u8; 32]>::try_from(bytes).map_err(|_| format!("bad SHA-256 for {asset}"))?);
    }
    found.ok_or_else(|| format!("the checksum file names no {asset}"))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    // Minisign's published test vectors (minisign-verify's own tests): the
    // key below signed the four bytes `test`, pre-hashed. Only public data;
    // no secret key exists in this repository.
    pub(crate) const KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";
    pub(crate) const SIGNED: &[u8] = b"test";
    pub(crate) const SIGNATURE: &str = "untrusted comment: signature from minisign secret key
RUQf6LRCGA9i559r3g7V1qNyJDApGip8MfqcadIgT9CuhV3EMhHoN1mGTkUidF/z7SrlQgXdy8ofjb7bNJJylDOocrCo8KLzZwo=
trusted comment: timestamp:1556193335\tfile:test
y/rUw2y8/hOUYjZU71eHp/Wo1KZ40fGy2VJEDl34XMJM+TX48Ss/17u3IvIfbVR1FkZZSNCisQbuQY+bHwhEBg==
";
    /// The same vector signed the legacy way (not pre-hashed).
    const LEGACY: &str = "untrusted comment: signature from minisign secret key
RWQf6LRCGA9i59SLOFxz6NxvASXDJeRtuZykwQepbDEGt87ig1BNpWaVWuNrm73YiIiJbq71Wi+dP9eKL8OC351vwIasSSbXxwA=
trusted comment: timestamp:1555779966\tfile:test
QtKMXWyYcwdpZAlPF7tE2ENJkRd1ujvKjlj1m9RtHTBnZPa5WKU5uWRs5GoP5M/VqE81QFuMKI5k/SfNQUaOAA==
";
    /// The key's id with other key bytes: a different key, same id.
    const SAME_ID_OTHER_KEY: &str = "RWQf6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO4";
    /// Another key id entirely.
    const OTHER_ID: &str = "RWQg6LRCGA9i53mlYecO4IzT51TGPpvWucNSCh1CBM0QTaLn73Y7GFO3";

    #[test]
    fn a_valid_signature_from_a_trusted_key_is_signed() {
        assert_eq!(
            verify(SIGNED, Some(SIGNATURE), &[KEY]),
            Trust::Signed {
                key: "RWQf6LRCGA9i".into()
            }
        );
        // A trusted key among others still counts.
        assert!(verify(SIGNED, Some(SIGNATURE), &[OTHER_ID, "not a key", KEY]).is_signed());
    }

    #[test]
    fn the_wrong_key_tampered_sums_and_a_missing_signature_are_unsigned() {
        // A key with another id never signed it.
        assert_eq!(
            verify(SIGNED, Some(SIGNATURE), &[OTHER_ID]),
            Trust::Unsigned(Unsigned::UnknownKey)
        );
        // Same id, other key: the signature does not verify.
        assert_eq!(
            verify(SIGNED, Some(SIGNATURE), &[SAME_ID_OTHER_KEY]),
            Trust::Unsigned(Unsigned::BadSignature)
        );
        // One changed byte in the checksum file.
        assert_eq!(
            verify(b"tesT", Some(SIGNATURE), &[KEY]),
            Trust::Unsigned(Unsigned::BadSignature)
        );
        // No signature file, or none that decodes.
        assert_eq!(
            verify(SIGNED, None, &[KEY]),
            Trust::Unsigned(Unsigned::NoSignature)
        );
        assert_eq!(
            verify(SIGNED, Some("untrusted comment: x\nnot base64\n"), &[KEY]),
            Trust::Unsigned(Unsigned::Unreadable)
        );
        // A changed trusted comment breaks the global signature.
        let changed = SIGNATURE.replace("file:test", "file:tesT");
        assert_eq!(
            verify(SIGNED, Some(&changed), &[KEY]),
            Trust::Unsigned(Unsigned::BadSignature)
        );
        // Legacy (not pre-hashed) signatures are refused.
        assert_eq!(
            verify(SIGNED, Some(LEGACY), &[KEY]),
            Trust::Unsigned(Unsigned::BadSignature)
        );
        // No key compiled in: nothing is signed, whatever the release has.
        assert_eq!(
            verify(SIGNED, Some(SIGNATURE), &[]),
            Trust::Unsigned(Unsigned::NoKey)
        );
    }

    #[test]
    fn this_build_trusts_sigstore_release_workflow() {
        assert!(TRUSTED_KEYS.is_empty() && P2POOL_TRUSTED_KEYS.is_empty());
        assert!(PICKAXE_SIGSTORE.is_some());
        assert_eq!(
            P2POOL_SIGSTORE,
            Some(SigstorePolicy {
                oidc_issuer: "https://token.actions.githubusercontent.com",
                repository_uri: "https://github.com/CyberAshven/BitcoinCash-p2poolv2",
                repository_id: "1492386698",
                owner_id: "130158492",
                workflow_path: ".github/workflows/release-sign.yml",
                allowed_refs: &["refs/heads/main"],
            })
        );
        assert!(p2pool_has_key());
        assert!(has_key());
        assert_eq!(signature_name("SHA256SUMS.txt"), "SHA256SUMS.txt.minisig");
        assert_eq!(
            bundle_name("SHA256SUMS.txt"),
            "SHA256SUMS.txt.sigstore.json"
        );
    }

    #[test]
    fn real_v006_sigstore_bundle_verifies_under_policy_and_rejects_mutations() {
        use base64::Engine as _;
        const V006_BUNDLE: &str = include_str!("testdata/v0.0.6-attestation.sigstore.json");
        const V006_LINUX_X86_64_SHA256: &str =
            "4cc4911e48384e17e2dc4e2b98fedc0c4fe5640ed1c5d5c5a39de7a3d95e2573";

        let policy = PICKAXE_SIGSTORE.expect("Pickaxe ships with a Sigstore policy");
        let bundle = Bundle::from_json(V006_BUNDLE).unwrap();
        let digest = sigstore_verify::types::Sha256Hash::from_hex(V006_LINUX_X86_64_SHA256)
            .expect("valid v0.0.6 sha256");

        assert_eq!(
            verify_bundle_with_policy(digest, &bundle, "pickaxe-miner-v0.0.6", &policy),
            Trust::SignedSigstore {
                identity:
                    "https://github.com/CyberAshven/pickaxe-miner/.github/workflows/release.yml@refs/heads/master"
                        .into(),
            }
        );

        // Detached checksum signing accepts MessageSignature bundles only, not DSSE.
        assert_eq!(
            verify_sigstore(b"sums", Some(V006_BUNDLE), "pickaxe-miner-v0.0.6", &policy),
            Trust::Unsigned(Unsigned::BadSignature)
        );
        assert_eq!(
            verify_sigstore(b"sums", None, "pickaxe-miner-v0.0.6", &policy),
            Trust::Unsigned(Unsigned::NoSignature)
        );
        assert_eq!(
            verify_sigstore(b"sums", Some("{not json"), "pickaxe-miner-v0.0.6", &policy),
            Trust::Unsigned(Unsigned::Unreadable)
        );

        // Flipping 1 hex char in the digest breaks artifact binding.
        let wrong_digest = sigstore_verify::types::Sha256Hash::from_hex(
            "5cc4911e48384e17e2dc4e2b98fedc0c4fe5640ed1c5d5c5a39de7a3d95e2573",
        )
        .unwrap();
        assert_eq!(
            verify_bundle_with_policy(wrong_digest, &bundle, "pickaxe-miner-v0.0.6", &policy),
            Trust::Unsigned(Unsigned::BadSignature)
        );

        // Mutating 1 byte of the DSSE signature fails verification.
        let mut mutated_json: serde_json::Value = serde_json::from_str(V006_BUNDLE).unwrap();
        let sig_b64 = mutated_json["dsseEnvelope"]["signatures"][0]["sig"]
            .as_str()
            .unwrap();
        let mut sig_bytes = base64::engine::general_purpose::STANDARD
            .decode(sig_b64)
            .unwrap();
        sig_bytes[10] ^= 0x01;
        mutated_json["dsseEnvelope"]["signatures"][0]["sig"] =
            serde_json::Value::String(base64::engine::general_purpose::STANDARD.encode(sig_bytes));
        let mutated_bundle = Bundle::from_json(&mutated_json.to_string()).unwrap();
        assert_eq!(
            verify_bundle_with_policy(digest, &mutated_bundle, "pickaxe-miner-v0.0.6", &policy),
            Trust::Unsigned(Unsigned::BadSignature)
        );

        // Mutating any policy claim one at a time fails with UntrustedIdentity.
        let bad_policies = [
            SigstorePolicy {
                oidc_issuer: "https://accounts.google.com",
                ..policy
            },
            SigstorePolicy {
                repository_uri: "https://github.com/evil/pickaxe-miner",
                ..policy
            },
            SigstorePolicy {
                repository_id: "9999999",
                ..policy
            },
            SigstorePolicy {
                owner_id: "9999999",
                ..policy
            },
            SigstorePolicy {
                workflow_path: ".github/workflows/ci.yml",
                ..policy
            },
            SigstorePolicy {
                allowed_refs: &[],
                ..policy
            },
        ];
        for bad in bad_policies {
            assert_eq!(
                verify_bundle_with_policy(digest, &bundle, "pickaxe-miner-v0.0.6", &bad),
                Trust::Unsigned(Unsigned::UntrustedIdentity),
                "{bad:?}"
            );
        }

        // Offline minisign keys never downgrade to keyless Sigstore.
        assert_eq!(
            verify_release(
                SIGNED,
                None,
                Some(V006_BUNDLE),
                "pickaxe-miner-v0.0.6",
                &[KEY],
                Some(&policy),
            ),
            Trust::Unsigned(Unsigned::NoSignature)
        );
    }

    #[test]
    fn p2pool_policy_refuses_pickaxes_own_release_bundle() {
        const V006_BUNDLE: &str = include_str!("testdata/v0.0.6-attestation.sigstore.json");
        const V006_LINUX_X86_64_SHA256: &str =
            "4cc4911e48384e17e2dc4e2b98fedc0c4fe5640ed1c5d5c5a39de7a3d95e2573";
        let bundle = Bundle::from_json(V006_BUNDLE).unwrap();
        let digest = sigstore_verify::types::Sha256Hash::from_hex(V006_LINUX_X86_64_SHA256)
            .expect("valid v0.0.6 sha256");
        assert_eq!(
            verify_bundle_with_policy(
                digest,
                &bundle,
                "pickaxe-miner-v0.0.6",
                &P2POOL_SIGSTORE.unwrap()
            ),
            Trust::Unsigned(Unsigned::UntrustedIdentity)
        );
    }

    #[test]
    fn a_checksum_file_names_each_archive_once_exactly() {
        let a = "ab".repeat(32);
        let b = "cd".repeat(32);
        let sums = format!(
            "{a}  pickaxe-miner-v0.0.5-windows-x86_64.zip\n{b} *pickaxe-miner-v0.0.5-linux-x86_64.tar.gz\n"
        );
        assert_eq!(
            sums_entry(&sums, "pickaxe-miner-v0.0.5-windows-x86_64.zip").unwrap(),
            [0xab; 32]
        );
        assert_eq!(
            sums_entry(&sums, "pickaxe-miner-v0.0.5-linux-x86_64.tar.gz").unwrap(),
            [0xcd; 32]
        );
        // Another version's archive, a bare checksum and a prefix match
        // name nothing.
        assert!(sums_entry(&sums, "pickaxe-miner-v0.0.4-windows-x86_64.zip").is_err());
        assert!(sums_entry(&a, "x.zip").is_err());
        assert!(sums_entry(&sums, "pickaxe-miner-v0.0.5-windows-x86_64").is_err());
        let twice = format!("{sums}{b}  pickaxe-miner-v0.0.5-windows-x86_64.zip\n");
        assert!(
            sums_entry(&twice, "pickaxe-miner-v0.0.5-windows-x86_64.zip")
                .unwrap_err()
                .contains("twice")
        );
        assert!(sums_entry("zz  a.zip", "a.zip").is_err());
    }
}
