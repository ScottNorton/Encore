//! SSH over the USB cable, always, with the password every speaker has.
//!
//! This is the way back in when Encore doesn't start, or the speaker's own password is lost, or
//! none was ever set. Whoever can plug in a cable can flash the speaker anyway, so there is
//! nothing to protect from them. The WiFi is different: there only the speaker's own password
//! counts, on port 22. So this must never answer anyone who isn't on the cable.
//!
//! keep: the socket is bound to the network device, not only to its address. Linux also answers
//! for 10.55.55.1 when a packet for it comes in over WiFi, so the address proves nothing.
//!
//! It is a program of its own, and starts from `mount_partition.sh`, so that it doesn't need
//! Encore. Each connection is handed to Dropbear, which sees its own `/etc/shadow`.

#[cfg(target_os = "linux")]
#[allow(dead_code)]
#[path = "../ssh/shadow.rs"]
mod shadow;

#[cfg(target_os = "linux")]
fn main() {
    // mount_partition.sh starts it again after a moment.
    let Err(e) = cable::serve();
    eprintln!("usb_ssh: {e:#}");
    std::process::exit(1);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("usb_ssh only runs on the speaker");
}

#[cfg(target_os = "linux")]
mod cable {
    use super::shadow::{self, Hash, Stored};
    use anyhow::{bail, Context, Result};
    use std::ffi::CStr;
    use std::io::{Error, ErrorKind, Write};
    use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;

    /// Set up by `usb_gadget.sh`, with 10.55.55.1 on it.
    const DEVICE: &CStr = c"usb0";
    const PORT: u16 = 2222;
    const COMPUTERS: [u8; 3] = [10, 55, 55];
    const MOST_AT_ONCE: usize = 8;

    const DROPBEAR: &str = "/usr/sbin/dropbear";
    const HOST_KEY: &str = "/etc/rsa_host_key";
    const SHADOW: &CStr = c"/etc/shadow";
    /// What Dropbear sees as `/etc/shadow` here.
    const SHADOW_HERE: &CStr = c"/run/encore-shadow.usb";

    pub fn serve() -> Result<std::convert::Infallible> {
        write_shadow().context("prepare the password file")?;
        let mut sessions: Vec<Child> = Vec::new();
        loop {
            // The device is gone and comes back with a new number when the USB link restarts.
            // A socket for the old one would then wait forever.
            let number = device_number();
            if number == 0 {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            let listener = listen().context("listen on the USB cable")?;
            while device_number() == number {
                sessions.retain_mut(|s| matches!(s.try_wait(), Ok(None)));
                match listener.accept() {
                    Ok((stream, from)) if welcome(from) && sessions.len() < MOST_AT_ONCE => {
                        match hand_over(stream) {
                            Ok(session) => sessions.push(session),
                            Err(e) => eprintln!("usb_ssh: {e:#}"),
                        }
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {}
                    Err(_) => std::thread::sleep(Duration::from_millis(200)),
                }
            }
        }
    }

    /// The speaker's DHCP server gives computers on the cable such an address.
    fn welcome(from: SocketAddr) -> bool {
        matches!(from.ip(), std::net::IpAddr::V4(ip) if ip.octets()[..3] == COMPUTERS)
    }

    fn device_number() -> u32 {
        // SAFETY: the name is a valid C string.
        unsafe { libc::if_nametoindex(DEVICE.as_ptr()) }
    }

    fn listen() -> Result<TcpListener> {
        // SAFETY: plain socket calls. The descriptor is owned right away, so it is always closed.
        let socket = unsafe {
            let fd = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
            if fd < 0 {
                return Err(Error::last_os_error()).context("socket");
            }
            OwnedFd::from_raw_fd(fd)
        };
        let name = DEVICE.to_bytes_with_nul();
        set(&socket, libc::SO_BINDTODEVICE, name).context("bind to the device")?;
        set(&socket, libc::SO_REUSEADDR, &1i32.to_ne_bytes()).context("reuse the port")?;
        // `accept` gives up after this, so that a new device is noticed.
        let wait = libc::timeval {
            tv_sec: 2,
            tv_usec: 0,
        };
        // SAFETY: a timeval is plain numbers and lives until the call is over.
        let wait = unsafe {
            std::slice::from_raw_parts((&raw const wait).cast::<u8>(), size_of_val(&wait))
        };
        set(&socket, libc::SO_RCVTIMEO, wait).context("limit the wait")?;
        // SAFETY: sockaddr_in is plain numbers, and its real size is passed along.
        let bound = unsafe {
            let mut address: libc::sockaddr_in = std::mem::zeroed();
            address.sin_family = libc::AF_INET as libc::sa_family_t;
            address.sin_port = PORT.to_be();
            address.sin_addr.s_addr = u32::from(Ipv4Addr::UNSPECIFIED).to_be();
            libc::bind(
                socket.as_raw_fd(),
                (&raw const address).cast(),
                size_of_val(&address) as libc::socklen_t,
            ) == 0
                && libc::listen(socket.as_raw_fd(), 8) == 0
        };
        if !bound {
            return Err(Error::last_os_error()).context("bind");
        }
        Ok(socket.into())
    }

    fn set(socket: &OwnedFd, option: libc::c_int, value: &[u8]) -> std::io::Result<()> {
        // SAFETY: the pointer and the length belong to the same slice.
        let result = unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                option,
                value.as_ptr().cast(),
                value.len() as libc::socklen_t,
            )
        };
        if result != 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// The speaker's accounts, with the shared password for root.
    fn write_shadow() -> Result<()> {
        let hash = Hash::parse(shadow::SHARED_HASH).context("the shared hash is invalid")?;
        let current = std::fs::read_to_string(SHADOW.to_str()?)?;
        let here = shadow::with_root(&current, &Stored::Password(hash))
            .context("/etc/shadow has no single root line")?;
        let path = SHADOW_HERE.to_str()?;
        match std::fs::remove_file(path) {
            Err(e) if e.kind() != ErrorKind::NotFound => bail!("remove the old one: {e}"),
            _ => {}
        }
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)?
            .write_all(here.as_bytes())?;
        Ok(())
    }

