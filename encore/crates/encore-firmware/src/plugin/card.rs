//! Who a service is: its name, its manners, its switch and its settings.
//!
//! All of this is fixed when Encore is built. The dashboard draws the Services page from it.

use super::turns::Manners;
use encore_common::config::{parse_client_ip, EncoreConfigFile as Config};
use encore_common::service::{Change, Choice, Control, Playing, Press, Prompt};
use encore_common::service::{Service, Setting, Value};
use std::net::Ipv4Addr;

pub struct Card {
    /// Short and fixed, such as "spotify". It is part of addresses and file names.
    pub id: &'static str,
    pub name: &'static str,
    /// What it is good for, in one line.
    pub about: &'static str,
    /// Its logo has to be shown with everything it plays.
    pub has_logo: bool,
    /// The dashboard has a page for it, because it takes more than a switch.
    pub has_page: bool,
    pub manners: Manners,
    /// It must not be controlled by voice.
    pub never_spoken: bool,
    /// The other speakers of a group play the same. A service that brings speakers together itself
    /// leaves that alone.
    pub shared_in_group: bool,
    pub power: Power,
    pub fields: &'static [Field],
}

/// The switch.
pub struct Power {
    pub get: fn(&Config) -> bool,
    pub set: fn(&mut Config, bool),
    /// Whether it does something at once. Otherwise the speaker has to be restarted.
    pub at_once: bool,
}

/// A setting that people can change, and how it is read from the settings file and written to it.
pub struct Field {
    /// What it is called in the settings file.
    pub key: &'static str,
    pub name: &'static str,
    /// What it does, in a few words.
    pub hint: &'static str,
    pub kind: Kind,
}

pub enum Kind {
    Switch {
        get: fn(&Config) -> bool,
        set: fn(&mut Config, bool),
    },
    Choice {
        /// Pairs of a value and what it is called.
        options: &'static [(&'static str, &'static str)],
        get: fn(&Config) -> &str,
        set: fn(&mut Config, &'static str),
    },
    Number {
        min: u32,
        max: u32,
        /// How far one press of a button goes.
        step: u32,
        /// What it counts, such as "ms".
        unit: &'static str,
        get: fn(&Config) -> u32,
        set: fn(&mut Config, u32),
    },
    /// The IPv4 address of a single device, or nothing.
    Address {
        get: fn(&Config) -> &str,
        set: fn(&mut Config, String),
    },
    /// A key that the speaker makes. It isn't in the settings file.
    Key { is_needed: fn(&Config) -> bool },
    /// An address that somebody has to confirm at the speaker, if there is one. That isn't in the
    /// settings file either.
    Confirm {
        address: fn(&Config) -> Option<Ipv4Addr>,
    },
}

impl Card {
    /// What the dashboard gets to know, except for what only shows while it runs.
    pub fn describe(&self, config: &Config) -> Service {
        Service {
            id: self.id.into(),
            name: self.name.into(),
            about: self.about.into(),
            on: (self.power.get)(config),
            has_logo: self.has_logo,
            has_page: self.has_page,
            is_assistant: self.manners == Manners::Voice,
            settings: self
                .fields
                .iter()
                .filter_map(|f| f.describe(config))
                .collect(),
            ..Default::default()
        }
    }

    /// How to carry out a change. `None` if there is no such setting or value: whatever comes over
    /// the network is only ever compared with what is on the card.
    pub fn accept(&self, change: Change) -> Option<Box<dyn FnOnce(&mut Config)>> {
        if change.key == Change::POWER {
            let (set, Value::Switch(on)) = (self.power.set, change.value) else {
                return None;
            };
            return Some(Box::new(move |config| set(config, on)));
        }
        let field = self.fields.iter().find(|f| f.key == change.key)?;
        match (&field.kind, change.value) {
            (Kind::Switch { set, .. }, Value::Switch(on)) => {
                let set = *set;
                Some(Box::new(move |config| set(config, on)))
            }
            (Kind::Choice { options, set, .. }, Value::Choice(wanted)) => {
                let (value, _) = *options.iter().find(|(value, _)| *value == wanted)?;
                let set = *set;
                Some(Box::new(move |config| set(config, value)))
            }
            (Kind::Number { min, max, set, .. }, Value::Number(n)) => {
                let set = *set;
                (*min..=*max).contains(&n).then_some(())?;
                Some(Box::new(move |config| set(config, n)))
            }
            (Kind::Address { set, .. }, Value::Choice(text)) => {
                let (set, text) = (*set, text.trim());
                let address = match text {
                    "" => String::new(),
                    text => parse_client_ip(text)?.to_string(),
                };
                Some(Box::new(move |config| set(config, address)))
            }
            _ => None,
        }
    }

    /// What to show while it is switched off.
    pub fn off(&self) -> Playing {
        let turn_on = format!("Turn on {}", self.name);
        self.say("is off", self.about, &[(&turn_on, Press::TurnOn)])
    }

    /// What to show when it was switched on, but only starts with the speaker.
    pub fn after_restart(&self) -> Playing {
        let text = "Restart the speaker to finish. You find that in the settings, under System.";
        self.say("is almost on", text, &[])
    }

    /// What to show until it has something to say itself.
    pub fn starting(&self) -> Playing {
        self.say("is starting", "This only takes a moment.", &[])
    }

    /// What to show after it has ended by itself.
    pub fn broken(&self) -> Playing {
        let what_helps = if self.power.at_once {
            "switch it off and on again on the Services page"
        } else {
            "restart the speaker"
        };
        let text = "It ran into a problem and starts again in a moment. If it stays like this,";
        self.say("has stopped", &format!("{text} {what_helps}."), &[])
    }

