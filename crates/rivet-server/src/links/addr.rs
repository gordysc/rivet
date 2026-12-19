//! Pure IP address safety checks for outbound link preview fetches.
//!
//! Every resolved address of a target host (and every redirect target) must pass
//! [`is_public_ip`](crate::links::addr::is_public_ip) before the server opens a socket. Tests can
//! opt specific loopback `(ip, port)` targets in through `AppOptions`, never through environment
//! variables.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

/// Returns `true` only when `ip` is a globally routable public address safe to contact from a
/// self-hosted server.
///
/// Refuses loopback, private (RFC 1918), link-local (including cloud metadata `169.254.169.254`),
/// unique local (`fc00::/7`, including `fd00:ec2::254`), CGNAT (`100.64.0.0/10`, including
/// `100.100.100.200`), multicast, broadcast, unspecified, documentation, benchmarking, reserved,
/// IPv4-mapped (`::ffff:0:0/96`), IPv4-compatible (`::/96`), IPv4-translated (`::ffff:0:0:0/96`),
/// Teredo, discard, ORCHID, and NAT64 (`64:ff9b::/96`) or 6to4 (`2002::/16`) addresses that embed
/// a non-public IPv4 address.
#[must_use]
pub fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

/// Returns `true` when `addr` is permitted for a fetch with `scheme` (`"http"` or `"https"`).
///
/// Production always passes an empty `allowed_loopback_targets`, so only public addresses on the
/// scheme's default port (80 or 443) are accepted. Tests may pass specific loopback `(ip, port)`
/// targets via `AppOptions` to exercise local page servers without relaxing checks for any other
/// private or non-loopback address.
#[must_use]
pub(crate) fn is_allowed_target(addr: SocketAddr, scheme: &str, allowed_loopback_targets: &[SocketAddr]) -> bool {
    let default_port = match scheme {
        "http" => 80,
        "https" => 443,
        _ => return false,
    };
    if is_public_ip(addr.ip()) && addr.port() == default_port {
        return true;
    }
    addr.ip().is_loopback() && allowed_loopback_targets.contains(&addr)
}

/// Checks an IPv4 address against all non-public and special-purpose ranges (RFC 6890).
#[must_use]
fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    // 0.0.0.0/8: "this network" / unspecified (RFC 1122).
    if a == 0 {
        return false;
    }
    // 10.0.0.0/8: private use (RFC 1918).
    if a == 10 {
        return false;
    }
    // 100.64.0.0/10: CGNAT / shared address space (RFC 6598); also covers Alibaba Cloud metadata 100.100.100.200.
    if a == 100 && (b & 0b1100_0000) == 64 {
        return false;
    }
    // 127.0.0.0/8: loopback (RFC 1122).
    if a == 127 {
        return false;
    }
    // 169.254.0.0/16: link-local (RFC 3927); covers AWS/GCP/Azure/OpenStack metadata 169.254.169.254.
    if a == 169 && b == 254 {
        return false;
    }
    // 172.16.0.0/12: private use (RFC 1918).
    if a == 172 && (b & 0b1111_0000) == 16 {
        return false;
    }
    // 192.0.0.0/24: IETF protocol assignments (RFC 6890).
    if a == 192 && b == 0 && c == 0 {
        return false;
    }
    // 192.0.2.0/24: TEST-NET-1 documentation (RFC 5737).
    if a == 192 && b == 0 && c == 2 {
        return false;
    }
    // 192.88.99.0/24: deprecated 6to4 relay anycast (RFC 7526).
    if a == 192 && b == 88 && c == 99 {
        return false;
    }
    // 192.168.0.0/16: private use (RFC 1918).
    if a == 192 && b == 168 {
        return false;
    }
    // 198.18.0.0/15: network interconnect benchmarking (RFC 2544).
    if a == 198 && (b & 0b1111_1110) == 18 {
        return false;
    }
    // 198.51.100.0/24: TEST-NET-2 documentation (RFC 5737).
    if a == 198 && b == 51 && c == 100 {
        return false;
    }
    // 203.0.113.0/24: TEST-NET-3 documentation (RFC 5737).
    if a == 203 && b == 0 && c == 113 {
        return false;
    }
    // 224.0.0.0/4: multicast (RFC 5771), 240.0.0.0/4: reserved (RFC 1112), 255.255.255.255: broadcast.
    if a >= 224 {
        return false;
    }
    true
}

