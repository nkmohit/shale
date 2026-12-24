//! Tells whether a provider card points at this machine, at a server on the local network or
//! at a hosted service.

use std::net::IpAddr;

use crate::provider::ProviderConfig;

/// Where an endpoint sends a prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EndpointClass {
    /// This machine or a private network.
    Local,
    /// Anything else, including URLs that are not plainly local.
    Hosted,
}

impl ProviderConfig {
    /// The URL requests go to: the configured one, or the default of the kind if it is blank.
    #[must_use]
    pub fn effective_base_url(&self) -> &str {
        match self.base_url.trim() {
            "" => self.kind.default_base_url(),
            url => url,
        }
    }

    /// Whether prompts sent to this card stay on this machine or the local network.
    #[must_use]
    pub fn endpoint_class(&self) -> EndpointClass {
        endpoint_class(self.effective_base_url())
    }
}

/// Classifies an endpoint URL.
///
/// Host names follow the rules in `shale-providers`: `localhost`, `.local`, `.lan` and names
/// without a dot are local. Whatever is not plainly local counts as hosted. That includes
/// malformed URLs such as `https:/api.example.com`: URL parsers accept them and reach the public
/// host, while a naive reading would take `https` for a host name without a dot.
#[must_use]
pub fn endpoint_class(url: &str) -> EndpointClass {
    if url_names_local_host(url) {
        EndpointClass::Local
    } else {
        EndpointClass::Hosted
    }
}

fn url_names_local_host(url: &str) -> bool {
    let url = url.trim().to_ascii_lowercase();
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '\\', '?', '#']).next().unwrap_or_default();
    let host_port = authority.rsplit('@').next().unwrap_or_default();
    let host = match host_port.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => host_port.split(':').next().unwrap_or_default(),
    };
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(ip)) => ip.is_loopback() || ip.is_private(),
        Ok(IpAddr::V6(ip)) => {
            ip.is_loopback()
                || ip.is_unique_local()
                || ip
                    .to_ipv4_mapped()
                    .is_some_and(|v4| v4.is_loopback() || v4.is_private())
        }
        Err(_) => is_local_host_name(host.strip_suffix('.').unwrap_or(host)),
    }
}

fn is_local_host_name(host: &str) -> bool {
    // URL parsers decode escapes such as `%2e` and drop tabs, so accept plain characters only.
    if !host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return false;
    }
    if host.contains('.') {
        return [".localhost", ".local", ".lan"]
            .iter()
            .any(|suffix| host.ends_with(suffix));
    }
    // `134744072` and `0x8080808` are other spellings of the public address 8.8.8.8.
    !host.is_empty() && !host.chars().all(|c| c.is_ascii_digit()) && !host.starts_with("0x")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plainly_local_urls_count_as_local() {
        for url in [
            "http://localhost:11434",
            "http://LOCALHOST:1234/v1/",
            "http://127.0.0.1:8000/v1",
            "http://[::1]:8000/v1",
            "https://192.168.1.20/v1",
            "https://[fd00::1]/v1",
            "https://gpu-box/v1",
            "https://gpu.lan/v1",
            "https://studio.local./v1",
        ] {
            assert_eq!(endpoint_class(url), EndpointClass::Local, "{url}");
        }
        for url in [
            "",
            "https:/api.example.com/v1",
            "https:api.example.com/v1",
            "https:///api.example.com/v1",
            "https:\\\\api.example.com",
            "localhost:8000",
            "https://api.example.com/v1",
            "https://localhost@api.example.com/v1",
            "https://api.example.com#.local",
            "https://localhost.example.com",
            "https://8.8.8.8/v1",
            "https://[2606:4700::1111]/v1",
            "https://134744072/v1",
            "https://0x8080808/v1",
            "https://api%2eexample%2ecom/v1",
        ] {
            assert_eq!(endpoint_class(url), EndpointClass::Hosted, "{url}");
        }
    }
}
