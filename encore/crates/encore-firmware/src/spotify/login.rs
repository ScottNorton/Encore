//! The saved Spotify login.
//!
//! Soloist keeps its key and login in a folder in RAM. This is the copy that survives a restart:
//! one small file on flash that only root can read. It is written when the key or the login
//! changes, and otherwise at most about once a day, to spare the flash.

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"ENCSOL1\n";
/// The files in Soloist's folder are a few kilobytes. Anything near this isn't a login.
const MOST: usize = 2 * 1024 * 1024;
const MOST_FILES: usize = 256;
const MOST_FOLDERS: usize = 64;
const MOST_DEPTH: usize = 8;

/// The key a person gets from Spotify for their own use.
#[derive(Clone, PartialEq, Eq)]
pub struct Key(String);

impl Key {
    /// Takes what someone pasted. Soloist accepts up to 4096 visible characters without spaces.
    pub fn new(pasted: &str) -> Option<Key> {
        let key = pasted.trim();
        let fine = (1..=4096).contains(&key.len()) && key.bytes().all(|b| b.is_ascii_graphic());
        fine.then(|| Key(key.to_string()))
    }

    /// Only for handing it to Soloist.
    pub fn reveal(&self) -> &str {
        &self.0
    }
}

// So that it can't end up in a log by accident.
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key")
    }
}

#[derive(Clone, PartialEq, Eq, Default)]
pub struct Login {
    /// A key that Soloist hasn't taken over yet.
    new_key: Option<Key>,
    /// The contents of Soloist's folder: paths relative to it, and data, in order of path.
    files: Vec<(String, Vec<u8>)>,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Login({} files)", self.files.len())
    }
}

