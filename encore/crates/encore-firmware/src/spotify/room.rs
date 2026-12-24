//! The locked folder in RAM that Soloist runs in.
//!
//! Soloist is closed source, updates itself every few weeks and listens on the network, while
//! everything else on this speaker runs as root. So Soloist gets its own user without any rights
//! and a root folder of its own, with nothing in it but what it needs:
//!
//! ```text
//! /bin/soloist   /rt/<libraries>   /etc/<network basics>   /dev/<four harmless devices>
//! /rw            the only place it can write to, where nothing can be started
//! /cache         the same, for music it has loaded ahead
//! /proc          its own processes only
//! ```
//!
//! All of it is in RAM. Nothing Soloist does ever wears the flash, and unplugging the speaker
//! removes every trace except the saved login (see `login`).

use super::{archive, system};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, Read};
use std::net::{IpAddr, SocketAddr};
use std::os::unix::fs::{fchown, symlink, OpenOptionsExt, PermissionsExt};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Soloist's user and group. Nothing else on the speaker uses this number.
pub const UID: u32 = 5317;
/// Kernels made for Android only let members of this group use the network.
const INET_GROUP: libc::gid_t = 3003;
/// The user of the short-lived process that stops Soloist, so that Soloist can't stop it first.
const STOPPER: libc::uid_t = UID + 1;

/// Processes and threads together, and open files for each process. Soloist needs far fewer.
const MOST_THREADS: libc::rlim_t = 192;
const MOST_FILES: libc::rlim_t = 512;

/// Most it can take up: the program (about 30 MB) and its libraries (4 MB), with room to grow.
const ROOM_MB: u64 = 64;
/// Soloist's data, which is a few kilobytes, and whatever else it wants to put down.
const WRITABLE_MB: u32 = 8;
/// Soloist's own limit can't go below 100 MB, so the disk is the limit.
const CACHE_MB: u32 = 12;
/// Files and folders on each of the two. Empty ones take memory too, but don't count as size.
const MOST_INODES: u32 = 2048;

const LOADER: &str = "/rt/ld-linux-armhf.so.3";
const PROGRAM: &str = "bin/soloist";

/// How often the guard looks. Logging in over SSH takes longer than this.
const GLANCE: Duration = Duration::from_millis(100);

pub struct Room {
    dir: PathBuf,
    guard: Guard,
}

fn check(what: &str, result: libc::c_int) -> io::Result<()> {
    if result == 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    Err(io::Error::new(e.kind(), format!("{what}: {e}")))
}

fn c_path(p: &Path) -> io::Result<CString> {
    use std::os::unix::ffi::OsStrExt;
    Ok(CString::new(p.as_os_str().as_bytes())?)
}

fn mount(kind: &CStr, dir: &Path, flags: libc::c_ulong, options: &str) -> io::Result<()> {
    let (at, options) = (c_path(dir)?, CString::new(options)?);
    let (kind_ptr, data) = (kind.as_ptr(), options.as_ptr().cast());
    let r = unsafe { libc::mount(kind_ptr, at.as_ptr(), kind_ptr, flags, data) };
    check(&format!("mounting {kind:?} on {}", dir.display()), r)
}

/// Nothing there gets special rights, is a device or can be started.
const HARMLESS: libc::c_ulong = libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;

