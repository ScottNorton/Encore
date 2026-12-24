//! Subsystem vitality classification.
//!
//! Vital subsystems are started again however often they crash. The others
//! (Spotify, Bluetooth) are given up after a few times, and the rest carries on.

/// Subsystems that must never stop. "services" isn't a music service, but
/// decides which of them may play.
pub const VITAL_SUBSYSTEMS: &[&str] = &["watchdog", "network", "web", "audio", "services"];

/// Check if a subsystem name is vital
pub fn is_vital(name: &str) -> bool {
    VITAL_SUBSYSTEMS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vital_subsystems_are_vital() {
        assert!(is_vital("watchdog"));
        assert!(is_vital("network"));
        assert!(is_vital("web"));
        assert!(is_vital("audio"));
        assert!(is_vital("services"));
    }

    #[test]
    fn non_vital_subsystems_are_not_vital() {
        assert!(!is_vital("spotify"));
        assert!(!is_vital("bluetooth"));
        assert!(!is_vital("wyoming"));
        assert!(!is_vital("homeassistant"));
        assert!(!is_vital("led"));
        assert!(!is_vital("mcu"));
        assert!(!is_vital(""));
        assert!(!is_vital("nonexistent"));
    }
}
