//! Firewall enforcement via iptables.
//!
//! This module applies iptables rules to restrict inbound traffic to LAN only, and keeps programs
//! on this speaker away from what other devices at home are managed through. The latter is because
//! of Soloist, which is closed source and could otherwise do anything with another speaker. The
//! speaker's kernel can't tell programs apart here, but Encore has no business there either.
//!
//! Fail-safe design: INPUT=DROP is only applied AFTER all ACCEPT rules
//! succeed. If any ACCEPT rule fails, INPUT stays ACCEPT to avoid lockout.

use crate::home::{GROUP, GROUP_SOUND, SERVICES};
use anyhow::Result;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tracing::{info, warn};

/// The private networks.
const HOME: [&str; 4] = [
    "192.168.0.0/16",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "169.254.0.0/16",
];

/// Apply firewall rules. Matches rootfs/etc/init.d/S01firewall.
pub fn apply() -> Result<()> {
    info!("Firewall: applying iptables rules");
    reserve_ports();

    // Test if iptables works at all
    if !iptables_ok(&["-L", "-n"]) {
        warn!("Firewall: iptables not functional, skipping firewall");
        return Ok(());
    }

    // Start with safe defaults — INPUT=ACCEPT until all rules are in place
    iptables_run(&["-P", "INPUT", "ACCEPT"]);
    iptables_run(&["-P", "FORWARD", "DROP"]);
    iptables_run(&["-P", "OUTPUT", "ACCEPT"]);

    // Flush existing rules. What keeps programs away from other devices stays if it is there, so
    // that there is no moment without it.
    let is_blocked = BLOCK.load(Ordering::Relaxed) != NO_BLOCK;
    if is_blocked {
        iptables_run(&["-F", "INPUT"]);
        iptables_run(&["-F", "FORWARD"]);
    } else {
        iptables_run(&["-F"]);
        iptables_run(&["-X"]);
    }

    // Track whether critical ACCEPT rules succeed
    let mut accepts_ok = true;

    // Allow loopback
    accepts_ok &= iptables_ok(&["-A", "INPUT", "-i", "lo", "-j", "ACCEPT"]);

    // Allow established/related — try conntrack first, fall back to state module.
    // The state module (xt_state) is the older interface and available on kernel 3.8.
    // Without this rule, outbound TCP connections (Spotify, NTP, etc.) will break
    // because SYN-ACK responses from non-LAN IPs get DROP'd.
    if !iptables_ok(&[
        "-A",
        "INPUT",
        "-m",
        "conntrack",
        "--ctstate",
        "ESTABLISHED,RELATED",
        "-j",
        "ACCEPT",
    ]) {
        if !iptables_ok(&[
            "-A",
            "INPUT",
            "-m",
            "state",
            "--state",
            "ESTABLISHED,RELATED",
            "-j",
            "ACCEPT",
        ]) {
            warn!("Firewall: neither conntrack nor state module available — outbound connections will break");
        } else {
            info!("Firewall: using state module (conntrack unavailable)");
        }
    }

    // Allow LAN ranges — these are critical
    for home in HOME {
        accepts_ok &= iptables_ok(&["-A", "INPUT", "-s", home, "-j", "ACCEPT"]);
    }

    // Allow DHCP
    let _ = iptables_ok(&[
        "-A", "INPUT", "-p", "udp", "--dport", "67:68", "-j", "ACCEPT",
    ]);

    // Allow multicast (mDNS, Spotify Connect discovery)
    let _ = iptables_ok(&["-A", "INPUT", "-d", "224.0.0.0/4", "-j", "ACCEPT"]);

    // Only apply INPUT=DROP if all critical ACCEPT rules succeeded
    if accepts_ok {
        iptables_run(&["-P", "INPUT", "DROP"]);
        info!("Firewall: rules applied (INPUT=DROP, LAN=ACCEPT)");
    } else {
        warn!("Firewall: critical ACCEPT rules failed, leaving INPUT=ACCEPT for safety");
    }

    if is_blocked || stay_away() {
        info!("Firewall: other devices' dashboards, SSH and speaker groups are blocked");
    } else {
        warn!("Firewall: could NOT block other devices' dashboards, SSH and speaker groups");
    }

    Ok(())
}

