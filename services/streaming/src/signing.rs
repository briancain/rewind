//! Signing of content-delivery viewer policies.
//!
//! The content CDN only serves requests carrying a valid signature, so a URL that leaks is useless
//! once it expires and cannot be replayed against a different video. This module produces the three
//! cookies a viewer needs, and is deliberately pure: it performs no I/O and no clock reads, so the
//! policy and signature can be asserted exactly in tests.
//!
//! Cookies rather than signed URLs: an adaptive stream is a manifest plus many segment requests that
//! the player derives from relative paths. Signing each URL would mean rewriting manifests, whereas
//! one cookie carrying a wildcard policy covers every request under a video's prefix.
//!
//! The signature algorithm (RSA with SHA-1, PKCS#1 v1.5) is dictated by the CDN, not chosen here.

use base64::Engine;
use rsa::pkcs1::DecodeRsaPrivateKey;
use rsa::pkcs8::DecodePrivateKey;
use rsa::{Pkcs1v15Sign, RsaPrivateKey};
use sha1::{Digest, Sha1};

/// The three cookies the CDN expects, in the order they should be set.
pub const COOKIE_POLICY: &str = "CloudFront-Policy";
pub const COOKIE_SIGNATURE: &str = "CloudFront-Signature";
pub const COOKIE_KEY_PAIR_ID: &str = "CloudFront-Key-Pair-Id";

#[derive(Debug, thiserror::Error)]
pub enum SignError {
    #[error("private key is not valid PKCS#1 or PKCS#8 PEM")]
    Key,
    #[error("signing failed")]
    Sign,
}

/// Holds the parsed private key so it is read and decoded once at startup rather than per request.
pub struct PolicySigner {
    key_pair_id: String,
    key: RsaPrivateKey,
}

/// One `name=value` pair to be sent as a `Set-Cookie`.
#[derive(Debug, PartialEq, Eq)]
pub struct CookiePair {
    pub name: &'static str,
    pub value: String,
}

impl PolicySigner {
    /// Parse a PEM private key. Accepts both PKCS#8 and the older PKCS#1 encoding, because which
    /// one a key generator emits depends on its version.
    pub fn new(key_pair_id: impl Into<String>, pem: &str) -> Result<Self, SignError> {
        let pem = pem.trim();
        let key = RsaPrivateKey::from_pkcs8_pem(pem)
            .or_else(|_| RsaPrivateKey::from_pkcs1_pem(pem))
            .map_err(|_| SignError::Key)?;
        Ok(Self {
            key_pair_id: key_pair_id.into(),
            key,
        })
    }

    /// Sign a wildcard policy for everything under `resource` (which should already end in `*`),
    /// valid until `expires_at_epoch_secs`.
    pub fn sign(
        &self,
        resource: &str,
        expires_at_epoch_secs: i64,
    ) -> Result<Vec<CookiePair>, SignError> {
        let policy = policy_document(resource, expires_at_epoch_secs);

        // The signature covers the exact policy bytes, so the same string must be both signed and
        // sent — reserialising it separately would risk a mismatch the CDN would reject.
        let digest = Sha1::digest(policy.as_bytes());
        let signature = self
            .key
            .sign(Pkcs1v15Sign::new::<Sha1>(), &digest)
            .map_err(|_| SignError::Sign)?;

        Ok(vec![
            CookiePair {
                name: COOKIE_POLICY,
                value: cdn_base64(policy.as_bytes()),
            },
            CookiePair {
                name: COOKIE_SIGNATURE,
                value: cdn_base64(&signature),
            },
            CookiePair {
                name: COOKIE_KEY_PAIR_ID,
                value: self.key_pair_id.clone(),
            },
        ])
    }
}

/// The policy the CDN evaluates. Compact and field-ordered exactly as the CDN documents it.
fn policy_document(resource: &str, expires_at_epoch_secs: i64) -> String {
    format!(
        r#"{{"Statement":[{{"Resource":"{resource}","Condition":{{"DateLessThan":{{"AWS:EpochTime":{expires_at_epoch_secs}}}}}}}]}}"#
    )
}

/// Base64 in the alphabet the CDN requires. Standard base64 can produce `+`, `/` and `=`, none of
/// which are safe in a cookie value, so the CDN defines this substitution instead.
fn cdn_base64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD
        .encode(bytes)
        .replace('+', "-")
        .replace('=', "_")
        .replace('/', "~")
}

