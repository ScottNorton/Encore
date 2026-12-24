//! Which addresses belong to a home network.

use std::net::IpAddr;

/// Whether an address can only be in a private network, never on the internet.
pub fn is_private(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => a.is_unique_local() || a.is_unicast_link_local(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_and_the_internet_are_told_apart() {
        for home in [
            "10.0.2.15",
            "172.31.0.1",
            "192.168.1.20",
            "169.254.3.4",
            "::ffff:192.168.1.20",
            "fe80::1",
            "fd12:3456::1",
        ] {
            assert!(is_private(home.parse().unwrap()), "{home}");
        }
        for elsewhere in [
            "8.8.8.8",
            "172.32.0.1",
            "192.169.1.1",
            "::ffff:8.8.8.8",
            "2001:db8::1",
            "127.0.0.1",
            "0.0.0.0",
            "224.0.0.251",
        ] {
            assert!(!is_private(elsewhere.parse().unwrap()), "{elsewhere}");
        }
    }
}
