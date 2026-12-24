//! Network guards shared by every Shale crate that sends HTTP requests.
//!
//! `shale-providers` and `shale-mcp` both validate URLs, resolved addresses, and
//! proxied targets through this crate, so a new blocked range or metadata host
//! added here applies to both.
//!
//! * [`ip`]: address blocklist and the connect-time [`DnsPolicy`].
//! * [`own_network`]: public-looking addresses of this computer and its network.
//! * [`url_guard`]: raw URL hygiene and hostname checks.
//! * [`resolver`]: [`ValidatingDnsResolver`], which pins validated addresses.
//! * [`proxy`]: [`DnsProxyGuard`], which validates targets a proxy would resolve.
//! * [`proxy_env`]: reads the proxy environment variables the way reqwest does,
//!   and applies the OS proxy settings when no variable is set.
//! * [`tls_roots`]: trusts the OS certificate store next to the bundled roots.

#![forbid(unsafe_code)]

pub mod ip;
pub mod own_network;
pub mod proxy;
pub mod proxy_env;
pub mod resolver;
pub mod tls_roots;
pub mod url_guard;

pub use ip::{DnsPolicy, is_blocked_ip, is_loopback_ip, is_private_ip};
pub use own_network::is_on_own_network;
pub use proxy::{DnsProxyGuard, PreflightError, ProxyCheck, apply_os_proxy};
pub use proxy_env::{OsProxySettings, SystemProxySnapshot, install_os_proxy_reader, proxy_host};
pub use resolver::{SystemDnsResolver, ValidatingDnsResolver};
pub use tls_roots::apply_trust_roots;
pub use url_guard::{
    authority_has_at, has_control_chars, is_blocked_host, is_local_host_name, is_loopback_host,
    is_loopback_host_name, is_metadata_host_name, is_private_network_host,
};