    /// Start Dropbear for one connection.
    fn hand_over(stream: TcpStream) -> Result<Child> {
        // It may have taken over the listener's limit.
        stream.set_read_timeout(None)?;
        let mut dropbear = Command::new(DROPBEAR);
        dropbear
            // -K ends a session whose computer was unplugged. Otherwise those would add up until
            // no new one is let in.
            .args(["-i", "-K", "20", "-r", HOST_KEY])
            .stdin(Stdio::from(OwnedFd::from(stream.try_clone()?)))
            .stdout(Stdio::from(OwnedFd::from(stream)))
            .stderr(Stdio::null());
        // SAFETY: only system calls with constant arguments, which are safe after fork.
        unsafe { dropbear.pre_exec(own_shadow) };
        dropbear.spawn().context("start Dropbear")
    }

    /// Give this process its own view of the mounts, and there its own `/etc/shadow`. The rest
    /// of the speaker, and SSH over WiFi with it, doesn't see that. If any step fails, Dropbear
    /// isn't started.
    fn own_shadow() -> std::io::Result<()> {
        let none = std::ptr::null();
        // SAFETY: valid C strings, and null where the call ignores the argument.
        unsafe {
            if libc::unshare(libc::CLONE_NEWNS) != 0
                || libc::mount(
                    none,
                    c"/".as_ptr(),
                    none,
                    libc::MS_REC | libc::MS_PRIVATE,
                    none.cast(),
                ) != 0
                || libc::mount(
                    SHADOW_HERE.as_ptr(),
                    SHADOW.as_ptr(),
                    none,
                    libc::MS_BIND,
                    none.cast(),
                ) != 0
            {
                return Err(Error::last_os_error());
            }
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn only_computers_on_the_cable_are_welcome() {
            assert!(welcome("10.55.55.10:5000".parse().unwrap()));
            for other in [
                "192.168.1.20:5000",
                "10.55.56.10:5000",
                "127.0.0.1:5000",
                "[::1]:5000",
            ] {
                assert!(!welcome(other.parse().unwrap()), "{other}");
            }
        }
    }
}