fn bad(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

/// Soloist's notes about its current run.
const PASSING: [&str; 3] = ["soloist.pid", "ws.addr", "ws.port"];

/// Files that only mean something while Soloist runs, or that it can do without.
fn is_passing(path: &str) -> bool {
    let mut parts = path.split('/');
    let name = parts.next_back().unwrap_or_default().to_ascii_lowercase();
    let folder = |p: &str| {
        let p = p.to_ascii_lowercase();
        p.contains("crash") || matches!(p.as_str(), "cache" | "logs" | "tmp")
    };
    PASSING.contains(&name.as_str())
        || [".log", ".lock", ".tmp", ".dmp"]
            .iter()
            .any(|end| name.ends_with(end))
        || parts.any(folder)
}

fn is_safe(path: &str) -> bool {
    let part = |p: &str| !matches!(p, "" | "." | "..") && !p.contains(['\\', '\0']);
    path.len() <= 512 && path.split('/').count() <= MOST_DEPTH && path.split('/').all(part)
}

impl Login {
    /// Reads Soloist's folder. This runs as root on files that belong to Soloist, which could
    /// swap one for a link to something secret at any moment. So links are never followed.
    pub fn collect(folder: &Path) -> io::Result<Login> {
        let mut files = Vec::new();
        let (mut total, mut folders) = (0, 0);
        let mut todo = vec![(Held::open(folder)?, String::new())];
        while let Some((dir, prefix)) = todo.pop() {
            for entry in fs::read_dir(&dir.path)? {
                let entry = entry?;
                let Ok(name) = entry.file_name().into_string() else {
                    continue;
                };
                let path = format!("{prefix}{name}");
                let kind = entry.file_type()?;
                if !is_safe(&path) {
                    continue;
                }
                if kind.is_dir() {
                    folders += 1;
                    if folders > MOST_FOLDERS {
                        return Err(bad("Soloist keeps far more than a login"));
                    }
                    todo.push((Held::open(&entry.path())?, format!("{path}/")));
                } else if kind.is_file() && !is_passing(&path) {
                    let mut data = Vec::new();
                    let left = (MOST - total) as u64 + 1;
                    open_plain(&entry.path())?
                        .take(left)
                        .read_to_end(&mut data)?;
                    total += data.len();
                    if total > MOST || files.len() >= MOST_FILES {
                        return Err(bad("Soloist keeps far more than a login"));
                    }
                    files.push((path, data));
                }
            }
        }
        files.sort();
        Ok(Login {
            new_key: None,
            files,
        })
    }

    /// The same login with another key.
    pub fn with_key(mut self, key: Key) -> Login {
        self.new_key = Some(key);
        self
    }

    pub fn new_key(&self) -> Option<&Key> {
        self.new_key.as_ref()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.new_key.is_none()
    }

    /// Whether someone may have signed in with it. A new key alone says nothing about anyone.
    pub fn may_have_account(&self) -> bool {
        !self.files.is_empty()
    }

    /// Puts the files back, passing every new file and folder to `hand_over`. This runs as root,
    /// so it has to come before Soloist can do anything in the folder. If a link is there all the
    /// same, it leads nowhere, because every folder on the way is opened itself and held open.
    #[cfg(target_os = "linux")]
    pub fn restore(
        &self,
        folder: &Path,
        hand_over: impl Fn(&fs::File) -> io::Result<()>,
    ) -> io::Result<()> {
        for (path, data) in &self.files {
            let mut dir = Held::open(folder)?;
            let mut parts: Vec<&str> = path.split('/').collect();
            let name = parts.pop().unwrap_or_default();
            for part in parts {
                let next = dir.path.join(part);
                let is_new = match fs::create_dir(&next) {
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
                    made => made.map(|()| true)?,
                };
                dir = Held::open(&next)?;
                if is_new {
                    hand_over(&dir.open)?;
                }
            }
            let mut file = create_private(&dir.path.join(name))?;
            file.write_all(data)?;
            hand_over(&file)?;
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let key = self.new_key.as_ref().map_or("", |k| k.reveal());
        let mut parts = vec![key.as_bytes()];
        for (path, data) in &self.files {
            parts.extend([path.as_bytes(), data]);
        }
        let mut out = MAGIC.to_vec();
        out.extend((self.files.len() as u32).to_le_bytes());
        for part in parts {
            out.extend((part.len() as u32).to_le_bytes());
            out.extend(part);
        }
        out.extend(checksum(&out).to_le_bytes());
        out
    }

    fn decode(all: &[u8]) -> io::Result<Login> {
        let damaged = || bad("the saved Spotify login is damaged");
        let (body, sum) = all.split_last_chunk::<8>().ok_or_else(damaged)?;
        if checksum(body) != u64::from_le_bytes(*sum) {
            return Err(damaged());
        }
        let mut rest = body.strip_prefix(MAGIC).ok_or_else(damaged)?;
        fn part<'a>(rest: &mut &'a [u8]) -> Option<&'a [u8]> {
            let (len, after) = rest.split_first_chunk::<4>()?;
            let len = u32::from_le_bytes(*len) as usize;
            let (part, after) = after.split_at_checked(len)?;
            *rest = after;
            Some(part)
        }
        let (count, after) = rest.split_first_chunk::<4>().ok_or_else(damaged)?;
        rest = after;
        let count = u32::from_le_bytes(*count) as usize;
        if count > MOST_FILES {
            return Err(damaged());
        }
        let key = part(&mut rest).and_then(|k| std::str::from_utf8(k).ok());
        let new_key = match key.ok_or_else(damaged)? {
            "" => None,
            key => Some(Key::new(key).ok_or_else(damaged)?),
        };
        let mut files = Vec::with_capacity(count);
        for _ in 0..count {
            let path = part(&mut rest).and_then(|p| std::str::from_utf8(p).ok());
            let path = path.filter(|p| is_safe(p)).ok_or_else(damaged)?;
            let data = part(&mut rest).ok_or_else(damaged)?;
            files.push((path.to_string(), data.to_vec()));
        }
        Ok(Login { new_key, files })
    }
}

/// FNV-1a. It only has to notice a write that was cut off, not a person.
fn checksum(data: &[u8]) -> u64 {
    data.iter().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ *b as u64).wrapping_mul(0x0100_0000_01b3)
    })
}

