//! L2CAP and HCI socket helpers for direct Bluetooth kernel access.
//!
//! Thin wrappers around raw AF_BLUETOOTH sockets. Used by the SDP server
//! (PSM 1), AVDTP (PSM 25), and Management API (HCI channel 3).
//! The kernel's bt8xxx.ko provides these interfaces — no BlueZ daemon needed.

use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::time::{Duration, Instant};

// ── Bluetooth socket constants ──

/// AF_BLUETOOTH address family.
pub const AF_BLUETOOTH: i32 = 31;
/// L2CAP protocol.
pub const BTPROTO_L2CAP: i32 = 0;
/// HCI protocol (for management socket).
pub const BTPROTO_HCI: i32 = 1;
/// L2CAP socket option level.
pub const SOL_L2CAP: i32 = 6;
/// L2CAP link mode option.
pub const L2CAP_LM: i32 = 3;
/// Require authentication.
pub const L2CAP_LM_AUTH: i32 = 0x0002;
/// Require encryption.
pub const L2CAP_LM_ENCRYPT: i32 = 0x0004;
/// L2CAP options (MTU etc).
pub const L2CAP_OPTIONS: i32 = 1;
/// HCI management channel.
pub const HCI_CHANNEL_CONTROL: u16 = 3;
/// Non-specific device index (for management socket).
pub const HCI_DEV_NONE: u16 = 0xFFFF;

// ── Socket address structures ──

/// sockaddr_l2 — L2CAP socket address.
///
/// Matches kernel `struct sockaddr_l2` layout (14 bytes with repr(C) padding).
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SockaddrL2 {
    pub l2_family: u16,
    pub l2_psm: u16,
    pub l2_bdaddr: [u8; 6],
    pub l2_cid: u16,
    pub l2_bdaddr_type: u8,
}

impl SockaddrL2 {
    /// New address bound to BDADDR_ANY with the given PSM.
    pub fn new(psm: u16) -> Self {
        Self {
            l2_family: AF_BLUETOOTH as u16,
            l2_psm: psm.to_le(),
            l2_bdaddr: [0u8; 6],
            l2_cid: 0,
            l2_bdaddr_type: 0,
        }
    }
}

/// sockaddr_hci — HCI socket address (for management API).
#[repr(C)]
pub struct SockaddrHci {
    pub hci_family: u16,
    pub hci_dev: u16,
    pub hci_channel: u16,
}

/// L2CAP connection options (for getsockopt).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct L2capOptions {
    pub omtu: u16,
    pub imtu: u16,
    pub flush_to: u16,
    pub mode: u8,
    pub fcs: u8,
    pub max_tx: u8,
    _pad: u8,
    pub txwin_size: u16,
}

// ── Socket operations ──