impl Room {
    /// Sets the folder up at `dir`, removing whatever an earlier run left there.
    pub fn new(dir: &Path) -> io::Result<Room> {
        let room = Room {
            dir: dir.to_path_buf(),
            guard: Guard::start()?,
        };
        if !room.clear() {
            return Err(io::Error::other("an earlier Soloist can't be stopped"));
        }
        fs::create_dir_all(dir)?;
        let size = format!("size={ROOM_MB}m,mode=755");
        mount(c"tmpfs", dir, libc::MS_NOSUID, &size)?;
        for d in ["rt", "bin", "etc/ssl/certs", "dev", "proc", "cache", "rw"] {
            fs::create_dir_all(dir.join(d))?;
        }
        for (link, to) in [
            ("tmp", "rw/tmp"),
            ("run", "rw/run"),
            ("dev/shm", "../rw/tmp"),
            ("etc/resolv.conf", "../rw/run/resolv.conf"),
            ("etc/ssl/cert.pem", "certs/ca-certificates.crt"),
        ] {
            symlink(to, dir.join(link))?;
        }
        for (name, minor) in [("null", 3), ("zero", 5), ("random", 8), ("urandom", 9)] {
            let path = dir.join("dev").join(name);
            let at = c_path(&path)?;
            let mode = libc::S_IFCHR | 0o666;
            let r = unsafe { libc::mknod(at.as_ptr(), mode, libc::makedev(1, minor)) };
            check("creating a device", r)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o666))?;
        }
        let user =
            format!("root:x:0:0::/:/bin/false\nsoloist:x:{UID}:{UID}::/rw/data:/bin/false\n");
        for (file, text) in [
            ("hosts", "127.0.0.1 localhost\n"),
            ("services", "http 80/tcp\nhttps 443/tcp\n"),
            ("protocols", "tcp 6 TCP\nudp 17 UDP\n"),
            ("nsswitch.conf", "hosts: files dns\n"),
            ("passwd", &user),
            ("group", &format!("root:x:0:\nsoloist:x:{UID}:\n")),
        ] {
            fs::write(dir.join("etc").join(file), text)?;
        }
        let writable = format!("size={WRITABLE_MB}m,nr_inodes={MOST_INODES},mode=755");
        mount(c"tmpfs", &dir.join("rw"), HARMLESS, &writable)?;
        // Belongs to root: this is where Encore's own socket and the address of the DNS server are.
        fs::create_dir(dir.join("rw/run"))?;
        for d in ["rw/data", "rw/tmp"] {
            let path = dir.join(d);
            fs::create_dir(&path)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
            hand_over(&fs::File::open(&path)?)?;
        }
        let cache =
            format!("size={CACHE_MB}m,nr_inodes={MOST_INODES},mode=700,uid={UID},gid={UID}");
        mount(c"tmpfs", &dir.join("cache"), HARMLESS, &cache)?;
        // Other people's processes stay hidden, with their command lines.
        let proc = dir.join("proc");
        mount(c"proc", &proc, HARMLESS | libc::MS_RDONLY, "hidepid=2")?;
        room.refresh_dns()?;
        Ok(room)
    }

    /// Puts in the libraries, from the archive that is part of Encore.
    pub fn add_libraries(&self, archive: &[u8]) -> Result<(), archive::Bad> {
        let mut loader = false;
        archive::read(archive, ROOM_MB << 20, |path, _, data| {
            let known = path
                .split_once('/')
                .is_some_and(|(dir, name)| matches!(dir, "rt" | "etc") && !name.is_empty());
            if !known {
                return Err(io::Error::other("unexpected file among the libraries"));
            }
            loader |= Path::new("/").join(path) == Path::new(LOADER);
            self.add(path, 0o755, data).map(|_| ())
        })?;
        if loader {
            Ok(())
        } else {
            Err(archive::Bad::Archive("no loader among the libraries"))
        }
    }

    /// Puts in Soloist itself, straight from Spotify's archive. This can be tried again after a
    /// download that broke off.
    pub fn add_soloist(&self, archive: impl Read) -> Result<(), archive::Bad> {
        let _ = fs::remove_file(self.dir.join(PROGRAM));
        let mut found = false;
        archive::read(archive, ROOM_MB << 20, |path, _, data| {
            if path.rsplit('/').next() != Some("soloist") {
                return Ok(()); // the change log and licences next to it
            }
            if std::mem::replace(&mut found, true) {
                return Err(io::Error::from(io::ErrorKind::InvalidData));
            }
            self.add(PROGRAM, 0o755, data).map(|_| ())
        })?;
        if !found {
            return Err(archive::Bad::Archive("Soloist isn't in it"));
        }
        let mut start = Vec::new();
        let program = fs::File::open(self.dir.join(PROGRAM))?;
        program.take(20).read_to_end(&mut start)?;
        if cfg!(target_arch = "arm") && !archive::is_arm_program(&start) {
            return Err(archive::Bad::Archive("not a program for this speaker"));
        }
        Ok(())
    }

    fn add(&self, path: &str, mode: u32, data: &mut dyn Read) -> io::Result<u64> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(self.dir.join(path))?;
        io::copy(data, &mut file)
    }

    /// From now on nobody can change the program or its libraries, not even by accident.
    pub fn seal(&self) -> io::Result<()> {
        let at = c_path(&self.dir)?;
        let flags = libc::MS_REMOUNT | libc::MS_RDONLY | libc::MS_NOSUID;
        let none = std::ptr::null();
        let r = unsafe { libc::mount(none, at.as_ptr(), none, flags, none.cast()) };
        check("sealing the folder", r)
    }

    /// Copies the address of the DNS server, which changes with the network. The libraries notice
    /// a new one by themselves.
    pub fn refresh_dns(&self) -> io::Result<()> {
        let now = fs::read("/etc/resolv.conf").unwrap_or_default();
        let ours = self.dir.join("rw/run/resolv.conf");
        if fs::read(&ours).is_ok_and(|old| old == now) {
            return Ok(());
        }
        fs::write(ours, now)
    }

    /// Soloist's data: its key and login.
    pub fn data(&self) -> PathBuf {
        self.dir.join("rw/data")
    }

    /// Where Encore takes in the sound. Soloist's library looks for it at `/run/encore-audio.sock`.
    pub fn socket(&self) -> PathBuf {
        let name = encore_audio_link::SOCKET_PATH.trim_start_matches("/run/");
        self.dir.join("rw/run").join(name)
    }

    /// Soloist with these arguments, started by its own loader and libraries. The program file is
    /// Spotify's, unchanged.
    pub fn soloist(&self, args: &[&str]) -> io::Result<Command> {
        let root = c_path(&self.dir)?;
        let mut c = Command::new(LOADER);
        c.args(["--library-path", "/rt", "/bin/soloist"]).args(args);
        c.env_clear().envs([
            ("HOME", "/rw/data"),
            ("TMPDIR", "/tmp"),
            ("PATH", "/bin"),
            ("LANG", "C.UTF-8"),
        ]);
        c.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Runs in the new process, just before it becomes Soloist.
        unsafe { c.pre_exec(move || lock_in(&root)) };
        Ok(c)
    }

    /// Whether Soloist has reached for something else on this speaker. It has been stopped then,
    /// and shouldn't be started again.
    pub fn was_breached(&self) -> bool {
        self.guard.watch.caught.load(Ordering::Acquire)
    }

    /// Stops everything Soloist's user is running, by asking first if there is any patience.
    /// Returns whether all of it is gone.
    pub fn stop_all(&self, patience: Duration) -> bool {
        let gone_within = |time: Duration| {
            let until = Instant::now() + time;
            loop {
                // If this can't be told, something may be left.
                if processes().is_ok_and(|all| all.is_empty()) {
                    return true;
                }
                if Instant::now() >= until {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        if !patience.is_zero() {
            // Soloist ignores the usual signal for this.
            let _ = signal_all(libc::SIGINT);
            gone_within(patience);
        }
        // Even if nothing is in sight, because a program that keeps replacing itself can slip
        // through a look around. It can't slip through this.
        let mut problem = None;
        for _ in 0..30 {
            problem = signal_all(libc::SIGKILL).err();
            if gone_within(Duration::from_millis(100)) && problem.is_none() {
                return true;
            }
        }
        if let Some(e) = problem {
            tracing::warn!("Spotify: nothing can be stopped: {e}");
        }
        false
    }

    /// Removes the folder, and says whether everything in it has ended. It only ever unmounts,
    /// and `remove_dir` leaves anything else alone.
    fn clear(&self) -> bool {
        let quiet = self.stop_all(Duration::ZERO);
        for d in ["proc", "cache", "rw", ""] {
            if let Ok(at) = c_path(&self.dir.join(d)) {
                unsafe { libc::umount2(at.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) };
            }
        }
        let _ = fs::remove_dir(&self.dir);
        quiet
    }
}

impl Drop for Room {
    fn drop(&mut self) {
        self.clear();
    }
}

/// Makes Soloist's user the owner of an open file or folder. By name it could end up elsewhere.
pub fn hand_over(file: &fs::File) -> io::Result<()> {
    fchown(file, Some(UID), Some(UID))
}

/// Watches Soloist for as long as its room exists. The firewall keeps it away from other devices at
/// home (see `network/firewall.rs`). Connections to other parts of this speaker
/// can't be prevented, and without an SSH password of its own it may still accept the old one, which
/// everyone knows. But they can be noticed and cut off before they are of any use. This has a thread
/// of its own, so that nothing can hold it up.
struct Guard {
    watch: Arc<Watch>,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Watch {
    over: AtomicBool,
    caught: AtomicBool,
}

impl Guard {
    fn start() -> io::Result<Guard> {
        let watch = Arc::new(Watch::default());
        let mine = watch.clone();
        let thread = std::thread::Builder::new()
            .name("spotify-guard".into())
            .spawn(move || mine.keep())?;
        Ok(Guard {
            watch,
            thread: Some(thread),
        })
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.watch.over.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.thread().unpark();
            let _ = thread.join();
        }
    }
}

impl Watch {
    fn keep(&self) {
        let (mut ours, mut round, mut blind) = (Vec::new(), 0, 0);
        let reserved = fs::read_to_string(crate::network::firewall::RESERVED).unwrap_or_default();
        let reserved = system::reserved_ports(&reserved);
        while !self.over.load(Ordering::Acquire) {
            // They change with the network, which is seldom.
            if round % 10 == 0 {
                ours = own_addresses().unwrap_or(ours);
            }
            round += 1;
            let breach = match tcp_tables().and_then(|tcp| Ok((tcp, udp_tables()?))) {
                Ok((tcp, udp)) => {
                    blind = 0;
                    system::trespasses(&tcp, UID, &ours)
                        || system::poses(&tcp, UID, &reserved)
                        || system::poses(&udp, UID, &reserved)
                }
                // It mustn't stay out of sight for long.
                Err(_) => {
                    blind += 1;
                    blind > 10
                }
            };
            if breach {
                // Before it ends, so that nobody takes this for a crash and starts it again.
                let first = !self.caught.swap(true, Ordering::AcqRel);
                let stopped = signal_all(libc::SIGKILL);
                if first {
                    let how = if stopped.is_ok() { "stopped" } else { "found" };
                    tracing::warn!(
                        "Spotify: {how} Soloist reaching for what it has no business with"
                    );
                }
            }
            std::thread::park_timeout(GLANCE);
        }
    }
}

/// Whether to let a connection to one of Encore's own servers in. Soloist has no business there,
/// and the dashboard trusts everyone who can reach it. Connections from the network are fine. One
/// from this speaker has to belong to a program that isn't Soloist, beyond doubt.
pub fn is_welcome(peer: SocketAddr) -> bool {
    match own_addresses() {
        Ok(ours) if !system::is_own(peer.ip(), &ours) => true,
        Ok(_) => tcp_tables().is_ok_and(|all| system::made_by_another(&all, peer, UID)),
        Err(_) => false,
    }
}

/// Whether this is an address of this speaker. If nobody knows, it is.
pub fn is_here(address: IpAddr) -> bool {
    own_addresses().map_or(true, |ours| system::is_own(address, &ours))
}

/// The kernel's lists of connections, for IPv4 and IPv6. The second is empty without IPv6.
pub fn tcp_tables() -> io::Result<[String; 2]> {
    Ok([read_table("tcp")?, read_table("tcp6")?])
}

fn udp_tables() -> io::Result<[String; 2]> {
    Ok([read_table("udp")?, read_table("udp6")?])
}

fn read_table(name: &str) -> io::Result<String> {
    match fs::read_to_string(Path::new("/proc/net").join(name)) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        read => read,
    }
}

/// The addresses of this speaker, by network interface.
pub fn interfaces() -> io::Result<Vec<(CString, IpAddr)>> {
    let mut list = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut list) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let (mut found, mut at) = (Vec::new(), list);
    while let Some(i) = unsafe { at.as_ref() } {
        at = i.ifa_next;
        // The family says what the pointer really leads to.
        let family = unsafe { i.ifa_addr.as_ref() }.map(|a| a.sa_family as libc::c_int);
        let address = match family {
            Some(libc::AF_INET) => unsafe { i.ifa_addr.cast::<libc::sockaddr_in>().as_ref() }
                .map(|a| IpAddr::from(a.sin_addr.s_addr.to_ne_bytes())),
            Some(libc::AF_INET6) => unsafe { i.ifa_addr.cast::<libc::sockaddr_in6>().as_ref() }
                .map(|a| IpAddr::from(a.sin6_addr.s6_addr)),
            _ => None,
        };
        if let Some(address) = address {
            let name = unsafe { CStr::from_ptr(i.ifa_name) }.to_owned();
            found.push((name, address));
        }
    }
    unsafe { libc::freeifaddrs(list) };
    Ok(found)
}

