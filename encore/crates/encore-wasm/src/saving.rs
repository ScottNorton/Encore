//! Saves settings. A page sends all of them back, not only the one that somebody has changed. So it
//! must have the speaker's own first, or everything else would go back to factory settings.

use crate::components::toast;
use encore_common::protocol::{ClientMsg, EncoreConfig};

/// Why nothing can be saved right now, in words for people.
pub fn obstacle(config: Option<&EncoreConfig>) -> Option<&'static str> {
    let Some(config) = config else {
        return Some("Not saved. The speaker hasn't sent its settings yet, please try again");
    };
    match config.format.cmp(&EncoreConfig::FORMAT) {
        std::cmp::Ordering::Less => Some("Not saved. Update the speaker first"),
        std::cmp::Ordering::Equal => None,
        std::cmp::Ordering::Greater => Some("Not saved. Update the app first"),
    }
}

/// Changes the settings and saves them. Returns whether that was possible. If not, a message says
/// why.
pub fn change(change: impl FnOnce(&mut EncoreConfig)) -> bool {
    let config = crate::state::with(|s| s.config.clone());
    if let Some(why) = obstacle(config.as_ref()) {
        toast::error(why);
        return false;
    }
    let Some(mut config) = config else {
        return false;
    };
    change(&mut config);
    crate::state::with_mut(|s| s.config = Some(config.clone()));
    crate::ws::send_msg(&ClientMsg::SaveConfig(Box::new(config)));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_saved_without_the_settings_of_this_very_version() {
        let from = |format| EncoreConfig {
            format,
            ..Default::default()
        };
        assert!(obstacle(None).is_some());
        assert_eq!(obstacle(Some(&from(EncoreConfig::FORMAT))), None);
        let older = obstacle(Some(&from(EncoreConfig::FORMAT - 1)));
        assert!(older.unwrap().contains("speaker"));
        let newer = obstacle(Some(&from(EncoreConfig::FORMAT + 1)));
        assert!(newer.unwrap().contains("app"));
    }
}