/// A folder that stays the same one while it is read, whatever happens to its name.
struct Held {
    path: PathBuf,
    #[cfg(target_os = "linux")]
    open: fs::File,
}

impl Held {
    #[cfg(target_os = "linux")]
    fn open(path: &Path) -> io::Result<Held> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let open = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        // From here on the kernel starts at the open folder, not at its name.
        let path = PathBuf::from(format!("/proc/self/fd/{}", open.as_raw_fd()));
        Ok(Held { path, open })
    }

    #[cfg(not(target_os = "linux"))]
    fn open(path: &Path) -> io::Result<Held> {
        let path = path.to_path_buf();
        Ok(Held { path })
    }
}

/// Removes what an earlier run left behind. Soloist refuses to start next to another one, which
/// is what the leftovers of one that was stopped by force look like.
pub fn tidy(folder: &Path) {
    for name in PASSING {
        let _ = fs::remove_file(folder.join(name));
    }
}

/// The contents of a small file in Soloist's folder, without surrounding space.
pub fn read_small(path: &Path) -> Option<String> {
    let mut text = String::new();
    let file = open_plain(path).ok()?;
    file.take(256).read_to_string(&mut text).ok()?;
    Some(text.trim().to_string())
}

/// Opens a plain file, but not through a link.
fn open_plain(path: &Path) -> io::Result<fs::File> {
    let mut how = fs::OpenOptions::new();
    how.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut how, libc::O_NOFOLLOW | libc::O_NONBLOCK);
    let f = how.open(path)?;
    if f.metadata()?.is_file() {
        Ok(f)
    } else {
        Err(bad("not a plain file"))
    }
}

/// Creates a file that only its owner can read, from the first byte on.
fn create_private(path: &Path) -> io::Result<fs::File> {
    let mut how = fs::OpenOptions::new();
    how.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut how, 0o600);
    how.open(path)
}

/// The copy on flash.
pub struct Safe {
    path: PathBuf,
    /// What is on flash now, to avoid writing the same again.
    saved: Option<Login>,
}

impl Safe {
    pub fn open(path: PathBuf) -> Safe {
        // Left by a power cut in the middle of saving. It may contain a key.
        let _ = fs::remove_file(unfinished(&path));
        let saved = match fs::read(&path) {
            Ok(data) => Login::decode(&data).ok().filter(|l| !l.is_empty()),
            Err(_) => None,
        };
        Safe { path, saved }
    }

    pub fn login(&self) -> Option<&Login> {
        self.saved.as_ref()
    }

    /// Saves `login` unless it is there already. Returns whether it wrote anything.
    pub fn save(&mut self, login: Login) -> io::Result<bool> {
        if login.is_empty() || self.saved.as_ref() == Some(&login) {
            return Ok(false);
        }
        let dir = self.path.parent().ok_or_else(|| bad("no folder"))?;
        fs::create_dir_all(dir)?;
        #[cfg(unix)]
        fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
        // Written next to the old one and then swapped, so a power cut leaves one or the other.
        let new = unfinished(&self.path);
        let _ = fs::remove_file(&new);
        let write = || {
            let mut f = create_private(&new)?;
            f.write_all(&login.encode())?;
            f.sync_all()?;
            fs::rename(&new, &self.path)
        };
        if let Err(e) = write() {
            let _ = fs::remove_file(&new);
            return Err(e);
        }
        self.saved = Some(login);
        Ok(true)
    }

