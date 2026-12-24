//! Passphrase-derived authenticated encryption for data that leaves the device.
//!
//! A vault is described by a small plaintext manifest (random id, KDF salt, and
//! a sealed marker used to check the passphrase). Everything else is sealed with
//! AES-256-GCM under a key derived with PBKDF2-HMAC-SHA256. The module knows
//! nothing about sync records, so an encrypted backup can reuse it.

use std::io::{Read as _, Write as _};
use std::num::NonZeroU32;

use flate2::Compression;
use flate2::read::ZlibDecoder;
use flate2::write::ZlibEncoder;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};
use ring::{digest, pbkdf2};
use serde::{Deserialize, Serialize};
use shale_core::SecretKey;

use super::error::SyncError;
use crate::error::{StoreError, StoreResult};

/// Shortest passphrase accepted. The target may be a third-party cloud folder,
/// so an attacker can be assumed to have unlimited offline guesses.
pub const MIN_PASSPHRASE_CHARS: usize = 12;

const KEY_LEN: usize = 32;
const SALT_LEN: usize = 16;
const KDF_ITERATIONS: u32 = 600_000;
/// Upper bound on the iteration count read from a manifest, so a tampered
/// manifest cannot stall the device.
const MAX_KDF_ITERATIONS: u32 = 10_000_000;
const KDF_ALGORITHM: &str = "pbkdf2-hmac-sha256";
const MANIFEST_FORMAT: &str = "shale.vault";
const MANIFEST_VERSION: u32 = 1;
const SEALED_MAGIC: &[u8; 8] = b"SHALESV1";
/// Bytes of a hash of the vault id that every blob starts with.
const VAULT_TAG_LEN: usize = 8;
/// Magic, vault tag, and nonce.
pub(crate) const BLOB_HEADER_LEN: usize = SEALED_MAGIC.len() + VAULT_TAG_LEN + NONCE_LEN;
const CHECK_CONTEXT: &str = "passphrase-check";
const CHECK_PLAINTEXT: &[u8] = b"shale";

/// Largest plaintext one sealed blob may expand to.
pub(crate) const MAX_PLAINTEXT_BYTES: usize = 256 * 1024 * 1024;

/// Public description of a vault, stored in plaintext next to the sealed data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VaultManifest {
    format: String,
    version: u32,
    pub(crate) vault_id: String,
    kdf: String,
    iterations: u32,
    salt: String,
    check: String,
}

/// An unlocked vault.
pub(crate) struct Vault {
    vault_id: String,
    key: LessSafeKey,
}

fn crypto_failure(what: &str) -> StoreError {
    StoreError::SecretStore(format!("{what} failed"))
}

pub(crate) fn to_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.is_ascii() || !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).ok())
        .collect()
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(digest::digest(&digest::SHA256, bytes).as_ref())
}

fn vault_tag(vault_id: &str) -> Vec<u8> {
    let digest = digest::digest(&digest::SHA256, vault_id.as_bytes());
    digest.as_ref()[..VAULT_TAG_LEN].to_vec()
}

/// Vault tag, nonce, and body of a sealed blob.
type BlobParts<'a> = (&'a [u8; VAULT_TAG_LEN], &'a [u8; NONCE_LEN], &'a [u8]);

/// Splits a sealed blob into its parts.
fn split_header(sealed: &[u8]) -> Result<BlobParts<'_>, &'static str> {
    let rest = sealed
        .strip_prefix(SEALED_MAGIC.as_slice())
        .ok_or("unrecognised file header")?;
    let (tag, rest) = rest.split_first_chunk().ok_or("file is truncated")?;
    let (nonce, body) = rest.split_first_chunk().ok_or("file is truncated")?;
    Ok((tag, nonce, body))
}

/// Draws the id of a blob that is about to be sealed. It is also the nonce, so
/// it must be used for one blob only.
pub(crate) fn new_blob_id() -> StoreResult<String> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| crypto_failure("random number generation"))?;
    Ok(to_hex(&nonce))
}