/// Create an L2CAP SEQPACKET socket.
pub fn l2cap_socket() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_SEQPACKET, BTPROTO_L2CAP) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Create a raw HCI socket for the management API.
pub fn mgmt_socket() -> io::Result<OwnedFd> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_RAW, BTPROTO_HCI) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Set a file descriptor to non-blocking mode.
pub fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    let ret = unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bind an L2CAP socket to a PSM on BDADDR_ANY.
pub fn l2cap_bind(fd: RawFd, psm: u16) -> io::Result<()> {
    let addr = SockaddrL2::new(psm);
    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const SockaddrL2 as *const libc::sockaddr,
            std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Connect an L2CAP SEQPACKET socket to `bdaddr` (kernel byte order) on `psm`.
///
/// Blocks through paging + link setup — on a bonded peer the kernel brings up
/// the ACL with the stored key, so this is how the speaker initiates a session
/// (e.g. sink-initiated AVDTP) rather than waiting to be connected to. Run it
/// from a dedicated thread; paging an absent device can take ~5–10 s.
///
/// This fails unless the link [is encrypted](is_encrypted).
pub fn l2cap_connect(bdaddr: &[u8; 6], psm: u16) -> io::Result<OwnedFd> {
    let fd = l2cap_socket()?;
    // Whoever answers has to prove that it is the paired device, and not just one with its address.
    l2cap_set_link_mode(fd.as_raw_fd(), L2CAP_LM_AUTH | L2CAP_LM_ENCRYPT)?;
    let mut addr = SockaddrL2::new(psm);
    addr.l2_bdaddr = *bdaddr;
    let ret = unsafe {
        libc::connect(
            fd.as_raw_fd(),
            &addr as *const SockaddrL2 as *const libc::sockaddr,
            std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    if let Err(why) = check_key(bdaddr) {
        note_missing_key(bdaddr, &why);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
    }
    Ok(fd)
}

/// Bind the management socket to HCI_CHANNEL_CONTROL.
pub fn mgmt_bind(fd: RawFd) -> io::Result<()> {
    let addr = SockaddrHci {
        hci_family: AF_BLUETOOTH as u16,
        hci_dev: HCI_DEV_NONE,
        hci_channel: HCI_CHANNEL_CONTROL,
    };
    let ret = unsafe {
        libc::bind(
            fd,
            &addr as *const SockaddrHci as *const libc::sockaddr,
            std::mem::size_of::<SockaddrHci>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Makes room for this many bytes of messages that nobody has read yet. The kernel drops what
/// doesn't fit, and doesn't say so.
pub fn set_receive_buffer(fd: RawFd, bytes: libc::c_int) -> io::Result<()> {
    let ret = unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUFFORCE, // not limited by rmem_max
            &bytes as *const libc::c_int as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Listen on a socket.
pub fn l2cap_listen(fd: RawFd, backlog: i32) -> io::Result<()> {
    let ret = unsafe { libc::listen(fd, backlog) };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Accept a connection from a device that has proven that it has a key. Returns (new_fd,
/// remote_bdaddr).
///
/// All others are hung up on. If the listener blocks, this goes on waiting then.
pub fn l2cap_accept(fd: RawFd) -> io::Result<(OwnedFd, [u8; 6])> {
    loop {
        let (new_fd, addr) = l2cap_accept_anyone(fd)?;
        match check_key(&addr) {
            Ok(()) => return Ok((new_fd, addr)),
            Err(why) => note_missing_key(&addr, &why),
        }
    }
}

/// Accept a connection from whoever it is. Returns (new_fd, remote_bdaddr).
pub fn l2cap_accept_anyone(fd: RawFd) -> io::Result<(OwnedFd, [u8; 6])> {
    let mut addr = SockaddrL2::new(0);
    let mut addrlen = std::mem::size_of::<SockaddrL2>() as libc::socklen_t;
    let new_fd = unsafe {
        libc::accept(
            fd,
            &mut addr as *mut SockaddrL2 as *mut libc::sockaddr,
            &mut addrlen,
        )
    };
    if new_fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((unsafe { OwnedFd::from_raw_fd(new_fd) }, addr.l2_bdaddr))
}

/// What the kernel knows about a link: `struct hci_conn_info`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Link {
    handle: u16,
    bdaddr: [u8; 6],
    link_type: u8,
    out: u8,
    state: u16,
    link_mode: u32,
}

/// Asks for one link: `struct hci_conn_info_req`.
#[repr(C)]
struct OneLink {
    bdaddr: [u8; 6],
    link_type: u8,
    _pad: u8,
    link: Link,
}

/// Asks for all links: `struct hci_conn_list_req`.
#[repr(C)]
struct AllLinks {
    dev_id: u16,
    /// How many fit in, and then how many there are.
    count: u16,
    links: [Link; 16],
}

const ACL_LINK: u8 = 0x01;

/// Everyone who has a link right now, whatever kind it is.
pub fn everyone_linked() -> io::Result<Vec<[u8; 6]>> {
    // _IOR('H', 212, int)
    const HCIGETCONNLIST: libc::c_int = 0x800448D4u32 as libc::c_int;
    let fd = mgmt_socket()?;
    let mut all = AllLinks {
        dev_id: 0, // hci0
        count: 16, // the controller can't have more than seven
        links: Default::default(),
    };
    let ret = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            HCIGETCONNLIST as _,
            &mut all as *mut AllLinks,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    let links = all.links.iter().take(all.count.into());
    let links = links.filter(|link| link.link_type == ACL_LINK);
    Ok(links.map(|link| link.bdaddr).collect())
}

/// Whether the link to this device is encrypted right now, which only works with its key. Any doubt
/// counts as no.
///
/// Linux 3.8 doesn't make sure of that itself, whatever [`l2cap_set_link_mode`] says: a device that
/// keeps quiet about what it can do gets a connection without. `BT_SECURITY` of the socket can't be
/// trusted either, because it also goes up when somebody has failed to prove who they are.
pub fn is_encrypted(bdaddr: &[u8; 6]) -> bool {
    check_key(bdaddr).is_ok()
}

/// The same, with the reason why not.
fn check_key(bdaddr: &[u8; 6]) -> Result<(), String> {
    match link_mode(bdaddr) {
        Ok(mode) if is_secure(mode) => Ok(()),
        Ok(mode) => Err(format!(
            "it hasn't proven who it is (link mode {mode:#06x})"
        )),
        Err(e) => Err(format!("the kernel doesn't say whether it has a key: {e}")),
    }
}

/// Anyone nearby can cause this, so it only gets into the log every ten minutes. Without it, nobody
/// could tell why a phone with the right key doesn't get in.
fn note_missing_key(bdaddr: &[u8; 6], why: &str) {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    if is_due(&mut crate::plugin::lock(&LAST), Instant::now()) {
        let who = bdaddr_to_string(bdaddr);
        tracing::info!("Bluetooth: turned {who} away: {why}");
    }
}

fn is_due(last: &mut Option<Instant>, now: Instant) -> bool {
    const PAUSE: Duration = Duration::from_secs(600);
    let is_due = last.is_none_or(|last| now >= last + PAUSE);
    if is_due {
        *last = Some(now);
    }
    is_due
}

/// Whether the connection is over. What was sent before that could still be read.
pub fn has_hung_up(fd: RawFd) -> bool {
    let over = libc::POLLHUP | libc::POLLERR | libc::POLLRDHUP;
    let mut poll = libc::pollfd {
        fd,
        events: over,
        revents: 0,
    };
    let ret = unsafe { libc::poll(&mut poll, 1, 0) };
    ret < 0 || poll.revents & (over | libc::POLLNVAL) != 0
}

fn is_secure(link_mode: u32) -> bool {
    const HCI_LM_AUTH: u32 = 0x0002;
    const HCI_LM_ENCRYPT: u32 = 0x0004;
    let both = HCI_LM_AUTH | HCI_LM_ENCRYPT;
    link_mode & both == both
}

fn link_mode(bdaddr: &[u8; 6]) -> io::Result<u32> {
    // _IOR('H', 213, int)
    const HCIGETCONNINFO: libc::c_int = 0x800448D5u32 as libc::c_int;
    let fd = mgmt_socket()?;
    let hci0 = SockaddrHci {
        hci_family: AF_BLUETOOTH as u16,
        hci_dev: 0,
        hci_channel: 0, // HCI_CHANNEL_RAW
    };
    let ret = unsafe {
        libc::bind(
            fd.as_raw_fd(),
            &hci0 as *const SockaddrHci as *const libc::sockaddr,
            std::mem::size_of::<SockaddrHci>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut one = OneLink {
        bdaddr: *bdaddr,
        link_type: ACL_LINK,
        _pad: 0,
        link: Link::default(),
    };
    let ret = unsafe {
        libc::ioctl(
            fd.as_raw_fd(),
            HCIGETCONNINFO as _,
            &mut one as *mut OneLink,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(one.link.link_mode)
}

/// Set L2CAP link mode (e.g. AUTH | ENCRYPT for A2DP).
pub fn l2cap_set_link_mode(fd: RawFd, mode: i32) -> io::Result<()> {
    let ret = unsafe {
        libc::setsockopt(
            fd,
            SOL_L2CAP,
            L2CAP_LM,
            &mode as *const i32 as *const libc::c_void,
            std::mem::size_of::<i32>() as libc::socklen_t,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Get L2CAP options (includes imtu = incoming MTU).
pub fn l2cap_get_options(fd: RawFd) -> io::Result<L2capOptions> {
    let mut opts = L2capOptions::default();
    let mut optlen = std::mem::size_of::<L2capOptions>() as libc::socklen_t;
    let ret = unsafe {
        libc::getsockopt(
            fd,
            SOL_L2CAP,
            L2CAP_OPTIONS,
            &mut opts as *mut L2capOptions as *mut libc::c_void,
            &mut optlen,
        )
    };
    if ret < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(opts)
}

/// Non-blocking read from a raw fd.
pub fn raw_read(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    let n = unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

/// Non-blocking write to a raw fd.
pub fn raw_write(fd: RawFd, buf: &[u8]) -> io::Result<usize> {
    let n = unsafe { libc::write(fd, buf.as_ptr() as *const libc::c_void, buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}

// ── Bluetooth address helpers ──

/// Format a bdaddr as "XX:XX:XX:XX:XX:XX" (BlueZ convention: reversed byte order).
pub fn bdaddr_to_string(addr: &[u8; 6]) -> String {
    format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        addr[5], addr[4], addr[3], addr[2], addr[1], addr[0]
    )
}

/// Parse "XX:XX:XX:XX:XX:XX" into bdaddr bytes (reversed for kernel).
pub fn string_to_bdaddr(s: &str) -> Option<[u8; 6]> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 6 {
        return None;
    }
    let mut addr = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        addr[5 - i] = u8::from_str_radix(part, 16).ok()?;
    }
    Some(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bdaddr_round_trip() {
        let addr = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
        let s = bdaddr_to_string(&addr);
        assert_eq!(s, "66:55:44:33:22:11");
        assert_eq!(string_to_bdaddr(&s), Some(addr));
    }

    #[test]
    fn bdaddr_parse_invalid() {
        assert_eq!(string_to_bdaddr("not-an-address"), None);
        assert_eq!(string_to_bdaddr("AA:BB:CC"), None);
        assert_eq!(string_to_bdaddr("GG:HH:II:JJ:KK:LL"), None);
    }

    #[test]
    fn sockaddr_l2_size() {
        // Kernel expects 14 bytes (13 fields + 1 padding from repr(C))
        let size = std::mem::size_of::<SockaddrL2>();
        assert!(
            (13..=16).contains(&size),
            "unexpected SockaddrL2 size: {}",
            size
        );
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use std::mem::{offset_of, size_of};

    #[test]
    fn the_kernel_and_the_speaker_mean_the_same_bytes() {
        assert_eq!(offset_of!(Link, bdaddr), 2);
        assert_eq!(offset_of!(Link, link_type), 8);
        assert_eq!(offset_of!(Link, state), 10);
        assert_eq!(offset_of!(Link, link_mode), 12);
        assert_eq!(size_of::<Link>(), 16);
        assert_eq!(offset_of!(OneLink, link), 8);
        assert_eq!(offset_of!(AllLinks, links), 4);
    }

    #[test]
    fn the_log_hears_of_a_missing_key_now_and_then() {
        let (start, mut last) = (Instant::now(), None);
        let mut at = |s| is_due(&mut last, start + Duration::from_secs(s));
        assert!(at(0) && !at(1) && !at(599) && at(600) && !at(601));
    }

    #[test]
    fn only_an_encrypted_link_proves_anything() {
        let (master, auth, encrypt) = (0x0001, 0x0002, 0x0004);
        for unsafe_mode in [0, master, auth, encrypt, master | auth, 0x8000 | auth] {
            assert!(!is_secure(unsafe_mode), "{unsafe_mode:#x}");
        }
        assert!(is_secure(auth | encrypt) && is_secure(master | auth | encrypt));
        // There is no such link, or no Bluetooth at all.
        assert!(!is_encrypted(&[1, 2, 3, 4, 5, 6]));
    }
}
