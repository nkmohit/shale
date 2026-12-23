//! Signs mock release manifests with a key pair generated for each test run.

use minisign::{KeyAlgorithm, KeyPair};
use shale_providers::release_trusted_comment;

pub struct ReleaseSigner {
    key_pair: KeyPair,
}

impl ReleaseSigner {
    pub fn new() -> Self {
        let key_pair = KeyPair::generate_unencrypted_keypair(KeyAlgorithm::Ed25519)
            .expect("throwaway key pair");
        Self { key_pair }
    }

    pub fn public_key(&self) -> String {
        self.key_pair.pk.to_base64()
    }

    /// Returns the `SHA256SUMS.txt.minisig` body the release workflow would
    /// publish for `manifest` under `tag`.
    pub fn sign(&self, manifest: &str, tag: &str) -> String {
        minisign::sign(
            Some(&self.key_pair.pk),
            &self.key_pair.sk,
            manifest.as_bytes(),
            Some(&release_trusted_comment(tag)),
            None,
        )
        .expect("sign manifest")
        .into_string()
    }
}
