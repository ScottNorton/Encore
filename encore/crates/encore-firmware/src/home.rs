//! Which addresses belong to a home network, and what speakers have there.

use std::net::IpAddr;

/// What speakers and other devices at home are managed through: SSH, the dashboard, SSH over the
/// cable, Music Assistant and the voice assistant, which has two. Encore never connects to these.
pub const SERVICES: [u16; 7] = [22, 80, 443, 2222, 8928, 10700, 6053];
/// Speaker groups: control over TCP, and sound over UDP.
pub const GROUP: u16 = 48200;
pub const GROUP_SOUND: u16 = 48201;

/// Whether an address can only be in a private network, never on the internet.
pub fn is_private(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(a) => a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => a.is_unique_local() || a.is_unicast_link_local(),
    }
}

/// The MAC address of the Wi-Fi, such as "aa:bb:cc:dd:ee:ff".
pub fn mac_address() -> Option<String> {
    let address = std::fs::read_to_string("/sys/class/net/wlan0/address").ok()?;
    let address = address.trim().to_ascii_lowercase();
    (address.len() == 17).then_some(address)
}

/// What a speaker with this name is called on the network, without ".local".
pub fn host_name(name: &str) -> String {
    let lower = name.to_lowercase();
    let dashes = lower
        .chars()
        .map(|c| if matches!(c, ' ' | '_') { '-' } else { c });
    let name: String = dashes
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .collect();
    match name.trim_matches('-') {
        "" => "encore".into(),
        name => name.into(),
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