    fn say(&self, how: &str, text: &str, buttons: &[(&str, Press)]) -> Playing {
        Playing {
            prompt: Prompt::new(&format!("{} {how}", self.name), text, buttons),
            ..Default::default()
        }
    }
}

impl Field {
    fn describe(&self, config: &Config) -> Option<Setting> {
        let control = match &self.kind {
            Kind::Switch { get, .. } => Control::Switch { on: get(config) },
            Kind::Choice { options, get, .. } => Control::Choice {
                value: get(config).into(),
                options: (options.iter())
                    .map(|(value, name)| Choice {
                        value: (*value).into(),
                        name: (*name).into(),
                    })
                    .collect(),
            },
            Kind::Number {
                min,
                max,
                step,
                unit,
                get,
                ..
            } => Control::Number {
                value: get(config),
                min: *min,
                max: *max,
                step: *step,
                unit: (*unit).into(),
            },
            Kind::Address { get, .. } => Control::Address {
                value: get(config).into(),
            },
            Kind::Key { is_needed } => {
                is_needed(config).then_some(())?;
                Control::Key
            }
            Kind::Confirm { address } => Control::Confirm {
                address: address(config)?.to_string(),
            },
        };
        Some(Setting {
            key: self.key.into(),
            name: self.name.into(),
            hint: self.hint.into(),
            control,
        })
    }
}

/// Every card has to pass this.
#[cfg(test)]
pub fn check(card: &Card) {
    let plain = |s: &str| {
        s.bytes()
            .all(|b| b.is_ascii_lowercase() || b == b'_' || b.is_ascii_digit())
    };
    assert!(
        !card.id.is_empty() && plain(card.id),
        "{:?} is part of addresses",
        card.id
    );
    assert!(
        !card.name.is_empty() && card.about.ends_with('.'),
        "{}",
        card.about
    );
    let mut keys: Vec<_> = card.fields.iter().map(|f| f.key).collect();
    keys.push(Change::POWER);
    keys.sort();
    let all = keys.len();
    keys.dedup();
    assert_eq!(keys.len(), all, "two settings with the same key");
    assert!(keys.iter().all(|key| plain(key)), "{keys:?}");

    let mut config = Config::default();
    let tried = |config: &mut Config, key: &str, value: Value| {
        let key = key.to_string();
        let accepted = card.accept(Change { key, value });
        accepted.map(|change| change(config)).is_some()
    };
    for on in [false, true] {
        assert!(tried(&mut config, Change::POWER, Value::Switch(on)));
        assert_eq!(card.describe(&config).on, on);
    }
    for field in card.fields {
        if let Kind::Key { .. } | Kind::Confirm { .. } = field.kind {
            // It isn't a setting: that takes somebody at the speaker.
            for value in ["AAAA", "192.168.1.10"].map(|v| Value::Choice(v.into())) {
                assert!(!tried(&mut config, field.key, value));
            }
            for value in [Value::Switch(true), Value::Number(1)] {
                assert!(!tried(&mut config, field.key, value));
            }
            continue;
        }
        let now = |config: &Config| {
            let mut settings = card.describe(config).settings.into_iter();
            settings.find(|s| s.key == field.key).unwrap().control
        };
        match now(&config) {
            Control::Switch { .. } => {
                for on in [false, true] {
                    assert!(tried(&mut config, field.key, Value::Switch(on)));
                    assert_eq!(now(&config), Control::Switch { on });
                }
                assert!(!tried(&mut config, field.key, Value::Choice("true".into())));
            }
            Control::Choice { value, options } => {
                assert!(
                    options.iter().any(|o| o.value == value),
                    "{value:?} isn't on the list"
                );
                for option in options {
                    assert!(tried(
                        &mut config,
                        field.key,
                        Value::Choice(option.value.clone())
                    ));
                    assert!(
                        matches!(now(&config), Control::Choice { value, .. } if value == option.value)
                    );
                }
                for odd in ["", "../x", "a\nb"] {
                    assert!(!tried(&mut config, field.key, Value::Choice(odd.into())));
                }
                assert!(!tried(&mut config, field.key, Value::Switch(true)));
            }
            Control::Number {
                value, min, max, ..
            } => {
                assert!((min..=max).contains(&value), "{value} is out of range");
                for n in [min, max] {
                    assert!(tried(&mut config, field.key, Value::Number(n)));
                    assert!(matches!(now(&config), Control::Number { value, .. } if value == n));
                }
                for odd in [min.checked_sub(1), max.checked_add(1)]
                    .into_iter()
                    .flatten()
                {
                    assert!(!tried(&mut config, field.key, Value::Number(odd)));
                }
                assert!(!tried(&mut config, field.key, Value::Switch(true)));
            }
            Control::Address { .. } => {
                for address in ["192.0.2.7", ""] {
                    assert!(tried(&mut config, field.key, Value::Choice(address.into())));
                    let value = address.to_string();
                    assert_eq!(now(&config), Control::Address { value });
                }
                for no in [
                    "0.0.0.0",
                    "192.0.2.0/24",
                    "home.local",
                    "::1",
                    "255.255.255.255",
                ] {
                    assert!(
                        !tried(&mut config, field.key, Value::Choice(no.into())),
                        "{no}"
                    );
                }
            }
            Control::Key | Control::Confirm { .. } | Control::Unknown => {
                panic!("{} can't be changed", field.key)
            }
        }
    }
    let before = toml::to_string(&config).unwrap();
    for key in ["", "nonsense", "name", "wifi_password"] {
        assert!(!tried(&mut config, key, Value::Switch(true)), "{key}");
        assert!(!tried(&mut config, key, Value::Choice("x".into())), "{key}");
    }
    assert!(!tried(
        &mut config,
        Change::POWER,
        Value::Choice("true".into())
    ));
    assert_eq!(toml::to_string(&config).unwrap(), before);
}