/// Whether `text` has the form of a blob id.
pub(crate) fn is_blob_id(text: &str) -> bool {
    text.len() == NONCE_LEN * 2
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Identifies one exact blob by its random nonce. Sealing the same content
/// twice gives two ids. Needs only the first [`BLOB_HEADER_LEN`] bytes.
pub(crate) fn blob_id(sealed: &[u8]) -> Option<String> {
    split_header(sealed).ok().map(|(_, nonce, _)| to_hex(nonce))
}

fn derive_key(passphrase: &SecretKey, salt: &[u8], iterations: u32) -> StoreResult<SecretKey> {
    let iterations = NonZeroU32::new(iterations).ok_or_else(|| crypto_failure("key derivation"))?;
    let mut key = [0u8; KEY_LEN];
    pbkdf2::derive(
        pbkdf2::PBKDF2_HMAC_SHA256,
        iterations,
        salt,
        passphrase.expose().as_bytes(),
        &mut key,
    );
    Ok(SecretKey::new(to_hex(&key)))
}

impl VaultManifest {
    /// Creates a manifest for a new vault and returns it with the derived key.
    pub(crate) fn create(passphrase: &SecretKey) -> StoreResult<(Self, SecretKey)> {
        let mut salt = [0u8; SALT_LEN];
        SystemRandom::new()
            .fill(&mut salt)
            .map_err(|_| crypto_failure("random number generation"))?;
        let vault_id = uuid::Uuid::new_v4().to_string();
        let key = derive_key(passphrase, &salt, KDF_ITERATIONS)?;
        let check = Vault::open(&vault_id, &key)?.seal(CHECK_CONTEXT, CHECK_PLAINTEXT)?;
        let manifest = Self {
            format: MANIFEST_FORMAT.to_owned(),
            version: MANIFEST_VERSION,
            vault_id,
            kdf: KDF_ALGORITHM.to_owned(),
            iterations: KDF_ITERATIONS,
            salt: to_hex(&salt),
            check: to_hex(&check),
        };
        Ok((manifest, key))
    }

    pub(crate) fn parse(bytes: &[u8], file: &str) -> StoreResult<Self> {
        let corrupt = |reason: &str| {
            StoreError::from(SyncError::CorruptFile {
                file: file.to_owned(),
                reason: reason.to_owned(),
            })
        };
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|_| corrupt("not a vault manifest"))?;
        if manifest.format != MANIFEST_FORMAT {
            return Err(corrupt("not a vault manifest"));
        }
        if manifest.version != MANIFEST_VERSION || manifest.kdf != KDF_ALGORITHM {
            return Err(SyncError::Unsupported(file.to_owned()).into());
        }
        // A weaker count than this build ever writes means someone edited the
        // manifest to make the passphrase cheaper to guess.
        if !(KDF_ITERATIONS..=MAX_KDF_ITERATIONS).contains(&manifest.iterations) {
            return Err(corrupt("key derivation cost is out of range"));
        }
        Ok(manifest)
    }

    /// Derives the key from `passphrase` and verifies it.
    pub(crate) fn derive(&self, passphrase: &SecretKey) -> StoreResult<SecretKey> {
        let salt = from_hex(&self.salt).ok_or(SyncError::WrongPassphrase)?;
        let key = derive_key(passphrase, &salt, self.iterations)?;
        self.unlock(&key)?;
        Ok(key)
    }

    /// Opens the vault with an already derived key.
    pub(crate) fn unlock(&self, key: &SecretKey) -> StoreResult<Vault> {
        let vault = Vault::open(&self.vault_id, key)?;
        let check = from_hex(&self.check).ok_or(SyncError::WrongPassphrase)?;
        match vault.unseal(CHECK_CONTEXT, &check) {
            Ok(plain) if plain == CHECK_PLAINTEXT => Ok(vault),
            _ => Err(SyncError::WrongPassphrase.into()),
        }
    }
}

impl Vault {
    fn open(vault_id: &str, key: &SecretKey) -> StoreResult<Self> {
        let bytes = from_hex(key.expose()).ok_or(SyncError::MissingKey)?;
        let unbound = UnboundKey::new(&AES_256_GCM, &bytes).map_err(|_| SyncError::MissingKey)?;
        Ok(Self {
            vault_id: vault_id.to_owned(),
            key: LessSafeKey::new(unbound),
        })
    }

    /// Binds a blob to its vault and its place in it, so a hostile target
    /// cannot pass one valid file off as another.
    fn associated_data(&self, context: &str) -> Aad<Vec<u8>> {
        Aad::from(format!("{}|{context}", self.vault_id).into_bytes())
    }

