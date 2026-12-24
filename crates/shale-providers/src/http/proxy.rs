//! Proxy settings of the system and which requests use them.

use shale_core::provider::ProviderConfig;
use shale_net::{SystemProxySnapshot, proxy_host};

use crate::error::ProviderError;

use super::url::validate_base_url;

/// Whether outbound requests may traverse a proxy.
///
/// `Direct` installs `.no_proxy()` so connect-time DNS validation sees the
/// target. `System` keeps reqwest's env proxy, or installs the OS-configured
/// one, and preflights targets the snapshot says would be proxied. `Explicit`
/// is the hermetic test path: an injected proxy, with every domain target
/// validated before connect.
#[derive(Clone)]
pub(crate) enum ProxyMode {
    Direct,
    System(SystemProxySnapshot),
    Explicit {
        proxy: reqwest::Proxy,
        host: Option<String>,
    },
}

impl ProxyMode {
    pub(crate) fn direct() -> Self {
        Self::Direct
    }

    pub(crate) fn system() -> Self {
        Self::System(SystemProxySnapshot::from_env())
    }

    /// Parses `raw` as a proxy URL for every scheme.
    ///
    /// # Errors
    /// Returns [`ProviderError::InvalidConfig`] when `raw` is not a usable
    /// proxy URL. The value is omitted from the error because it may embed
    /// credentials.
    pub(crate) fn explicit(raw: &str) -> Result<Self, ProviderError> {
        let proxy = reqwest::Proxy::all(raw)
            .map_err(|_| ProviderError::InvalidConfig("proxy URL is not valid".to_owned()))?;
        Ok(Self::Explicit {
            proxy,
            host: proxy_host(raw),
        })
    }
}

/// Proxy settings of this process, read once so that a client and the cache key
/// it is stored under can never come from two different states.
///
/// The settings of the OS can change while Shale runs. Compare
/// [`Self::fingerprint`] to find out whether a client is still current.
#[derive(Clone)]
pub struct ProxySettings {
    pub(super) snapshot: SystemProxySnapshot,
    fingerprint: [u8; 32],
}

impl std::fmt::Debug for ProxySettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProxySettings").finish_non_exhaustive()
    }
}

impl ProxySettings {
    /// Reads the proxy environment variables and, when none is set, the OS
    /// network settings. The OS query can block, so call this from a blocking
    /// thread.
    #[must_use]
    pub fn read() -> Self {
        Self::from_snapshot(SystemProxySnapshot::from_env())
    }

    pub(super) fn from_snapshot(snapshot: SystemProxySnapshot) -> Self {
        let fingerprint = proxy_fingerprint(&snapshot);
        Self {
            snapshot,
            fingerprint,
        }
    }

    /// SHA-256 of the settings. It changes whenever they do.
    #[must_use]
    pub fn fingerprint(&self) -> [u8; 32] {
        self.fingerprint
    }
}

/// Returns `true` when requests to this provider may go through a proxy, so its
/// client has to be rebuilt when the [`ProxySettings`] change. Local providers
/// and hosts on the user's own network are always dialed directly.
#[must_use]
pub fn honors_proxy_settings(config: &ProviderConfig) -> bool {
    !config.kind.is_local()
        && validate_base_url(config.kind, &config.base_url, false)
            .is_ok_and(|base| !base.bypass_proxy())
}

/// Computes a SHA-256 fingerprint of the process proxy environment variables
/// inspected by `reqwest`, plus the OS proxy settings when they apply, so proxy
/// URLs/credentials are never retained in pool keys while any proxy change still
/// produces a fresh client.
fn proxy_fingerprint(snapshot: &SystemProxySnapshot) -> [u8; 32] {
    const VARS: &[&str] = &[
        "HTTP_PROXY",
        "http_proxy",
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "NO_PROXY",
        "no_proxy",
        "REQUEST_METHOD",
    ];
    let mut buf = Vec::new();
    for name in VARS {
        buf.extend_from_slice(name.as_bytes());
        buf.push(b'=');
        match std::env::var_os(name) {
            Some(val) => {
                buf.push(1);
                buf.extend_from_slice(val.as_encoded_bytes());
            }
            None => {
                buf.push(0);
            }
        }
        buf.push(0);
    }
    // `OsProxySettings` never holds credentials, so its debug form is safe here.
    buf.extend_from_slice(format!("{:?}", snapshot.os_proxy()).as_bytes());
    crate::updater::sha256(&buf)
}
