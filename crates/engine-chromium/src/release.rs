//! Signed release manifests for the Chromium build (ADR 0034: "a signed
//! updater; an engine past its update window warns, it does not refuse to
//! run").
//!
//! A release is a JSON manifest naming one version, the day it became
//! Stable, and each platform's zip with its SHA-256. It is signed with
//! Ed25519 over its exact bytes; the signature travels beside it as base64.
//! Only a manifest signed by a key in [`RELEASE_KEYS`] is accepted, and the
//! cached copy is verified again on every start.

use std::collections::BTreeMap;
use std::io;
use std::time::Duration;

use base64::Engine as _;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::Deserialize;

/// How long a build may go without an update before every start warns.
/// A usability trade-off, not a security bound: Chrome Stable also ships
/// security respins between major releases, which a pinned build misses
/// from the day it is pinned.
pub const UPDATE_WINDOW: Duration = Duration::from_secs(8 * 7 * 24 * 60 * 60);

/// Ed25519 public keys trusted to sign releases. Empty until the release
/// signing key exists (`docs/chromium.md`, "Updates"); while it is empty,
/// every manifest is refused and the pinned build is used.
pub(crate) const RELEASE_KEYS: &[[u8; 32]] = &[];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Release {
    /// Chrome for Testing version, such as `157.0.8103.78`.
    pub version: String,
    /// Unix seconds when this version became Stable; starts its update window.
    pub released_at: u64,
    /// Chrome for Testing platform (`linux64`, `mac-arm64`, ...) to its zip.
    pub builds: BTreeMap<String, Build>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Build {
    pub url: String,
    /// Lowercase hex SHA-256 of the zip.
    pub sha256: String,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.into())
}

