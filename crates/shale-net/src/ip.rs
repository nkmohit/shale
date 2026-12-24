//! IP address blocklist and connect-time address policy.

use std::net::IpAddr;

use crate::own_network::{is_on_network_of, source_address_for};

/// Connect-time IP validation policy enforced by [`ValidatingDnsResolver`](crate::ValidatingDnsResolver).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DnsPolicy {
    /// Allow only globally routable public IPs: blocks metadata/special-use
    /// ranges ([`is_blocked_ip`]), RFC 1918 / ULA private IPs ([`is_private_ip`]),
    /// and loopback IPs ([`is_loopback_ip`]).
    ///
    /// Used for cloud provider endpoints and remote release update checks.
    PublicOnly,
    /// Like [`Self::PublicOnly`], but also refuses public addresses of this
    /// computer and its network ([`is_on_own_network`](crate::is_on_own_network)).
    ///
    /// Used for web pages, whose address a model or another page can choose. A
    /// provider endpoint is typed in by the user, who may run it on this computer.
    PublicSite,
    /// Allow only loopback IPs (`127.0.0.0/8`, `::1`, `::ffff:127.0.0.0/104`).
    ///
    /// Used for explicit loopback URLs (local discovery, loopback mocks,
    /// `http://localhost:...`).
    LoopbackOnly,
    /// Allow loopback and private LAN IPs (`10/8`, `172.16/12`, `192.168/16`,
    /// `fc00::/7` excluding `fd00:ec2::/32`), while blocking public IPs and all
    /// metadata/special-use ranges ([`is_blocked_ip`]).
    ///
    /// Used for local providers (Ollama / LM Studio) on LAN networks.
    LocalNetwork,
    /// Allow private LAN and public IPs while blocking loopback and all
    /// metadata/special-use ranges ([`is_blocked_ip`]).
    ///
    /// Used for explicit `https://` private/LAN custom endpoints on non-local
    /// providers, and for `https://` MCP servers on non-loopback hosts.
    PrivateOrPublic,
}

impl DnsPolicy {
    /// Returns `true` if `ip` is permitted by this connect-time DNS policy.
    #[must_use]
    pub fn allows(self, ip: IpAddr) -> bool {
        self.allows_from(ip, source_address_for)
    }

    /// [`Self::allows`] with the lookup of the own address passed in for tests.
    fn allows_from(
        self,
        ip: IpAddr,
        source_address_for: impl FnOnce(IpAddr) -> Option<IpAddr>,
    ) -> bool {
        if is_blocked_ip(ip) {
            return false;
        }
        match self {
            Self::PublicOnly => !is_loopback_ip(ip) && !is_private_ip(ip),
            Self::PublicSite => {
                Self::PublicOnly.allows(ip) && !is_on_network_of(ip, source_address_for)
            }
            Self::LoopbackOnly => is_loopback_ip(ip),
            Self::LocalNetwork => is_loopback_ip(ip) || is_private_ip(ip),
            Self::PrivateOrPublic => !is_loopback_ip(ip),
        }
    }
}

