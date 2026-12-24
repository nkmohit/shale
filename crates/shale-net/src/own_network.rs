//! Recognizes addresses of this computer and its network that look public.
//!
//! The ranges in [`crate::ip`] cannot tell them apart. A computer with IPv6
//! usually has a globally routable address, and so has every other device in its
//! network, so a web page could redirect to `http://[that address]:3000/`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};

/// Returns `true` if `ip` belongs to this computer, or is an IPv6 address in the
/// same `/64` network.
///
/// The answer comes from the operating system at the time of the call, so it
/// follows network changes. An address without a route gives `false`: it cannot
/// be connected to either.
///
/// Not recognized, because the operating system does not reveal them this way:
/// the public IPv4 address of a router, and other devices in a network that gives
/// them public IPv4 addresses.
#[must_use]
pub fn is_on_own_network(ip: IpAddr) -> bool {
    is_on_network_of(ip, source_address_for)
}

/// [`is_on_own_network`] with the lookup of the own address passed in, so that tests
/// do not depend on the network of the computer that runs them.
pub(crate) fn is_on_network_of(
    ip: IpAddr,
    source_address_for: impl FnOnce(IpAddr) -> Option<IpAddr>,
) -> bool {
    let ip = ip.to_canonical();
    source_address_for(ip).is_some_and(|source| shares_network(source, ip))
}

/// The local address a connection to `ip` would come from. For an address of this
/// computer, that is the address itself.
///
/// Connecting a UDP socket only selects a route. It sends nothing and does not
/// wait.
pub(crate) fn source_address_for(ip: IpAddr) -> Option<IpAddr> {
    let any_address = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    // Any port other than 0 will do, since no packet leaves.
    const UNUSED_PORT: u16 = 9;
    let socket = UdpSocket::bind((any_address, 0)).ok()?;
    socket.connect((ip, UNUSED_PORT)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

fn shares_network(source: IpAddr, target: IpAddr) -> bool {
    match (source, target) {
        // A network that assigns its own addresses uses one `/64` per link.
        (IpAddr::V6(source), IpAddr::V6(target)) => {
            source.segments()[..4] == target.segments()[..4]
        }
        _ => source == target,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_address_and_ipv6_neighbours_share_the_network() {
        for (source, target, expected) in [
            ("203.0.113.7", "203.0.113.7", true),
            ("203.0.113.7", "203.0.113.8", false),
            ("192.168.1.5", "203.0.113.7", false),
            ("2001:db8:1:2::5", "2001:db8:1:2::5", true),
            ("2001:db8:1:2::5", "2001:db8:1:2:aaaa::1", true),
            ("2001:db8:1:2::5", "2001:db8:1:3::5", false),
        ] {
            assert_eq!(
                shares_network(source.parse().unwrap(), target.parse().unwrap()),
                expected,
                "{source} -> {target}"
            );
        }
    }

    /// Uses the real addresses of the computer that runs the test. The remote
    /// addresses are reserved for documentation, and nothing is sent to them.
    #[test]
    fn the_operating_system_reports_own_addresses() {
        assert!(is_on_own_network("127.0.0.1".parse().unwrap()));
        assert!(is_on_own_network("::ffff:127.0.0.1".parse().unwrap()));
        for remote in ["192.0.2.1", "2001:db8::1"] {
            let remote: IpAddr = remote.parse().unwrap();
            assert!(!is_on_own_network(remote), "{remote}");
            if let Some(own) = source_address_for(remote) {
                assert!(is_on_own_network(own), "{own}");
            }
        }
    }
}
