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
use std::fmt::Display;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::process::Command;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tracing::{info, warn};

/// The private networks.
const HOME: [&str; 4] = [
    "192.168.0.0/16",
    "10.0.0.0/8",
    "172.16.0.0/12",
    "169.254.0.0/16",
];

/// The rules that are there after setting them up. Encore isn't the only one who does that: a script
/// sets up its own shortly after the start.
struct Firewall {
    /// As they were when all was well. `None` if something couldn't be set.
    rules: Option<Rules>,
    /// Whoever tries to get to another device gets an answer at once, and not just silence.
    refuses: bool,
    /// How often they were set up again, without being complete the next time.
    attempts: u32,
}

static FIREWALL: Mutex<Firewall> = Mutex::new(Firewall {
    rules: None,
    refuses: false,
    attempts: 0,
});

/// Apply firewall rules. Matches rootfs/etc/init.d/S01firewall.
pub fn apply() -> Result<()> {
    FIREWALL.lock().unwrap_or_else(|e| e.into_inner()).apply();
    Ok(())
}

/// Sets the rules up again if some are missing. This has to be called again and again. It takes a
/// while, and does nothing if another call is still at it.
pub fn look_after() {
    if let Ok(mut firewall) = FIREWALL.try_lock() {
        firewall.look_after();
    }
}

impl Firewall {
    /// What is missing, if anything is. Rules that someone has added are fine.
    fn missing(&self) -> Option<Rules> {
        let missing = match &self.rules {
            Some(rules) => rules.without(&Rules::now().unwrap_or_default()),
            None => return Some(Rules::default()),
        };
        (!missing.0.is_empty()).then_some(missing)
    }

    fn look_after(&mut self) {
        if self.missing().is_none() {
            self.attempts = 0;
            return;
        }
        // It won't get better, and each attempt writes to the log.
        if self.attempts >= 3 {
            return;
        }
        // Whoever is setting up rules right now can finish.
        std::thread::sleep(PATIENCE);
        let Some(missing) = self.missing() else {
            return;
        };
        self.attempts += 1;
        let were_there = self.rules.is_some();
        self.apply();
        if !were_there || self.rules.is_none() {
            return; // the log says so already
        }
        if missing
            .0
            .iter()
            .any(|(chain, _)| chain == "OUTPUT" || chain == "away")
        {
            warn!("Firewall: the block of other devices was gone, and is back");
        } else {
            warn!("Firewall: some rules were gone or different, and are back");
        }
    }

    fn apply(&mut self) {
        info!("Firewall: applying iptables rules");
        reserve_ports();
        let before = self.rules.take();

        // Test if iptables works at all
        if !iptables_ok(&["-L", "-n"]) {
            warn!("Firewall: iptables not functional, skipping firewall");
            return;
        }

        let accepts = accept_home();
        // It stays if it is there, so that there is no moment without it.
        let is_blocked = before.is_some_and(|rules| {
            let now = Rules::now().unwrap_or_default();
            rules.of(&["OUTPUT", "away"]).without(&now).0.is_empty()
        });
        let is_blocked = is_blocked || {
            let refuses = set_block(&SERVICES);
            self.refuses = refuses == Some(true);
            refuses.is_some()
        };
        if is_blocked {
            info!("Firewall: other devices' dashboards, SSH and speaker groups are blocked");
        } else {
            warn!("Firewall: could NOT block other devices' dashboards, SSH and speaker groups");
        }

        // If someone else was at work in the meantime, this isn't how it should be.
        self.rules = Rules::now().filter(|now| {
            let has = |chain, least| now.of(&[chain]).0.len() > least;
            is_blocked
                && accepts.is_some_and(|accepts| now.let_in(&accepts))
                && has("OUTPUT", 3 + HOME.len())
                && has("away", SERVICES.len() + 1)
        });
    }
}

/// How long to wait for others who are setting up rules.
const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 100 } else { 5000 });

/// What `iptables` prints for each chain: its policy, and its rules.
#[derive(Default)]
struct Rules(Vec<(String, String)>);

impl Rules {
    fn now() -> Option<Rules> {
        let list = iptables(&["-n", "-L"]).output().ok()?;
        let is_there = list.status.success();
        is_there.then(|| Rules::read(&String::from_utf8_lossy(&list.stdout)))
    }

