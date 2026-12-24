//! Where a speaker is on the network.

use encore_common::app_link::LinkError;
use std::fmt;
use std::net::Ipv6Addr;

const HTTPS: u16 = 443;

fn is_shared(host: &str) -> bool {
    matches!(host, "192.168.43.1" | "10.55.55.1")
}

/// A checked host and port. As text it is the key a speaker is remembered under.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Address {
    host: String,
    port: u16,
}

impl Address {
    /// Reads what somebody typed: an IP address or hostname, with a port if it is not 443.
    pub fn parse(text: &str) -> Result<Self, LinkError> {
        let text = text.trim();
        let text = text
            .strip_prefix("https://")
            .or_else(|| text.strip_prefix("http://"))
            .unwrap_or(text);
        let text = text.strip_suffix('/').unwrap_or(text);

        let (host, port) = if let Some(rest) = text.strip_prefix('[') {
            let (host, after) = rest.split_once(']').ok_or(LinkError::BadAddress)?;
            host.parse::<Ipv6Addr>()
                .map_err(|_| LinkError::BadAddress)?;
            match after {
                "" => (host, None),
                _ => (host, Some(after.strip_prefix(':').unwrap_or("bad"))),
            }
        } else if text.parse::<Ipv6Addr>().is_ok() {
            (text, None)
        } else {
            let (host, port) = match text.split_once(':') {
                Some((host, port)) => (host, Some(port)),
                None => (text, None),
            };
            let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_');
            if host.is_empty() || host.len() > 253 || !host.bytes().all(allowed) {
                return Err(LinkError::BadAddress);
            }
            (host, port)
        };
        let port = match port {
            Some(port) => port.parse().map_err(|_| LinkError::BadAddress)?,
            None => HTTPS,
        };
        if port == 0 {
            return Err(LinkError::BadAddress);
        }
        Ok(Self {
            host: host.trim_end_matches('.').to_ascii_lowercase(),
            port,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    /// Every speaker has these addresses on its own Wi-Fi and over USB, so they say nothing
    /// about which one it is.
    pub fn is_shared(&self) -> bool {
        is_shared(&self.host)
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]", self.host)?;
        } else {
            write!(f, "{}", self.host)?;
        }
        if self.port != HTTPS {
            write!(f, ":{}", self.port)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_addresses() {
        let is = |typed: &str, meant: &str| {
            assert_eq!(Address::parse(typed).unwrap().to_string(), meant, "{typed}")
        };
        is("192.168.1.5", "192.168.1.5");
        is(" https://Encore.local/ ", "encore.local");
        is("http://192.168.1.5", "192.168.1.5");
        is("encore.local.", "encore.local");
        is("192.168.1.5:443", "192.168.1.5");
        is("192.168.1.5:8443", "192.168.1.5:8443");
        is("fe80::1", "[fe80::1]");
        is("[fe80::1]:8443", "[fe80::1]:8443");
    }

    #[test]
    fn anything_else_is_refused() {
        for typed in [
            "",
            "a b",
            "me@host",
            "host/path",
            "host\r\nX: y",
            "host:",
            "host:0",
            "host:99999",
            "[host]",
            "[fe80::1]x",
        ] {
            assert_eq!(
                Address::parse(typed),
                Err(LinkError::BadAddress),
                "{typed:?}"
            );
        }
    }
}