/// Checks an IPv6 address against special-purpose ranges and embedded IPv4 transitions (RFC 6890).
#[must_use]
fn is_public_v6(ip: Ipv6Addr) -> bool {
    let s = ip.segments();

    // ::/96 covers unspecified (::), loopback (::1), and deprecated IPv4-compatible addresses.
    if s[0..6] == [0, 0, 0, 0, 0, 0] {
        return false;
    }
    // ::ffff:0:0/96: IPv4-mapped IPv6 addresses are always refused.
    if s[0..5] == [0, 0, 0, 0, 0] && s[5] == 0xffff {
        return false;
    }
    // ::ffff:0:0:0/96: IPv4-translated addresses (RFC 2765).
    if s[0..4] == [0, 0, 0, 0] && s[4] == 0xffff && s[5] == 0 {
        return false;
    }
    // 64:ff9b::/96: Well-Known NAT64 prefix (RFC 6052) — allow only when the embedded IPv4 is public.
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0 && s[3] == 0 && s[4] == 0 && s[5] == 0 {
        let embedded = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return is_public_v4(embedded);
    }
    // 64:ff9b:1::/48: Local-Use NAT64 prefix (RFC 8215).
    if s[0] == 0x0064 && s[1] == 0xff9b && s[2] == 0x0001 {
        return false;
    }
    // 100::/64: discard-only prefix (RFC 6666).
    if s[0] == 0x0100 && s[1] == 0 && s[2] == 0 && s[3] == 0 {
        return false;
    }
    // fc00::/7: unique local addresses (RFC 4193); includes AWS IPv6 metadata fd00:ec2::254.
    if (s[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    // fe80::/10: link-local unicast (RFC 4291).
    if (s[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    // fec0::/10: deprecated site-local unicast (RFC 3879).
    if (s[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    // ff00::/8: multicast (RFC 4291).
    if (s[0] & 0xff00) == 0xff00 {
        return false;
    }
    // 2002::/16: 6to4 (RFC 3056) — allow only when the embedded IPv4 is public.
    if s[0] == 0x2002 {
        let embedded = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        return is_public_v4(embedded);
    }
    // All remaining globally routable unicast addresses live inside 2000::/3 (IANA IPv6 registry).
    if (s[0] & 0xe000) != 0x2000 {
        return false;
    }
    // 2001::/32: Teredo tunneling (RFC 4380).
    if s[0] == 0x2001 && s[1] == 0x0000 {
        return false;
    }
    // 2001:2::/48: benchmarking (RFC 5180).
    if s[0] == 0x2001 && s[1] == 0x0002 && s[2] == 0x0000 {
        return false;
    }
    // 2001:10::/28 and 2001:20::/28: ORCHID / ORCHIDv2 (RFC 4843, RFC 7343).
    if s[0] == 0x2001 && ((s[1] & 0xfff0) == 0x0010 || (s[1] & 0xfff0) == 0x0020) {
        return false;
    }
    // 2001:30::/28: Drone Remote ID Protocol (RFC 9374).
    if s[0] == 0x2001 && (s[1] & 0xfff0) == 0x0030 {
        return false;
    }
    // 2001:db8::/32: documentation (RFC 3849).
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return false;
    }
    // 3fff::/20: documentation (RFC 9637).
    if s[0] == 0x3fff && (s[1] & 0xf000) == 0 {
        return false;
    }
    true
}

/// Thorough unit tests for IPv4 and IPv6 address classification and test allowlist scoping.
#[cfg(test)]
mod tests {
    use super::*;

    /// Parses `s` into an `IpAddr` for concise test assertions.
    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    /// Every special-purpose IPv4 range and boundary is refused, while adjacent public IPs pass.
    #[test]
    fn ipv4_special_and_public_ranges() {
        let refused = [
            // Unspecified / "this network" 0.0.0.0/8
            "0.0.0.0",
            "0.255.255.255",
            // RFC 1918 10.0.0.0/8
            "10.0.0.0",
            "10.0.0.1",
            "10.255.255.255",
            // CGNAT 100.64.0.0/10 & Alibaba Cloud metadata
            "100.64.0.0",
            "100.100.100.200",
            "100.127.255.255",
            // Loopback 127.0.0.0/8
            "127.0.0.1",
            "127.0.0.2",
            "127.255.255.254",
            // Link-local 169.254.0.0/16 & cloud metadata
            "169.254.0.1",
            "169.254.169.254",
            "169.254.170.2",
            "169.254.255.255",
            // RFC 1918 172.16.0.0/12
            "172.16.0.0",
            "172.20.1.5",
            "172.31.255.255",
            // IETF protocol assignments 192.0.0.0/24
            "192.0.0.1",
            "192.0.0.255",
            // Documentation TEST-NET-1 192.0.2.0/24
            "192.0.2.0",
            "192.0.2.1",
            // Deprecated 6to4 relay anycast 192.88.99.0/24
            "192.88.99.1",
            // RFC 1918 192.168.0.0/16
            "192.168.0.1",
            "192.168.255.255",
            // Benchmarking 198.18.0.0/15
            "198.18.0.0",
            "198.19.255.255",
            // Documentation TEST-NET-2 198.51.100.0/24
            "198.51.100.42",
            // Documentation TEST-NET-3 203.0.113.0/24
            "203.0.113.7",
            // Multicast 224.0.0.0/4
            "224.0.0.1",
            "239.255.255.255",
            // Reserved 240.0.0.0/4 & broadcast
            "240.0.0.0",
            "250.1.2.3",
            "255.255.255.255",
        ];
        for addr in refused {
            assert!(!is_public_ip(ip(addr)), "{addr} must be refused");
        }

        let allowed = [
            "1.1.1.1",
            "8.8.8.8",
            "9.255.255.255",
            "11.0.0.1",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.1",
            "126.255.255.255",
            "128.0.0.1",
            "169.253.255.255",
            "169.255.0.1",
            "172.15.255.255",
            "172.32.0.1",
            "192.0.1.1",
            "192.167.255.255",
            "192.169.0.1",
            "198.17.255.255",
            "198.20.0.1",
            "223.255.255.255",
        ];
        for addr in allowed {
            assert!(is_public_ip(ip(addr)), "{addr} should be allowed");
        }
    }

    /// IPv6 special ranges, IPv4-mapped/compatible, NAT64, 6to4, ULA, link-local, and metadata are checked.
    #[test]
    fn ipv6_special_and_public_ranges() {
        let refused = [
            // Unspecified & loopback
            "::",
            "::1",
            // IPv4-compatible (always refused, even when embedding a public IPv4)
            "::127.0.0.1",
            "::10.0.0.1",
            "::8.8.8.8",
            // IPv4-mapped (always refused, even when embedding a public IPv4)
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:8.8.8.8",
            // IPv4-translated
            "::ffff:0:127.0.0.1",
            "::ffff:0:8.8.8.8",
            // NAT64 embedding non-public IPv4
            "64:ff9b::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::100.64.0.1",
            "64:ff9b::192.168.1.1",
            // Local-use NAT64
            "64:ff9b:1::93.184.216.34",
            // 6to4 embedding non-public IPv4 (10.0.0.1, 127.0.0.1, 169.254.169.254, 192.168.1.1)
            "2002:0a00:0001::1",
            "2002:7f00:0001::1",
            "2002:a9fe:a9fe::1",
            "2002:c0a8:0101::1",
            // Discard
            "100::1",
            // Teredo
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            // Benchmarking
            "2001:2::1",
            // ORCHID / ORCHIDv2 / Drone
            "2001:10::1",
            "2001:20::1",
            "2001:30::1",
            // Documentation (RFC 3849 & RFC 9637)
            "2001:db8::1",
            "2001:db8:ffff::1",
            "3fff::1",
            "3fff:0fff::1",
            // Unique local (including AWS IPv6 metadata)
            "fc00::1",
            "fd00::1",
            "fd00:ec2::254",
            // Link-local & deprecated site-local
            "fe80::1",
            "febf::1",
            "fec0::1",
            // Multicast
            "ff00::1",
            "ff02::1",
            // Unallocated / reserved outside 2000::/3
            "1000::1",
            "4000::1",
            "8000::1",
            "e000::1",
        ];
        for addr in refused {
            assert!(!is_public_ip(ip(addr)), "{addr} must be refused");
        }

        let allowed = [
            // Ordinary global unicast (Cloudflare, Google, RIPE, etc.)
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4001:824::200e",
            "3fff:1000::1",
            // NAT64 embedding a public IPv4 (93.184.216.34)
            "64:ff9b::93.184.216.34",
            // 6to4 embedding a public IPv4 (93.184.216.34 = 0x5db8:0xd822)
            "2002:5db8:d822::1",
        ];
        for addr in allowed {
            assert!(is_public_ip(ip(addr)), "{addr} should be allowed");
        }
    }

    /// Test loopback allowlist permits only exact loopback `(ip, port)` entries and never relaxes private IPs.
    #[test]
    fn allowed_target_checks_ports_and_loopback_allowlist() {
        let local_ok: SocketAddr = "127.0.0.1:41234".parse().unwrap();
        let local_other: SocketAddr = "127.0.0.1:41235".parse().unwrap();
        let public_http: SocketAddr = "93.184.216.34:80".parse().unwrap();
        let public_https: SocketAddr = "93.184.216.34:443".parse().unwrap();
        let public_alt: SocketAddr = "93.184.216.34:8080".parse().unwrap();
        let private_http: SocketAddr = "10.0.0.1:80".parse().unwrap();

        // Production (empty allowlist): only public IPs on default ports.
        assert!(is_allowed_target(public_http, "http", &[]));
        assert!(is_allowed_target(public_https, "https", &[]));
        assert!(!is_allowed_target(public_http, "https", &[]));
        assert!(!is_allowed_target(public_alt, "http", &[]));
        assert!(!is_allowed_target(local_ok, "http", &[]));
        assert!(!is_allowed_target(private_http, "http", &[]));

        // Test allowlist: allows only the exact loopback socket, never other ports or private IPs.
        let allow = [local_ok, private_http];
        assert!(is_allowed_target(local_ok, "http", &allow));
        assert!(!is_allowed_target(local_other, "http", &allow));
        // Even if a non-loopback private IP were passed in `allow`, it is still refused.
        assert!(!is_allowed_target(private_http, "http", &allow));
    }
}