    fn read(list: &str) -> Rules {
        let (mut rules, mut chain) = (Vec::new(), "");
        for line in list.lines().map(str::trim) {
            if let Some(head) = line.strip_prefix("Chain ") {
                let (name, rest) = head.split_once(' ').unwrap_or((head, ""));
                chain = name;
                // Others say how often they are used, which isn't theirs.
                let policy = if rest.starts_with("(policy") {
                    rest
                } else {
                    ""
                };
                rules.push((chain.to_string(), policy.to_string()));
            } else if !line.is_empty() && !line.starts_with("target ") {
                rules.push((chain.to_string(), line.to_string()));
            }
        }
        Rules(rules)
    }

    fn of(&self, chains: &[&str]) -> Rules {
        let all = self.0.iter();
        let these = all.filter(|(chain, _)| chains.contains(&chain.as_str()));
        Rules(these.cloned().collect())
    }

    /// Whether all of `accepts` are let in, and what comes from this speaker itself. That rule looks
    /// like one for everything, so it can only be counted, together with the policy.
    fn let_in(&self, accepts: &[&str]) -> bool {
        let input = self.of(&["INPUT"]).0;
        let is_in = |what: &&str| input.iter().any(|(_, rule)| rule.contains(*what));
        accepts.iter().all(is_in) && input.len() >= accepts.len() + 2
    }

    /// Those that `other` doesn't have. Rules can be there more than once.
    fn without(&self, other: &Rules) -> Rules {
        let mut others = other.0.clone();
        let mut rest = self.0.clone();
        rest.retain(|rule| match others.iter().position(|o| o == rule) {
            Some(i) => {
                others.swap_remove(i);
                false
            }
            None => true,
        });
        Rules(rest)
    }
}

/// Lets in what comes from home, and nothing else. Returns what `iptables` shows for each of these
/// rules, or `None` if one that matters couldn't be set.
fn accept_home() -> Option<Vec<&'static str>> {
    // Start with safe defaults — INPUT=ACCEPT until all rules are in place. If not even that works,
    // the rules that are there have to stay, or nobody might get in any more.
    if !iptables_ok(&["-P", "INPUT", "ACCEPT"]) {
        return None;
    }
    iptables_run(&["-P", "FORWARD", "DROP"]);
    iptables_run(&["-P", "OUTPUT", "ACCEPT"]);

    // Flush existing rules
    iptables_run(&["-F", "INPUT"]);
    iptables_run(&["-F", "FORWARD"]);

    // Track whether critical ACCEPT rules succeed
    let mut accepts_ok = true;

    // Allow loopback
    accepts_ok &= iptables_ok(&["-A", "INPUT", "-i", "lo", "-j", "ACCEPT"]);

    // Allow established/related — try conntrack first, fall back to state module.
    // The state module (xt_state) is the older interface and available on kernel 3.8.
    // Without this rule, outbound TCP connections (Spotify, NTP, etc.) will break
    // because SYN-ACK responses from non-LAN IPs get DROP'd.
    let mut answers_ok = true;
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
            answers_ok = false;
        } else {
            info!("Firewall: using state module (conntrack unavailable)");
        }
    }

    // Allow LAN ranges — these are critical
    for home in HOME {
        accepts_ok &= iptables_ok(&["-A", "INPUT", "-s", home, "-j", "ACCEPT"]);
    }

    // Allow DHCP
    let dhcp_ok = iptables_ok(&[
        "-A", "INPUT", "-p", "udp", "--dport", "67:68", "-j", "ACCEPT",
    ]);

    // Allow multicast (mDNS, Spotify Connect discovery)
    let multicast_ok = iptables_ok(&["-A", "INPUT", "-d", "224.0.0.0/4", "-j", "ACCEPT"]);

    // Only apply INPUT=DROP if all critical ACCEPT rules succeeded
    if accepts_ok {
        iptables_run(&["-P", "INPUT", "DROP"]);
        info!("Firewall: rules applied (INPUT=DROP, LAN=ACCEPT)");
    } else {
        warn!("Firewall: critical ACCEPT rules failed, leaving INPUT=ACCEPT for safety");
    }

    let others = [
        (answers_ok, "ESTABLISHED"),
        (dhcp_ok, "dpts:67:68"),
        (multicast_ok, "224.0.0.0/4"),
    ];
    let others = others.into_iter().filter(|(ok, _)| *ok);
    accepts_ok.then(|| {
        HOME.into_iter()
            .chain(others.map(|(_, what)| what))
            .collect()
    })
}

