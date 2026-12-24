//! TLS trust anchors for Shale's HTTPS clients.
//!
//! Reqwest's `rustls-tls` feature trusts only the Mozilla roots compiled into
//! the binary, so internal CAs and TLS-inspecting proxies that the user or an
//! administrator trusted in the OS are rejected. This module adds the OS
//! certificate store and keeps the bundled roots as the fallback.
//!
//! Reqwest can do the same through `rustls-tls-native-roots`, but it rereads
//! the store for every client, which takes hundreds of milliseconds on macOS.
//! Here the store is read once per process, by the first client that needs it.

use std::sync::{Arc, OnceLock};

use rustls::client::Resumption;
use rustls::{ClientConfig, RootCertStore};

/// Makes `builder` trust the OS certificate store and the bundled roots.
///
/// The first call in a process reads the store, which can take hundreds of
/// milliseconds. Call this from a blocking thread, not from an async worker.
#[must_use]
pub fn apply_trust_roots(builder: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    static SHARED: OnceLock<Option<ClientConfig>> = OnceLock::new();
    let Some(shared) = SHARED.get_or_init(build_config) else {
        // Unreachable with the ring provider. Reqwest's own configuration still
        // verifies certificates, against the bundled roots only.
        return builder;
    };
    let mut config = shared.clone();
    // Clones share one session cache; keep TLS sessions separate per client.
    config.resumption = Resumption::default();
    builder.use_preconfigured_tls(config)
}

fn build_config() -> Option<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    // Honors `SSL_CERT_FILE` and `SSL_CERT_DIR` in place of the OS store.
    let native = rustls_native_certs::load_native_certs();
    for error in &native.errors {
        tracing::warn!(%error, "could not read part of the OS certificate store");
    }
    // OS stores often hold a few malformed certificates; those are skipped.
    let (added, ignored) = roots.add_parsable_certificates(native.certs);
    tracing::debug!(added, ignored, "loaded OS certificate store");

    // The provider that reqwest's `rustls-tls` feature uses.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_safe_default_protocol_versions()
        .ok()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Reqwest does not add ALPN to a preconfigured client; without it every
    // connection would fall back to HTTP/1.1.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Some(config)
}