    /// Whether a blob says that it was sealed for another vault. The tag is not
    /// authenticated on its own, so treat a match like a withheld file.
    pub(crate) fn is_foreign(&self, sealed: &[u8]) -> bool {
        split_header(sealed).is_ok_and(|(tag, _, _)| tag.as_slice() != vault_tag(&self.vault_id))
    }

    /// Compresses and encrypts `plaintext` under a fresh id.
    pub(crate) fn seal(&self, context: &str, plaintext: &[u8]) -> StoreResult<Vec<u8>> {
        self.seal_as(&new_blob_id()?, context, plaintext)
    }

    /// Like [`Self::seal`], with an id from [`new_blob_id`] that was drawn before
    /// because the content or its surroundings refer to it.
    pub(crate) fn seal_as(
        &self,
        id: &str,
        context: &str,
        plaintext: &[u8],
    ) -> StoreResult<Vec<u8>> {
        let nonce: [u8; NONCE_LEN] = from_hex(id)
            .and_then(|bytes| bytes.try_into().ok())
            .ok_or_else(|| crypto_failure("encryption"))?;
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(plaintext)?;
        let mut body = encoder.finish()?;

        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                self.associated_data(context),
                &mut body,
            )
            .map_err(|_| crypto_failure("encryption"))?;

        let mut sealed = Vec::with_capacity(BLOB_HEADER_LEN + body.len());
        sealed.extend_from_slice(SEALED_MAGIC);
        sealed.extend_from_slice(&vault_tag(&self.vault_id));
        sealed.extend_from_slice(&nonce);
        sealed.extend_from_slice(&body);
        Ok(sealed)
    }

    /// Authenticates, decrypts, and decompresses a blob made by [`Self::seal`].
    /// The error is a short reason suitable for [`SyncError::CorruptFile`].
    pub(crate) fn unseal(&self, context: &str, sealed: &[u8]) -> Result<Vec<u8>, &'static str> {
        let (_, nonce, body) = split_header(sealed)?;
        let mut body = body.to_vec();
        let compressed = self
            .key
            .open_in_place(
                Nonce::assume_unique_for_key(*nonce),
                self.associated_data(context),
                &mut body,
            )
            .map_err(|_| "authentication failed")?;
        let mut plaintext = Vec::new();
        ZlibDecoder::new(&*compressed)
            .take(MAX_PLAINTEXT_BYTES as u64 + 1)
            .read_to_end(&mut plaintext)
            .map_err(|_| "decompression failed")?;
        if plaintext.len() > MAX_PLAINTEXT_BYTES {
            return Err("file is too large");
        }
        Ok(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sealed_blobs_are_bound_to_context_key_and_content() {
        let (manifest, key) =
            VaultManifest::create(&SecretKey::new("correct horse battery")).unwrap();
        let bytes = serde_json::to_vec(&manifest).unwrap();
        let manifest = VaultManifest::parse(&bytes, "vault.json").unwrap();
        let vault = manifest.unlock(&key).unwrap();

        let sealed = vault.seal("a|1", b"hello hello hello").unwrap();
        assert_eq!(vault.unseal("a|1", &sealed).unwrap(), b"hello hello hello");
        assert!(vault.unseal("a|2", &sealed).is_err());
        for cut in [0, 7, 12, sealed.len() - 1] {
            assert!(vault.unseal("a|1", &sealed[..cut]).is_err());
        }
        let mut flipped = sealed;
        *flipped.last_mut().unwrap() ^= 1;
        assert!(vault.unseal("a|1", &flipped).is_err());

        assert!(
            manifest
                .derive(&SecretKey::new("correct horse battery"))
                .is_ok()
        );
        assert!(matches!(
            manifest.derive(&SecretKey::new("wrong horse battery")),
            Err(StoreError::Sync(SyncError::WrongPassphrase))
        ));
    }

    #[test]
    fn manifest_with_a_weakened_kdf_is_rejected() {
        let (mut manifest, _) =
            VaultManifest::create(&SecretKey::new("correct horse battery")).unwrap();
        manifest.iterations = 1;
        let bytes = serde_json::to_vec(&manifest).unwrap();
        assert!(VaultManifest::parse(&bytes, "vault.json").is_err());
    }
}