fn clear_block() {
    for rule in [["-F", "OUTPUT"], ["-F", "away"], ["-X", "away"]] {
        // The chain may not be there.
        let _ = iptables(&rule).output();
    }
}

/// Blocks new connections from here to what other devices at home are managed through. The rules
/// only count once all of them are there. If one can't be set, there are none. Otherwise, this
/// returns whether whoever tries gets an answer at once.
fn set_block(services: &[impl Display]) -> Option<bool> {
    clear_block();
    let away = |rule: &str, target: &str| {
        let rule: Vec<&str> = ["-A", "away"]
            .into_iter()
            .chain(rule.split(' '))
            .chain(target.split(' '))
            .collect();
        iptables_ok(&rule)
    };
    // The program gets the same answer as if nobody was there, instead of having to wait.
    let mut refuses = true;
    let mut block = |rule: &str| {
        if away(rule, "-j REJECT --reject-with tcp-reset") {
            return true;
        }
        refuses = false;
        away(rule, "-j DROP")
    };
    let is_set = iptables_ok(&["-N", "away"])
        && services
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
    if !is_set {
        clear_block();
    }
    is_set.then_some(refuses)
}

/// Tries whether other devices are really refused, and logs it if that is news. If they aren't, this
/// asks for a device that hardly anyone has.
pub fn try_block() {
    let mut firewall = FIREWALL.lock().unwrap_or_else(|e| e.into_inner());
    firewall.look_after();
    let refuses = firewall.refuses && firewall.rules.is_some();
    drop(firewall);
    if !refuses {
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

/// The speaker's kernel can't filter IPv6, and SSH would answer there. Nothing here needs it.
pub fn switch_ipv6_off() {
    // This is for all networks, also for those that come later.
    match std::fs::write("/proc/sys/net/ipv6/conf/all/disable_ipv6", "1") {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            warn!("Firewall: could NOT switch IPv6 off: {e}");
        }
        _ => info!("Firewall: IPv6 is off"),
    }
}

pub const RESERVED: &str = "/proc/sys/net/ipv4/ip_local_reserved_ports";

const IPTABLES: &str = "/usr/sbin/iptables";

/// Without `-w`, it gives up at once if another one is running.
fn iptables(args: &[&str]) -> Command {
    let mut iptables = Command::new(IPTABLES);
    iptables.args(["-w", "5"]).args(args);
    iptables
}

/// Run iptables command, return true if it succeeded.
fn iptables_ok(args: &[&str]) -> bool {
    match iptables(args).output() {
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

    #[test]
    fn only_missing_rules_count() {
        let list = "Chain INPUT (policy DROP)\ntarget     prot opt source               destination\nACCEPT     all  --  0.0.0.0/0            0.0.0.0/0\nACCEPT     all  --  192.168.0.0/16       0.0.0.0/0\n\nChain away (4 references)\ntarget     prot opt source               destination\n";
        let rules = Rules::read(list);
        assert_eq!(rules.0.len(), 4);
        let missing = |now: &str| rules.without(&Rules::read(now)).0;
        assert!(missing(list).is_empty());
        let more = list.replace("(4 ", "(5 ") + "ACCEPT     all  --  10.0.0.0/8       0.0.0.0/0\n";
        assert!(missing(&more).is_empty(), "someone has added one");
        let open = list.replace("policy DROP", "policy ACCEPT");
        assert_eq!(missing(&open), [("INPUT".into(), "(policy DROP)".into())]);
        let fewer = list.replace("ACCEPT     all  --  192.168.0.0/16       0.0.0.0/0\n", "");
        assert_eq!(missing(&fewer).len(), 1);
        assert_eq!(missing("").len(), 4);
    }

    #[test]
    fn a_mix_of_rules_without_home_is_not_complete() {
        let list = |sources: &[&str]| {
            let head =
                "Chain INPUT (policy DROP)\ntarget     prot opt source               destination\n";
            let rule = |from: &&str| format!("ACCEPT     all  --  {from:<20} 0.0.0.0/0\n");
            Rules::read(&(head.to_string() + &sources.iter().map(rule).collect::<String>()))
        };
        let [home, .., other] = HOME;
        assert!(list(&["0.0.0.0/0", home, other]).let_in(&[home, other]));
        assert!(!list(&["0.0.0.0/0", other, other]).let_in(&[home, other]));
        assert!(
            !list(&[home, other]).let_in(&[home, other]),
            "nothing from here"
        );
    }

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

        // Rules that someone has added are fine, and don't set anything off.
        let is_there = |chain: &str, what: &str| {
            let rules = Rules::now().unwrap().of(&[chain]);
            rules.0.iter().any(|(_, rule)| rule.contains(what))
        };
        let is_complete = || {
            let firewall = FIREWALL.lock().unwrap();
            firewall.rules.is_some() && firewall.missing().is_none()
        };
        for chain in ["INPUT", "OUTPUT"] {
            iptables_run(&["-I", chain, "-p", "tcp", "--dport", "7777", "-j", "ACCEPT"]);
        }
        look_after();
        assert!(is_there("INPUT", "7777") && is_there("OUTPUT", "7777"));
        assert!(is_complete());

        // A script comes after Encore and starts the firewall again. This one leaves the block alone.
        let script = "/../../../rootfs/etc/init.d/S01firewall";
        let script = [env!("CARGO_MANIFEST_DIR"), script].concat();
        let done = Command::new("sh").args([&script, "start"]).status();
        assert!(done.unwrap().success());
        assert_eq!(knock("192.168.77.2", 443, 0), REFUSED);

        // That of older firmware doesn't, and doesn't notice either if one of its rules isn't set.
        // Here, that is the one for the owner's network.
        for rule in [
            "-F",
            "-X",
            "-P OUTPUT ACCEPT",
            "-P INPUT DROP",
            "-P FORWARD DROP",
            "-A INPUT -i lo -j ACCEPT",
            "-A INPUT -m state --state ESTABLISHED,RELATED -j ACCEPT",
            "-A INPUT -s 10.0.0.0/8 -j ACCEPT",
            "-A INPUT -s 172.16.0.0/12 -j ACCEPT",
            "-A INPUT -s 169.254.0.0/16 -j ACCEPT",
            "-A INPUT -p udp --sport 67:68 --dport 67:68 -j ACCEPT",
            "-A INPUT -d 224.0.0.0/4 -j ACCEPT",
        ] {
            assert!(iptables_ok(&rule.split(' ').collect::<Vec<_>>()), "{rule}");
        }
        assert_eq!(knock("192.168.77.2", 443, 0), SILENCE);
        assert!(!is_there("INPUT", "192.168.0.0/16") && !is_complete());
        look_after();
        assert!(is_there("INPUT", "192.168.0.0/16") && is_complete());
        assert_eq!(knock("192.168.77.2", 443, 0), REFUSED);
        look_after();
        assert_eq!(FIREWALL.lock().unwrap().attempts, 0);

        // The block stays while the rest is set up again.
        iptables_run(&[
            "-I", "OUTPUT", "-p", "tcp", "--dport", "7777", "-j", "ACCEPT",
        ]);
        iptables_run(&["-D", "INPUT", "-s", "192.168.0.0/16", "-j", "ACCEPT"]);
        look_after();
        assert!(is_there("OUTPUT", "7777") && is_complete());
        // Or only a part of it is missing.
        iptables_run(&["-D", "away", "1"]);
        assert!(!is_complete());
        look_after();
        assert!(is_complete());
        look_after();
        assert_eq!(FIREWALL.lock().unwrap().attempts, 0);

        // If one rule can't be set, everything is as if there were none.
        assert!(set_block(&["443", "nonsense"]).is_none());
        assert_eq!(knock("192.168.77.2", 443, 0), SILENCE);
        assert!(
            Rules::now().unwrap().of(&["OUTPUT"]).0.len() == 1,
            "only the policy"
        );

        // Someone who always undoes it wins after three times.
        for _ in 0..5 {
            iptables_run(&["-F", "OUTPUT"]);
            look_after();
        }
        assert_eq!(FIREWALL.lock().unwrap().attempts, 3);
        assert!(!is_complete());

        TcpListener::bind("[::1]:0").unwrap();
        switch_ipv6_off();
        assert!(TcpListener::bind("[::1]:0").is_err());
    }
}