/// How other devices are blocked: not at all, by a refusal at once, or by silence.
static BLOCK: AtomicU8 = AtomicU8::new(NO_BLOCK);
const NO_BLOCK: u8 = 0;
const REFUSED: u8 = 1;
const SILENT: u8 = 2;

/// Blocks new connections from here to what other devices at home are managed through. The rules
/// only count once all of them are there. Returns whether they do.
fn stay_away() -> bool {
    let away = |rule: &str, target: &str| {
        let rule: Vec<&str> = ["-A", "away"]
            .into_iter()
            .chain(rule.split(' '))
            .chain(target.split(' '))
            .collect();
        iptables_ok(&rule)
    };
    // The program gets the same answer as if nobody was there, instead of having to wait.
    let mut how = REFUSED;
    let mut block = |rule: &str| {
        if away(rule, "-j REJECT --reject-with tcp-reset") {
            return true;
        }
        how = SILENT;
        away(rule, "-j DROP")
    };
    let is_set = iptables_ok(&["-N", "away"])
        && SERVICES
            .iter()
            .all(|port| block(&format!("-p tcp --syn --dport {port}")))
        // Only root can use the other ports, and Encore does.
        && block(&format!("-p tcp --syn --sport 1024:65535 --dport {GROUP}"))
        && iptables_ok(&["-A", "OUTPUT", "-o", "lo", "-j", "ACCEPT"])
        // The sound of groups comes from Encore's port on every speaker. This is for all
        // addresses, because some reach everyone at home at once. Ports that only root can use
        // are for answers, for example about names.
        && [(1024, GROUP_SOUND - 1), (GROUP_SOUND + 1, 65535)]
            .iter()
            .all(|(first, last)| {
                let (from, to) = (format!("{first}:{last}"), GROUP_SOUND.to_string());
                let rule = ["-A", "OUTPUT", "-p", "udp", "--sport", &from, "--dport", &to];
                iptables_ok(&[&rule[..], &["-j", "DROP"]].concat())
            })
        && HOME
            .iter()
            .all(|home| iptables_ok(&["-A", "OUTPUT", "-d", home, "-j", "away"]));
    BLOCK.store(if is_set { how } else { NO_BLOCK }, Ordering::Relaxed);
    if !is_set {
        // Half of it would be hard to understand.
        iptables_run(&["-F", "OUTPUT"]);
        iptables_run(&["-F", "away"]);
        iptables_run(&["-X", "away"]);
    }
    is_set
}

/// Tries whether other devices are really refused, and logs it if that is news. If they aren't, this
/// asks for a device that hardly anyone has.
pub fn try_block() {
    if BLOCK.load(Ordering::Relaxed) != REFUSED {
        return; // the log says so already, or silence wouldn't prove anything
    }
    static LAST: AtomicU8 = AtomicU8::new(0);
    const NOBODY: Ipv4Addr = Ipv4Addr::new(172, 31, 255, 254);
    let blocked = [SERVICES[2], GROUP].iter().all(|port| {
        let there = SocketAddr::from((NOBODY, *port));
        let tried = TcpStream::connect_timeout(&there, Duration::from_millis(700));
        tried.is_err_and(|e| e.kind() == ErrorKind::ConnectionRefused)
    });
    if LAST.swap(1 + u8::from(blocked), Ordering::Relaxed) == 1 + u8::from(blocked) {
        return;
    }
    if blocked {
        info!("Firewall: tried it, and other devices are blocked");
    } else {
        warn!("Firewall: tried it, and other devices are NOT blocked");
    }
}

/// Keeps the kernel from handing out Encore's ports to programs that don't care which one they
/// get. So whoever has one wants to be mistaken for Encore. See the guard in `spotify/room.rs`.
fn reserve_ports() {
    let ports = [SERVICES[4], SERVICES[5], GROUP, GROUP_SOUND].map(|p| p.to_string());
    if let Err(e) = std::fs::write(RESERVED, ports.join(",")) {
        warn!("Firewall: could not reserve ports: {e}");
    }
}

pub const RESERVED: &str = "/proc/sys/net/ipv4/ip_local_reserved_ports";