/// Wildcard resource covering every object alongside `manifest_url` — i.e. one video's segments and
/// child playlists, and nothing belonging to another video.
///
/// Returns `None` for a URL with no path to scope to, so a malformed manifest URL cannot silently
/// widen the policy to the whole distribution.
pub fn resource_for_manifest(manifest_url: &str) -> Option<String> {
    let (prefix, last) = manifest_url.rsplit_once('/')?;
    // Guard against `https://host` (no path) and against a trailing slash, either of which would
    // otherwise produce a policy far broader than one video.
    if last.is_empty() || prefix.ends_with('/') || !prefix.contains("://") {
        return None;
    }
    if prefix
        .split_once("://")
        .is_some_and(|(_, rest)| rest.is_empty() || !rest.contains('/'))
    {
        return None;
    }
    Some(format!("{prefix}/*"))
}

#[cfg(test)]
mod tests {
    use super::*;

    use rsa::pkcs8::EncodePrivateKey;
    use std::sync::OnceLock;

    /// A key generated in-process for these tests.
    ///
    /// Deliberately not a checked-in PEM file: this repository is public, and a committed private
    /// key — even a throwaway that grants access to nothing — trips secret scanners and invites
    /// someone to mistake it for real. Generated once per run, since RSA keygen is not cheap.
    fn test_key() -> &'static str {
        static KEY: OnceLock<String> = OnceLock::new();
        KEY.get_or_init(|| {
            let mut rng = rand::thread_rng();
            RsaPrivateKey::new(&mut rng, 2048)
                .expect("key generation")
                .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
                .expect("pem encoding")
                .to_string()
        })
    }

    #[test]
    fn policy_is_compact_and_carries_resource_and_expiry() {
        let p = policy_document("https://cdn.example.com/hls/v1/*", 2000000000);
        assert_eq!(
            p,
            r#"{"Statement":[{"Resource":"https://cdn.example.com/hls/v1/*","Condition":{"DateLessThan":{"AWS:EpochTime":2000000000}}}]}"#
        );
        assert!(!p.contains(' '), "whitespace would change the signed bytes");
    }

    #[test]
    fn base64_avoids_characters_that_are_unsafe_in_a_cookie() {
        // Bytes chosen to force '+' and '/' in standard base64.
        let encoded = cdn_base64(&[251, 255, 190, 255]);
        assert!(!encoded.contains('+'));
        assert!(!encoded.contains('/'));
        assert!(!encoded.contains('='));
    }

    #[test]
    fn resource_scopes_to_one_video_directory() {
        assert_eq!(
            resource_for_manifest("https://cdn.example.com/hls/vid-1/master.m3u8").as_deref(),
            Some("https://cdn.example.com/hls/vid-1/*")
        );
    }

    #[test]
    fn resource_refuses_urls_that_would_widen_the_policy() {
        // No path, a bare host, or a trailing slash must not become a distribution-wide grant.
        for url in [
            "https://cdn.example.com",
            "https://cdn.example.com/",
            "https://cdn.example.com/master.m3u8",
            "master.m3u8",
        ] {
            assert_eq!(resource_for_manifest(url), None, "{url} must be rejected");
        }
    }

    #[test]
    fn sign_emits_the_three_expected_cookies() {
        let signer = PolicySigner::new("K123", test_key()).expect("test key parses");
        let cookies = signer
            .sign("https://cdn.example.com/hls/v1/*", 2000000000)
            .expect("signing succeeds");

        let names: Vec<_> = cookies.iter().map(|c| c.name).collect();
        assert_eq!(
            names,
            vec![COOKIE_POLICY, COOKIE_SIGNATURE, COOKIE_KEY_PAIR_ID]
        );
        assert_eq!(cookies[2].value, "K123");
        assert!(!cookies[1].value.is_empty());
    }

    #[test]
    fn signature_is_deterministic_and_binds_to_the_policy() {
        let signer = PolicySigner::new("K123", test_key()).unwrap();
        let a = signer
            .sign("https://cdn.example.com/hls/v1/*", 2000000000)
            .unwrap();
        let b = signer
            .sign("https://cdn.example.com/hls/v1/*", 2000000000)
            .unwrap();
        // PKCS#1 v1.5 is deterministic, so an identical policy yields an identical signature...
        assert_eq!(a[1].value, b[1].value);
        // ...and any change to the policy must change it, or a cookie could be reused elsewhere.
        let other_video = signer
            .sign("https://cdn.example.com/hls/v2/*", 2000000000)
            .unwrap();
        assert_ne!(a[1].value, other_video[1].value);
        let later = signer
            .sign("https://cdn.example.com/hls/v1/*", 2000000001)
            .unwrap();
        assert_ne!(a[1].value, later.get(1).unwrap().value);
    }

    #[test]
    fn a_bad_key_is_rejected_rather_than_panicking() {
        assert!(PolicySigner::new("K123", "not a pem").is_err());
    }
}
