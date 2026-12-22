//! Network address classification shared by the egress proxy and provider checks.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Returns whether `address` is publicly routable.
pub fn is_public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_ipv4(address),
        IpAddr::V6(address) => {
            if let Some(mapped) = address.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            is_public_ipv6(address)
        }
    }
}

fn is_public_ipv4(address: Ipv4Addr) -> bool {
    if address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_unspecified()
        || address.is_multicast()
        || address.is_broadcast()
        || address.is_documentation()
    {
        return false;
    }
    let octets = address.octets();
    let first = octets[0];
    let second = octets[1];
    if first == 0 {
        return false;
    }
    if first == 100 && (second & 0b1100_0000) == 64 {
        return false;
    }
    if first == 192 && second == 0 && octets[2] == 0 {
        return false;
    }
    if first == 198 && (second == 18 || second == 19) {
        return false;
    }
    if first >= 240 {
        return false;
    }
    true
}

fn is_public_ipv6(address: Ipv6Addr) -> bool {
    if address.is_loopback() || address.is_unspecified() || address.is_multicast() {
        return false;
    }
    let segments = address.segments();
    if (segments[0] & 0xfe00) == 0xfc00 {
        return false;
    }
    if (segments[0] & 0xffc0) == 0xfe80 {
        return false;
    }
    if (segments[0] & 0xffc0) == 0xfec0 {
        return false;
    }
    if segments[0] == 0x2001 && segments[1] == 0x0db8 {
        return false;
    }
    if segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0 {
        return false;
    }
    if segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001 {
        return false;
    }
    if segments[0] == 0x2001
        && (segments[1] == 0x0000
            || (segments[1] == 0x0002 && segments[2] == 0)
            || matches!(segments[1] & 0xfff0, 0x0010 | 0x0020))
    {
        return false;
    }
    if segments[0] == 0x3fff && (segments[1] & 0xf000) == 0 {
        return false;
    }
    let embedded = if segments[..6] == [0, 0, 0, 0, 0, 0]
        || (segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2..6] == [0, 0, 0, 0])
    {
        Some((segments[6], segments[7]))
    } else if segments[0] == 0x2002 {
        Some((segments[1], segments[2]))
    } else {
        None
    };
    if let Some((high, low)) = embedded {
        let [a, b] = high.to_be_bytes();
        let [c, d] = low.to_be_bytes();
        return is_public_ipv4(Ipv4Addr::new(a, b, c, d));
    }
    true
}

#[cfg(test)]
mod tests {
    use super::is_public_address;
    use std::net::IpAddr;

    #[test]
    fn public_address_check_rejects_non_public_ranges() {
        let non_public = [
            "127.0.0.1",
            "::1",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "169.254.1.1",
            "fe80::1",
            "100.64.0.1",
            "100.127.255.254",
            "0.0.0.0",
            "::",
            "224.0.0.1",
            "ff02::1",
            "255.255.255.255",
            "192.0.2.1",
            "198.51.100.1",
            "203.0.113.1",
            "2001:db8::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:172.16.0.1",
            "::ffff:192.168.1.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "::ffff:0.0.0.0",
            "::ffff:224.0.0.1",
            "::ffff:255.255.255.255",
            "::ffff:192.0.2.1",
            "::ffff:198.51.100.1",
            "::ffff:203.0.113.1",
            "100::1",
            "64:ff9b:1::a9fe:a9fe",
            "2001::1",
            "2001:2::1",
            "2001:10::1",
            "2001:1f::1",
            "2001:20::1",
            "2001:2f::1",
            "3fff::1",
            "3fff:fff::1",
        ];
        for address in non_public {
            let parsed: IpAddr = address.parse().expect("parse address");
            assert!(!is_public_address(parsed), "{address} should not be public");
        }
    }

    #[test]
    fn public_address_check_follows_ipv4_addresses_embedded_in_ipv6() {
        for refused in [
            "::127.0.0.1",
            "::10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b::c0a8:1",
            "2002:7f00:1::1",
            "2002:a00:1::1",
            "fec0::1",
        ] {
            let address: IpAddr = refused.parse().expect("address parses");
            assert!(!is_public_address(address), "{refused}");
        }
        for allowed in ["64:ff9b::808:808", "2002:808:808::1"] {
            let address: IpAddr = allowed.parse().expect("address parses");
            assert!(is_public_address(address), "{allowed}");
        }
    }

    #[test]
    fn public_address_check_accepts_public_ipv4_and_ipv6() {
        for address in [
            "8.8.8.8",
            "1.1.1.1",
            "93.184.216.34",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:8.8.8.8",
        ] {
            let parsed: IpAddr = address.parse().expect("parse address");
            assert!(is_public_address(parsed), "{address} should be public");
        }
    }
}