fn own_addresses() -> io::Result<Vec<IpAddr>> {
    let all = interfaces()?.into_iter();
    Ok(all.map(|(_, address)| address).collect())
}

/// Every live process of Soloist's user that is in sight. An error means that this can't be told.
pub fn processes() -> io::Result<Vec<libc::pid_t>> {
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let name = entry?.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // As bytes, because a process can give itself a name that isn't text.
        match fs::read(format!("/proc/{pid}/status")) {
            Ok(status) if system::owner(&String::from_utf8_lossy(&status)) == Some(UID) => {
                found.push(pid);
            }
            Ok(_) => {}
            Err(e) if matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) => {} // ended
            Err(e) => return Err(e),
        }
    }
    Ok(found)
}

/// Sends a signal to all of Soloist's processes at the same moment. The kernel picks them, so
/// that none can hide, multiply in time to escape, or be mistaken for another.
///
/// This takes a process that may signal Soloist's user but nobody else, and that Soloist can't
/// signal in turn.
fn signal_all(signal: libc::c_int) -> io::Result<()> {
    let mut stopper = Command::new("/"); // never started
    stopper
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let work = move || unsafe {
        done(libc::setgroups(0, std::ptr::null()))?;
        done(libc::setresgid(STOPPER, STOPPER, STOPPER))?;
        done(libc::setresuid(STOPPER, UID, STOPPER))?;
        // As root this would reach everything on the speaker.
        if libc::getuid() == STOPPER && libc::geteuid() == UID {
            libc::kill(-1, signal);
            libc::_exit(0);
        }
        Err(io::Error::from_raw_os_error(libc::EPERM))
    };
    unsafe { stopper.pre_exec(work) };
    if stopper.spawn()?.wait()?.success() {
        Ok(())
    } else {
        Err(io::Error::other("the signal wasn't sent"))
    }
}

