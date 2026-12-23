//! Authenticates the release checksum manifest with a pinned minisign public key.
//!
//! `SHA256SUMS.txt` is served from the same GitHub release as the artifacts it
//! describes, so on its own it only detects corruption: whoever can replace an
//! artifact can replace its checksum too. The release workflow therefore signs
//! the manifest with a key that is not stored in the release, and Shale compiles
//! in the public half from `release-signing.pub`.

use minisign_verify::{PublicKey, Signature};

use crate::updater::UpdateError;

/// Standard two-line `minisign.pub` file. Until the maintainer pins a key it
/// holds only the comment line, and every checksum manifest is rejected.
const PINNED_RELEASE_KEY_FILE: &str = include_str!("../release-signing.pub");

/// Suffix appended to the manifest filename to name its detached signature.
pub(crate) const SIGNATURE_SUFFIX: &str = ".minisig";

/// Trusted comment that `packaging/scripts/sign_checksums.sh` signs along with
/// the manifest. Binding the tag stops an old, validly signed manifest from
/// being replayed under a newer release.
#[must_use]
pub fn release_trusted_comment(tag: &str) -> String {
    format!("shale release {tag}")
}

/// Minisign public key trusted to sign release checksum manifests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReleaseKey(PublicKey);

impl ReleaseKey {
    /// Parses the base64 key line of a `minisign.pub` file.
    pub(crate) fn from_base64(encoded: &str) -> Result<Self, UpdateError> {
        PublicKey::from_base64(encoded.trim())
            .map(Self)
            .map_err(|err| {
                UpdateError::UntrustedManifest(format!("invalid release public key: {err}"))
            })
    }

    /// Returns the compiled-in release key, or `None` when no key is pinned.
    pub(crate) fn pinned() -> Result<Option<Self>, UpdateError> {
        Self::from_key_file(PINNED_RELEASE_KEY_FILE)
    }

    fn from_key_file(contents: &str) -> Result<Option<Self>, UpdateError> {
        contents
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && !line.starts_with("untrusted comment:"))
            .map(Self::from_base64)
            .transpose()
    }

    /// Checks that `signature` covers `manifest` and was made for `tag`.
    pub(crate) fn verify_manifest(
        &self,
        manifest: &[u8],
        signature: &[u8],
        tag: &str,
    ) -> Result<(), UpdateError> {
        let untrusted =
            |reason: String| UpdateError::UntrustedManifest(format!("bad signature: {reason}"));
        let signature = std::str::from_utf8(signature)
            .map_err(|_| untrusted("signature file is not valid UTF-8".to_owned()))?;
        let signature = Signature::decode(signature).map_err(|err| untrusted(err.to_string()))?;
        self.0
            .verify(manifest, &signature, false)
            .map_err(|err| untrusted(err.to_string()))?;
        // The trusted comment is covered by the signature, so it is only
        // meaningful to compare it after verification succeeded.
        if signature.trusted_comment() != release_trusted_comment(tag) {
            return Err(untrusted(format!("it was not made for release `{tag}`")));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_key_file_is_either_unconfigured_or_a_valid_minisign_key() {
        ReleaseKey::pinned().expect("release-signing.pub must hold a valid minisign public key");
    }

    #[test]
    fn key_file_parsing_distinguishes_missing_valid_and_malformed_keys() {
        let unconfigured = "untrusted comment: no key yet\n";
        assert_eq!(ReleaseKey::from_key_file(unconfigured), Ok(None));

        let key = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .expect("throwaway key pair")
            .pk
            .to_base64();
        // Windows checkouts may convert the key file to CRLF.
        let configured = format!("untrusted comment: minisign public key\r\n{key}\r\n");
        assert_eq!(
            ReleaseKey::from_key_file(&configured),
            ReleaseKey::from_base64(&key).map(Some)
        );

        assert!(matches!(
            ReleaseKey::from_key_file("untrusted comment: x\nnot-a-key\n"),
            Err(UpdateError::UntrustedManifest(_))
        ));
    }
}