/// `157.0.8103.78` → `[157, 0, 8103, 78]`; anything but dotted numbers is
/// refused, which also keeps the version safe to use in a path.
pub(crate) fn version_key(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// Accepts `manifest` only when `signature` (base64 of 64 bytes) is a valid
/// Ed25519 signature of its exact bytes by one of `keys`, then parses it.
pub(crate) fn verify(manifest: &[u8], signature: &[u8], keys: &[[u8; 32]]) -> io::Result<Release> {
    let raw = base64::engine::general_purpose::STANDARD
        .decode(signature.trim_ascii())
        .map_err(|e| invalid(format!("release signature is not base64: {e}")))?;
    let signature =
        Signature::from_slice(&raw).map_err(|_| invalid("release signature is not 64 bytes"))?;
    let trusted = keys.iter().any(|key| {
        VerifyingKey::from_bytes(key)
            .is_ok_and(|key| key.verify_strict(manifest, &signature).is_ok())
    });
    if !trusted {
        return Err(invalid(
            "release manifest is not signed by a trusted release key",
        ));
    }
    let release: Release =
        serde_json::from_slice(manifest).map_err(|e| invalid(format!("release manifest: {e}")))?;
    if version_key(&release.version).is_none() {
        return Err(invalid(format!(
            "release manifest: version {:?} is not dotted numbers",
            release.version
        )));
    }
    for (platform, build) in &release.builds {
        let hex = build.sha256.len() == 64
            && build
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !hex {
            return Err(invalid(format!(
                "release manifest: {platform} sha256 is not 64 lowercase hex digits"
            )));
        }
    }
    Ok(release)
}

/// The warning for a release past its update window at `now` (Unix
/// seconds), or `None` while it is inside it.
/// `can_update` says whether this build trusts a release key; without one,
/// `--update` cannot help, so the warning only suggests a newer daemon.
pub fn staleness_warning(release: &Release, now: u64, can_update: bool) -> Option<String> {
    let age = now.saturating_sub(release.released_at);
    if age <= UPDATE_WINDOW.as_secs() {
        return None;
    }
    let day = 24 * 60 * 60;
    let remedy = if can_update {
        "run `clast-browser serve --update URL` or upgrade clast-browser"
    } else {
        "upgrade clast-browser"
    };
    Some(format!(
        "warning: chrome-headless-shell {} was released {} days ago, past its {}-day update window; \
         {remedy} for a newer build",
        release.version,
        age / day,
        UPDATE_WINDOW.as_secs() / day,
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub(crate) fn key(seed: u8) -> SigningKey {
        SigningKey::from_bytes(&[seed; 32])
    }

    pub(crate) fn sign(key: &SigningKey, manifest: &[u8]) -> Vec<u8> {
        base64::engine::general_purpose::STANDARD
            .encode(key.sign(manifest).to_bytes())
            .into_bytes()
    }

    pub(crate) fn manifest(
        version: &str,
        released_at: u64,
        platform: &str,
        sha256: &str,
    ) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": version,
            "released_at": released_at,
            "builds": { platform: { "url": "http://example.invalid/chrome.zip", "sha256": sha256 } },
        }))
        .unwrap()
    }

    const SHA: &str = "f90329720fb61e5a76da9b6b509b6ad12a484c9c5df0359403e935177c6d153a";

    #[test]
    fn signed_manifest_is_accepted() {
        let signer = key(1);
        let bytes = manifest("158.0.1.2", 10, "linux64", SHA);
        let release = verify(
            &bytes,
            &sign(&signer, &bytes),
            &[signer.verifying_key().to_bytes()],
        )
        .unwrap();
        assert_eq!(release.version, "158.0.1.2");
        assert_eq!(release.builds["linux64"].sha256, SHA);
    }

    /// Signed with a throwaway key by the `openssl` steps in
    /// `docs/chromium.md`, so those steps stay compatible with `verify`.
    #[test]
    fn openssl_signed_manifest_is_accepted() {
        let public: [u8; 32] = (0..32)
            .map(|i| {
                let hex = "92967fae44fd9b5dd29b397b9c259f4832552cb2ca8ac288df8d36ad0aba3786";
                u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap()
            })
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let bytes = br#"{"version":"158.0.1.2","released_at":10,"builds":{}}"#;
        let signature = b"9Kvua+9kvyKsbgf6nRd0v2d6uzBuKSNjXFpxo5U3Vz26Go97+52o6u+g7ZQxmeE7uISErqzU8OTTPB76SKfVBA==";
        assert_eq!(
            verify(bytes, signature, &[public]).unwrap().version,
            "158.0.1.2"
        );
    }

    #[test]
    fn tampered_manifest_is_refused() {
        let signer = key(1);
        let bytes = manifest("158.0.1.2", 10, "linux64", SHA);
        let signature = sign(&signer, &bytes);
        let tampered = manifest("158.0.1.2", 10, "linux64", &"0".repeat(64));
        let err = verify(&tampered, &signature, &[signer.verifying_key().to_bytes()]).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("not signed by a trusted"), "{err}");
    }

    #[test]
    fn unsigned_or_foreign_signed_manifest_is_refused() {
        let trusted = [key(1).verifying_key().to_bytes()];
        let bytes = manifest("158.0.1.2", 10, "linux64", SHA);
        for signature in [Vec::new(), b"not base64!".to_vec(), sign(&key(2), &bytes)] {
            let err = verify(&bytes, &signature, &trusted).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{err}");
        }
        // No trusted key at all (today's build): nothing verifies.
        assert!(verify(&bytes, &sign(&key(1), &bytes), &[]).is_err());
    }

    #[test]
    fn signed_manifest_with_bad_fields_is_refused() {
        let signer = key(1);
        let trusted = [signer.verifying_key().to_bytes()];
        for bytes in [
            manifest("../158", 10, "linux64", SHA),
            manifest("158.0.1.2", 10, "linux64", &SHA.to_uppercase()),
            b"{}".to_vec(),
        ] {
            assert!(verify(&bytes, &sign(&signer, &bytes), &trusted).is_err());
        }
    }

    #[test]
    fn warns_only_past_the_update_window() {
        let release = Release {
            version: "157.0.8103.78".into(),
            released_at: 1_000,
            builds: BTreeMap::new(),
        };
        let window = UPDATE_WINDOW.as_secs();
        assert_eq!(staleness_warning(&release, 1_000 + window, true), None);
        assert_eq!(
            staleness_warning(&release, 0, true),
            None,
            "clock before release"
        );
        // With no trusted key, `--update` cannot help, so it is not suggested.
        let keyless = staleness_warning(&release, 1_000 + window + 1, false).unwrap();
        assert!(!keyless.contains("--update"), "{keyless}");
        let warning = staleness_warning(&release, 1_000 + window + 1, true).unwrap();
        assert!(warning.contains("157.0.8103.78"), "{warning}");
        assert!(warning.contains("--update"), "{warning}");
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(version_key("158.0.1.2") > version_key("157.0.8103.78"));
        assert!(version_key("157.0.8103.100") > version_key("157.0.8103.78"));
        assert_eq!(version_key("157.x"), None);
    }
}