fn done(r: libc::c_int) -> io::Result<()> {
    if r == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Gives up every right, for good. Between the two halves of starting a program only plain system
/// calls are allowed, so nothing here may allocate memory.
fn lock_in(root: &CStr) -> io::Result<()> {
    let ok = done;
    let limit = |what, most| {
        let most = libc::rlimit {
            rlim_cur: most,
            rlim_max: most,
        };
        done(unsafe { libc::setrlimit(what, &most) })
    };
    unsafe {
        // If memory runs out, this goes first, and the speaker keeps working.
        let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY);
        if fd >= 0 {
            libc::write(fd, c"1000".as_ptr().cast(), 4);
            libc::close(fd);
        }
        // Encore holds the hardware open. None of that may stay open in here.
        let most = libc::sysconf(libc::_SC_OPEN_MAX).clamp(256, 65_536) as libc::c_int;
        for fd in 3..most {
            libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
        libc::setpriority(libc::PRIO_PROCESS as _, 0, 5);
        // A memory dump could contain the key.
        limit(libc::RLIMIT_CORE, 0)?;
        limit(libc::RLIMIT_NPROC, MOST_THREADS)?;
        limit(libc::RLIMIT_NOFILE, MOST_FILES)?;
        // Shared memory of this kind would outlive Soloist. Not every kernel can do this.
        libc::unshare(libc::CLONE_NEWIPC);
        ok(libc::chroot(root.as_ptr()))?;
        ok(libc::chdir(c"/".as_ptr()))?;
        ok(libc::setgroups(1, &INET_GROUP))?;
        ok(libc::setresgid(UID, UID, UID))?;
        ok(libc::setresuid(UID, UID, UID))?;
        ok(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
        // Should Encore end, Soloist does too. Has to come after the change of user, which resets it.
        ok(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0))?;
        libc::umask(0o077);
        if libc::setuid(0) == 0 {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use super::super::archive::tests::{plain, tgz};
    use super::*;
    use std::io::Write;

    /// An archive with this computer's own libraries, as far as `program` needs them, and `more`.
    pub fn libraries_for(program: &Path, more: &[(&str, &Path)]) -> Vec<u8> {
        let listed = Command::new("ldd").arg(program).output().unwrap();
        let listed = String::from_utf8(listed.stdout).unwrap();
        let paths: Vec<&str> = listed
            .split_whitespace()
            .filter(|w| w.starts_with('/'))
            .collect();
        let mut files = Vec::new();
        for p in paths {
            let name = p.rsplit('/').next().unwrap();
            let to = if name.starts_with("ld-linux") {
                LOADER.trim_start_matches('/').to_string()
            } else {
                format!("rt/{name}")
            };
            files.push((to, fs::read(p).unwrap()));
        }
        for (name, path) in more {
            files.push((format!("rt/{name}"), fs::read(path).unwrap()));
        }
        let entries: Vec<_> = files.iter().map(|(n, d)| plain(n, d)).collect();
        tgz(&entries)
    }

    /// Fills the room with a stand-in for Soloist: this computer's own shell.
    fn furnished(name: &str) -> Room {
        let room = Room::new(&PathBuf::from(format!("/run/encore-test-{name}"))).unwrap();
        let shell = fs::canonicalize("/bin/dash").unwrap();
        room.add_libraries(&libraries_for(&shell, &[])).unwrap();
        let program = fs::read(shell).unwrap();
        let archive = tgz(&[plain("x/README", b"hi"), plain("x/soloist", &program)]);
        room.add_soloist(&archive[..]).unwrap();
        room.seal().unwrap();
        room
    }

    fn say(room: &Room, script: &str) -> String {
        let out = room.soloist(&["-c", script]).unwrap().output().unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Everything in one test, because there is only one user number to go round.
    #[test]
    #[ignore = "needs root"]
    fn soloist_is_locked_in() {
        // Something the outside holds open that must not get in.
        let secret = fs::File::open("/etc/shadow").unwrap();
        unsafe { libc::fcntl(std::os::fd::AsRawFd::as_raw_fd(&secret), libc::F_SETFD, 0) };
        let room = furnished("locked");
        let dir = room.dir.clone();

        assert_eq!(say(&room, "echo works"), "works");
        let status = say(
            &room,
            "while read -r l; do echo \"$l\"; done < /proc/self/status",
        );
        let field = |name: &str| {
            let line = status.lines().find(|l| l.starts_with(name)).unwrap();
            line.split_once(':')
                .unwrap()
                .1
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let ids = format!("{UID} {UID} {UID} {UID}");
        assert_eq!((field("Uid"), field("Gid")), (ids.clone(), ids));
        assert_eq!(field("Groups"), INET_GROUP.to_string());
        assert_eq!(field("CapEff"), "0000000000000000");
        assert_eq!(field("CapPrm"), "0000000000000000");
        assert_eq!(field("NoNewPrivs"), "1");

        assert_eq!(
            say(&room, "echo /*"),
            "/bin /cache /dev /etc /proc /rt /run /rw /tmp"
        );
        assert_eq!(
            say(&room, "echo /proc/self/fd/*"),
            "/proc/self/fd/0 /proc/self/fd/1 /proc/self/fd/2 /proc/self/fd/3"
        );
        assert_eq!(
            say(&room, "read x < /proc/self/oom_score_adj; echo $x"),
            "1000"
        );
        assert_eq!(say(&room, "ulimit -c; ulimit -n; ulimit -p"), "0\n512\n192");
        assert_eq!(say(&room, "echo $HOME $PATH; pwd"), "/rw/data /bin\n/");
        assert_eq!(
            say(&room, "[ -e /proc/1 ] && echo visible || echo hidden"),
            "hidden"
        );

        let write = |path: &str| {
            say(
                &room,
                &format!("(echo x > {path}) 2>/dev/null && echo yes || echo no"),
            )
        };
        for path in [
            "/rw/data/a",
            "/tmp/a",
            "/dev/shm/b",
            "/cache/a",
            "/dev/null",
        ] {
            assert_eq!(write(path), "yes", "{path}");
        }
        for path in [
            "/bin/a",
            "/bin/soloist",
            "/rt/a",
            "/etc/passwd",
            "/a",
            "/run/a",
            "/etc/resolv.conf",
            "/rw/a",
        ] {
            assert_eq!(write(path), "no", "{path}");
        }
        fs::write(dir.join("rw/data/run-me"), "#!/bin/soloist\necho started").unwrap();
        fs::set_permissions(
            dir.join("rw/data/run-me"),
            fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        assert_eq!(
            say(&room, "/rw/data/run-me 2>/dev/null || echo refused"),
            "refused"
        );
        assert_eq!(
            say(&room, "kill -0 1 2>/dev/null && echo yes || echo no"),
            "no",
            "no power over other processes"
        );

        // The disk for music is full long before the speaker's memory is.
        let mut big = fs::File::create(dir.join("cache/big")).unwrap();
        let chunk = vec![1u8; 1 << 20];
        let fitted = (0..40)
            .take_while(|_| big.write_all(&chunk).is_ok())
            .count();
        // Not quite all of it, because the little file from above is there too.
        assert_eq!(fitted, CACHE_MB as usize - 1);
        drop(big);

        // The key arrives on standard input.
        let mut c = room.soloist(&["-c", "read -r k; echo \"got $k\""]).unwrap();
        let mut child = c.stdin(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"spak_1\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "got spak_1");

        // One that doesn't want to stop.
        let mut stubborn = room
            .soloist(&["-c", "trap '' INT; while :; do read -r x < /dev/null; done"])
            .unwrap()
            .spawn()
            .unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(processes().unwrap().len(), 1);
        let waiter = std::thread::spawn(move || stubborn.wait().unwrap());
        room.stop_all(Duration::from_millis(300));
        let end = waiter.join().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&end),
            Some(libc::SIGKILL)
        );

        drop(room);
        assert!(!dir.exists(), "nothing is left");
        let mounts = fs::read_to_string("/proc/mounts").unwrap();
        assert!(!mounts.contains("encore-test-locked"));

        // A room left behind by a crash doesn't get in the way.
        std::mem::forget(furnished("again"));
        let room = furnished("again");
        assert_eq!(say(&room, "echo works"), "works");
    }
}