    pub fn forget(&mut self) -> io::Result<()> {
        self.saved = None;
        let _ = fs::remove_file(unfinished(&self.path));
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Where a new copy is written before it takes the place of the old one.
fn unfinished(path: &Path) -> PathBuf {
    path.with_extension("new")
}

/// Removes what librespot left behind on this speaker: a login that no longer works.
pub fn remove_librespot_login(folder: &Path) {
    for name in ["credentials.json", "volume"] {
        let _ = fs::remove_file(folder.join(name));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folder(PathBuf);
    impl Folder {
        fn new(name: &str) -> Folder {
            let p =
                std::env::temp_dir().join(format!("encore-login-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Folder(p)
        }
        fn put(&self, path: &str, data: &[u8]) {
            let p = self.0.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, data).unwrap();
        }
    }
    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample(name: &str) -> (Folder, Login) {
        let f = Folder::new(name);
        f.put("api_key", b"spak_secret");
        f.put("settings/prefs", b"audio.normalize_v2=true\n");
        f.put("settings/Users/someone-user/prefs", b"");
        f.put("soloist.pid", b"123");
        f.put("ws.port", b"4242");
        f.put("Crashpad/reports/big.dmp", &[0; 5000]);
        f.put("soloist.log", b"text");
        let l = Login::collect(&f.0).unwrap();
        (f, l)
    }

    #[test]
    fn only_what_lasts_is_kept() {
        let (_f, login) = sample("lasts");
        let names: Vec<&str> = login.files.iter().map(|(p, _)| p.as_str()).collect();
        assert_eq!(
            names,
            [
                "api_key",
                "settings/Users/someone-user/prefs",
                "settings/prefs"
            ]
        );
    }

    #[test]
    fn it_survives_a_restart_and_is_written_only_when_it_changes() {
        let (soloist, login) = sample("restart");
        let flash = Folder::new("restart-flash");
        let path = flash.0.join("deep/login");
        let mut safe = Safe::open(path.clone());
        assert!(safe.login().is_none());
        assert!(safe.save(login.clone()).unwrap());
        assert!(!safe.save(login.clone()).unwrap(), "nothing new");
        soloist.put("ws.port", b"5555");
        let again = Login::collect(&soloist.0).unwrap();
        assert!(!safe.save(again).unwrap(), "a new port is not a new login");

        let after = Safe::open(path.clone());
        assert_eq!(after.login(), Some(&login));
        soloist.put("api_key", b"spak_other");
        assert!(safe.save(Login::collect(&soloist.0).unwrap()).unwrap());
        fs::write(unfinished(&path), "a key from a save that was cut short").unwrap();
        safe.forget().unwrap();
        assert!(!path.exists() && !unfinished(&path).exists() && safe.login().is_none());
        safe.forget().unwrap();

        fs::write(unfinished(&path), "and another").unwrap();
        Safe::open(path.clone());
        assert!(!unfinished(&path).exists());
    }

    #[test]
    fn a_failed_save_leaves_no_key_behind() {
        let flash = Folder::new("failed");
        let path = flash.0.join("login");
        // Something in the way that a file can't replace.
        fs::create_dir_all(path.join("folder")).unwrap();
        let login = Login::default().with_key(Key::new("spak_x").unwrap());
        let mut safe = Safe::open(path.clone());
        assert!(safe.save(login).is_err());
        assert!(!unfinished(&path).exists() && safe.login().is_none());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn it_is_put_back_but_never_through_a_link() {
        let (_f, login) = sample("back");
        let fresh = Folder::new("back-fresh");
        let handed = std::cell::Cell::new(0);
        let count = |_: &fs::File| {
            handed.set(handed.get() + 1);
            Ok(())
        };
        login.restore(&fresh.0, count).unwrap();
        assert_eq!(Login::collect(&fresh.0).unwrap(), login);
        assert_eq!(handed.get(), 6, "three files and three folders");

        for link in ["settings", "settings/Users", "settings/prefs", "api_key"] {
            let (trap, elsewhere) = (Folder::new("back-trap"), Folder::new("back-elsewhere"));
            let at = trap.0.join(link);
            fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&elsewhere.0, at).unwrap();
            assert!(login.restore(&trap.0, count).is_err(), "{link}");
            assert_eq!(fs::read_dir(&elsewhere.0).unwrap().count(), 0, "{link}");
        }
    }

    #[test]
    fn far_too_many_folders_are_not_a_login() {
        let f = Folder::new("folders");
        for i in 0..=MOST_FOLDERS {
            fs::create_dir(f.0.join(i.to_string())).unwrap();
        }
        assert!(Login::collect(&f.0).is_err());
    }

    #[test]
    fn a_damaged_copy_is_not_used() {
        let (_f, login) = sample("damaged");
        let good = login.encode();
        assert_eq!(Login::decode(&good).unwrap(), login);
        for at in [0, 9, good.len() / 2, good.len() - 1] {
            let mut data = good.clone();
            data[at] ^= 1;
            assert!(Login::decode(&data).is_err(), "byte {at}");
        }
        for len in [0, 7, 20, good.len() - 1] {
            assert!(Login::decode(&good[..len]).is_err(), "cut at {len}");
        }
    }

    fn with_file(path: &str) -> Login {
        Login {
            new_key: None,
            files: vec![(path.into(), b"x".to_vec())],
        }
    }

    #[test]
    fn a_new_key_waits_next_to_the_login() {
        let (_f, login) = sample("key");
        let key = Key::new(" spak_new\n").unwrap();
        let with = login.clone().with_key(key.clone());
        let back = Login::decode(&with.encode()).unwrap();
        assert_eq!(back.new_key(), Some(&key));
        assert_eq!(
            (&back.files, back.new_key().unwrap().reveal()),
            (&login.files, "spak_new")
        );
        assert_ne!(with, login);
        let only = Login::default().with_key(key);
        assert!(!only.is_empty() && Login::default().is_empty());
        assert_eq!(Login::decode(&only.encode()).unwrap(), only);
        for bad in [
            "",
            "  ",
            "two words",
            "tab\tinside",
            "\u{e9}",
            &"x".repeat(4097),
        ] {
            assert!(Key::new(bad).is_none(), "accepted {bad:?}");
        }
    }

    #[test]
    fn a_copy_cannot_put_files_elsewhere() {
        for path in ["../x", "/etc/x", "a/../../x", "", "a//b", "a\\b"] {
            let data = with_file(path).encode();
            assert!(Login::decode(&data).is_err(), "accepted {path:?}");
        }
        assert!(Login::decode(&with_file("a/b").encode()).is_ok());
        let deep = "d/".repeat(MOST_DEPTH) + "x";
        assert!(Login::decode(&with_file(&deep).encode()).is_err());
    }

    #[test]
    fn a_folder_that_is_too_big_is_refused() {
        let f = Folder::new("big");
        f.put("a", &vec![0; MOST / 2]);
        f.put("b", &vec![0; MOST / 2 + 1]);
        assert!(Login::collect(&f.0).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn links_are_ignored_and_the_copy_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (f, login) = sample("links");
        std::os::unix::fs::symlink("/etc/passwd", f.0.join("trap")).unwrap();
        std::os::unix::fs::symlink("/etc", f.0.join("traps")).unwrap();
        assert_eq!(Login::collect(&f.0).unwrap(), login);
        assert!(open_plain(&f.0.join("trap")).is_err());
        assert!(Held::open(&f.0.join("traps")).is_err());
        // A folder that is swapped for a link after it was opened still lists its own files.
        let held = Held::open(&f.0.join("settings")).unwrap();
        fs::rename(f.0.join("settings"), f.0.join("moved")).unwrap();
        std::os::unix::fs::symlink("/etc", f.0.join("settings")).unwrap();
        let names: Vec<_> = fs::read_dir(&held.path)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        let flash = Folder::new("links-flash");
        let path = flash.0.join("d/login");
        Safe::open(path.clone()).save(login).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
    }

    #[test]
    fn nothing_secret_is_printed() {
        let (_f, login) = sample("print");
        let login = login.with_key(Key::new("spak_x").unwrap());
        assert_eq!(format!("{login:?}"), "Login(3 files)");
        assert_eq!(format!("{:?}", login.new_key()), "Some(Key)");
    }
}