/// Returns `true` if `ip` is a loopback address (`127.0.0.0/8`, `::1`, or
/// IPv4-mapped `::ffff:127.0.0.0/104`).
#[must_use]
pub fn is_loopback_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// Returns `true` if `ip` belongs to an unconditionally blocked metadata,
/// link-local, unspecified/"this network", shared/CGNAT, multicast, reserved,
/// broadcast, deprecated IPv4-compatible IPv6, or IPv6 transition range, or is
/// an IPv6 address that contains an IPv4 address in another standard form.
///
/// IPv6 loopback (`::1`) and IPv4-mapped loopback (`::ffff:127.0.0.1`) return
/// `false` here so loopback-allowed clients can explicitly permit them via
/// [`DnsPolicy::LoopbackOnly`] or [`DnsPolicy::LocalNetwork`], while
/// [`DnsPolicy::PublicOnly`] and [`DnsPolicy::PrivateOrPublic`] block them.
#[must_use]
pub fn is_blocked_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let octets = v4.octets();
            // 0.0.0.0/8 ("this network"), 169.254.0.0/16 (link-local / IMDS),
            // 100.64.0.0/10 (RFC 6598 CGNAT / Alibaba Cloud IMDS),
            // 224.0.0.0/4 (multicast), 240.0.0.0/4 (reserved + broadcast).
            octets[0] == 0
                || v4.is_link_local()
                || (octets[0] == 100 && (octets[1] & 0xc0) == 64)
                || v4.is_broadcast()
                || v4.is_multicast()
                || octets[0] >= 240
        }
        IpAddr::V6(v6) => {
            // Explicitly preserve IPv6 loopback (`::1`) before inspecting
            // `to_ipv4()`, which maps `::1` to `0.0.0.1`.
            if v6.is_loopback() {
                return false;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_blocked_ip(IpAddr::V4(v4));
            }
            // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`, including `::`).
            if v6.to_ipv4().is_some() {
                return true;
            }
            let segs = v6.segments();
            // Unspecified (`::`), link-local (`fe80::/10`), multicast (`ff00::/8`),
            // AWS EC2 IPv6 IMDS/DNS (`fd00:ec2::/32`),
            // NAT64 (`64:ff9b::/96` and `64:ff9b:1::/48`),
            // 6to4 (`2002::/16`), Teredo (`2001:0000::/32`),
            // IPv4-translated (`::ffff:0:0:0/96`), and ISATAP, which marks any
            // prefix with the interface identifier `[02]00:5efe:a.b.c.d`.
            v6.is_unspecified()
                || (segs[0] & 0xffc0) == 0xfe80
                || v6.is_multicast()
                || (segs[0] == 0xfd00 && segs[1] == 0x0ec2)
                || (segs[0] == 0x0064
                    && segs[1] == 0xff9b
                    && segs[2] == 0
                    && segs[3] == 0
                    && segs[4] == 0
                    && segs[5] == 0)
                || (segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2] == 0x0001)
                || segs[0] == 0x2002
                || (segs[0] == 0x2001 && segs[1] == 0x0000)
                || segs[..6] == [0, 0, 0, 0, 0xffff, 0]
                || (matches!(segs[4], 0 | 0x0200) && segs[5] == 0x5efe)
        }
    }
}

/// Returns `true` if `ip` is a non-blocked RFC 1918 IPv4 address (direct or
/// IPv4-mapped IPv6), IPv6 Unique Local Address (`fc00::/7`, excluding the
/// unconditionally blocked AWS EC2 IMDS range `fd00:ec2::/32`), or address in its
/// deprecated predecessor, the site-local range `fec0::/10`.
#[must_use]
pub fn is_private_ip(ip: IpAddr) -> bool {
    if is_blocked_ip(ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_private();
            }
            (v6.segments()[0] & 0xfe00) == 0xfc00 || (v6.segments()[0] & 0xffc0) == 0xfec0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn web_pages_cannot_use_local_addresses_in_any_notation() {
        for raw in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "::1",
            "fd12::1",
            "fec0::1",
            "feff::1",
            "::ffff:192.168.1.1",
            "::ffff:0:192.168.1.1",
            "::192.168.1.1",
            "64:ff9b::192.168.1.1",
            "2002:c0a8:101::1",
            "2606:4700::5efe:192.168.1.1",
            "2606:4700::200:5efe:192.168.1.1",
        ] {
            let ip = raw.parse().unwrap();
            assert!(!DnsPolicy::PublicSite.allows(ip), "{raw}");
            assert!(!DnsPolicy::PublicOnly.allows(ip), "{raw}");
        }
        for raw in ["93.184.216.34", "2606:4700:4700::1111"] {
            assert!(DnsPolicy::PublicSite.allows(raw.parse().unwrap()), "{raw}");
        }
    }

    /// Only `PublicSite` may refuse an address that every range check calls public.
    #[test]
    fn public_site_policy_refuses_public_addresses_of_the_own_network() {
        let own_addresses =
            ["93.184.216.34", "2606:4700:4700::1111"].map(|raw| raw.parse().unwrap());
        for (target, is_own) in [
            ("93.184.216.34", true),
            ("::ffff:93.184.216.34", true),
            ("93.184.216.35", false),
            ("2606:4700:4700::1111", true),
            ("2606:4700:4700::2222", true),
            ("2606:4700:4701::1111", false),
        ] {
            let ip: IpAddr = target.parse().unwrap();
            let own_address = |ip: IpAddr| {
                own_addresses
                    .into_iter()
                    .find(|own: &IpAddr| own.is_ipv4() == ip.is_ipv4())
            };
            assert_eq!(
                DnsPolicy::PublicSite.allows_from(ip, own_address),
                !is_own,
                "{target}"
            );
            assert!(
                DnsPolicy::PublicOnly.allows_from(ip, own_address),
                "{target}"
            );
        }
    }
}
