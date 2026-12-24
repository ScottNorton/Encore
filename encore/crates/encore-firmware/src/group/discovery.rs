//! What speakers tell each other about their groups through mDNS.

use super::wire::ChannelAssignment;
use std::net::IpAddr;

/// A discovery event from mDNS (cross-platform channel type).
#[derive(Debug, Clone)]
pub struct DiscoveryEvent {
    pub peer_id: String,
    pub name: String,
    pub address: IpAddr,
    pub port: u16,
    pub group_name: String,
    pub channel: String,
}

/// Format TXT records for our mDNS advertisement.
pub fn format_txt_records(
    peer_id: &str,
    group_name: &str,
    channel: ChannelAssignment,
) -> Vec<String> {
    vec![
        format!("id={}", peer_id),
        format!("group={}", group_name),
        format!("channel={}", channel.name()),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_announcement_says_which_group() {
        let txt = format_txt_records("my-id", "Kitchen", ChannelAssignment::Right);
        assert_eq!(txt, ["id=my-id", "group=Kitchen", "channel=right"]);
    }
}