/// Run iptables command, return true if it succeeded.
fn iptables_ok(args: &[&str]) -> bool {
    match Command::new("/usr/sbin/iptables").args(args).output() {
        Ok(output) => {
            if output.status.success() {
                true
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                warn!("iptables {:?} failed: {}", args, stderr.trim());
                false
            }
        }
        Err(e) => {
            warn!("iptables {:?} failed to run: {}", args, e);
            false
        }
    }
}

/// Run iptables command, log failures but don't return status.
fn iptables_run(args: &[&str]) {
    iptables_ok(args);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, TcpListener, UdpSocket};

    /// How a new connection ends, coming from port `from`, or from any.
    fn knock(to: &str, port: u16, from: u16) -> ErrorKind {
        let to = SocketAddr::from((to.parse::<IpAddr>().unwrap(), port));
        let from = SocketAddr::from((Ipv4Addr::UNSPECIFIED, from));
        // It has to stay in this thread, which has a network of its own.
        let here = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        here.block_on(async {
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.bind(from).unwrap();
            let wait = Duration::from_millis(200);
            match tokio::time::timeout(wait, socket.connect(to)).await {
                Ok(tried) => tried.expect_err("nobody is there").kind(),
                Err(_) => ErrorKind::TimedOut,
            }
        })
    }

    #[test]
    #[ignore = "needs root"]
    fn other_devices_are_out_of_reach() {
        const REFUSED: ErrorKind = ErrorKind::ConnectionRefused;
        const SILENCE: ErrorKind = ErrorKind::TimedOut;
        // A network of its own for this thread, with a cable that leads nowhere.
        assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNET) }, 0);
        for command in [
            "link set lo up",
            "link add home type dummy",
            "addr add 192.168.77.1/24 dev home",
            "link set home up",
            "route add default dev home",
        ] {
            let done = Command::new("ip").args(command.split(' ')).status();
            assert!(done.unwrap().success(), "{command}");
        }
        let neighbors = ["192.168.77.2", "10.1.2.3", "172.20.0.1", "169.254.7.7"];
        for there in neighbors {
            assert_eq!(knock(there, 443, 0), SILENCE, "not blocked yet");
        }

        // It is applied again whenever that part of Encore restarts.
        for _ in 0..2 {
            apply().unwrap();
            assert_eq!(BLOCK.load(Ordering::Relaxed), super::REFUSED);
        }
        for there in neighbors {
            for port in SERVICES {
                assert_eq!(knock(there, port, 0), REFUSED, "{there}:{port}");
                assert_eq!(knock(there, port, 700), REFUSED, "not even as root");
            }
            assert_eq!(knock(there, GROUP, 0), REFUSED);
            assert_eq!(knock(there, GROUP, 700), SILENCE, "Encore may");
            // Home Assistant, and whatever else someone has.
            for port in [1883, 8883, 8123, 53] {
                assert_eq!(knock(there, port, 0), SILENCE, "{there}:{port}");
            }
        }
        // The internet, and this speaker itself.
        assert_eq!(knock("198.51.100.1", 443, 0), SILENCE);
        let own = TcpListener::bind("192.168.77.1:443").unwrap();
        TcpStream::connect(own.local_addr().unwrap()).unwrap();

        // Sound for the group only comes from Encore's port.
        let send = |from: u16, to: &str| {
            let socket = UdpSocket::bind(("0.0.0.0", from)).unwrap();
            socket.set_broadcast(true).unwrap();
            socket.send_to(b"sound", (to, GROUP_SOUND))
        };
        for to in [
            "192.168.77.2",
            "192.168.77.255",
            "255.255.255.255",
            "224.0.0.1",
        ] {
            assert!(send(GROUP_SOUND, to).is_ok(), "{to}");
            assert!(send(0, to).is_err(), "sent to {to} from another port");
        }
        assert!(send(53, "192.168.77.2").is_ok(), "an answer");
        assert!(std::fs::read_to_string(RESERVED).unwrap().contains("48200"));

        // If one rule can't be set, everything is as if there were none.
        iptables_run(&["-F", "OUTPUT"]);
        assert!(!stay_away(), "that chain is there already");
        assert_eq!(knock("192.168.77.2", 443, 0), SILENCE);
        assert_eq!(BLOCK.load(Ordering::Relaxed), NO_BLOCK);
        assert!(stay_away());
        assert_eq!(knock("192.168.77.2", 443, 0), REFUSED);
    }
}
