//! Keeps the password's hash on `/lsync` and puts it in front of the SSH server.
//!
//! The rootfs is read-only, so a changed copy of `/etc/shadow` is mounted over it. Dropbear
//! reads the file at every login, so a change counts from the next one. New copies are
//! mounted on top of older ones: taking the old one away first would uncover the file from
//! the rootfs, with the shared password, for a moment.

use super::shadow::{self, Stored};
use super::Access;
use anyhow::{bail, Context, Result};
use rand::RngCore;
use std::ffi::CString;
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::Path;
use std::sync::Mutex;

pub const FOLDER: &str = "/lsync/encore/ssh";
const STORED: &str = "/lsync/encore/ssh/root.hash";
const SHADOW: &str = "/etc/shadow";
const BOOT_SCRIPT: &str = "/sbin/ssh_access.sh";

/// One change at a time.
static CHANGING: Mutex<()> = Mutex::new(());

pub fn boot_script_installed() -> bool {
    Path::new(BOOT_SCRIPT).exists()
}

/// Who can log in, judged by the file the SSH server reads.
pub fn access() -> Option<Access> {
    let shadow = std::fs::read_to_string(SHADOW).ok()?;
    Some(match shadow::root_field(&shadow)? {
        shadow::SHARED_HASH => Access::Shared,
        field if shadow::Hash::parse(field).is_some() => Access::Own,
        _ => Access::Closed,
    })
}

/// Has a password been set, or SSH closed, on this speaker? True for a damaged file too.
pub fn has_stored() -> bool {
    stored().is_some()
}

/// What is stored. `None` on a speaker from before there was anything to store. A damaged
/// file counts as closed: somebody had set it on purpose.
fn stored() -> Option<Stored> {
    match std::fs::read_to_string(STORED) {
        Ok(content) => Some(Stored::parse(&content).unwrap_or(Stored::Closed)),
        Err(e) if e.kind() == ErrorKind::NotFound => None,
        Err(_) => Some(Stored::Closed),
    }
}

/// Apply `new` and keep it. If either fails, nothing has changed.
pub fn set(new: &Stored) -> Result<()> {
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    apply(new)?;
    if let Err(e) = keep(new) {
        uncover();
        return Err(e);
    }
    Ok(())
}

/// Normally the boot script has done this already.
pub fn apply_stored() -> Result<()> {
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    let current = std::fs::read_to_string(SHADOW).context("read /etc/shadow")?;
    let Some(stored) = stored() else {
        // The boot script closed a new speaker but couldn't store that. Without this, the
        // speaker would look like an old one after the next restart.
        if shadow::root_field(&current) == Some(Stored::Closed.field()) {
            keep(&Stored::Closed)?;
        }
        return Ok(());
    };
    if shadow::root_field(&current) == Some(stored.field()) {
        return Ok(());
    }
    apply(&stored)
}

fn apply(new: &Stored) -> Result<()> {
    let current = std::fs::read_to_string(SHADOW).context("read /etc/shadow")?;
    let wanted = shadow::with_root(&current, new).context("/etc/shadow has no single root line")?;
    // A new name every time: the copies before it are still mounted.
    let mut random = [0u8; 8];
    rand::rngs::OsRng
        .try_fill_bytes(&mut random)
        .map_err(|e| anyhow::anyhow!("no random name: {e}"))?;
    let copy = format!("/run/encore-shadow.{:016x}", u64::from_ne_bytes(random));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&copy)
        .context("create the new shadow file")?;
    let mounted = file
        .write_all(wanted.as_bytes())
        .context("write the new shadow file")
        .and_then(|()| cover(&copy));
    if let Err(e) = mounted {
        let _ = std::fs::remove_file(&copy);
        return Err(e);
    }
    if std::fs::read_to_string(SHADOW).ok().as_deref() != Some(wanted.as_str()) {
        uncover();
        bail!("/etc/shadow didn't change");
    }
    Ok(())
}

fn cover(with: &str) -> Result<()> {
    let (from, to) = (CString::new(with)?, CString::new(SHADOW)?);
    // SAFETY: both paths are valid C strings, and a bind mount ignores the null arguments.
    let result = unsafe {
        libc::mount(
            from.as_ptr(),
            to.as_ptr(),
            std::ptr::null(),
            libc::MS_BIND,
            std::ptr::null(),
        )
    };
    if result != 0 {
        return Err(std::io::Error::last_os_error()).context("mount over /etc/shadow");
    }
    Ok(())
}

/// Take away the copy mounted last.
fn uncover() {
    // SAFETY: the path is a valid C string.
    let result = unsafe { libc::umount2(c"/etc/shadow".as_ptr(), libc::MNT_DETACH) };
    if result != 0 {
        let e = std::io::Error::last_os_error();
        tracing::warn!("SSH: could not take the new /etc/shadow away again: {e}");
    }
}

fn keep(new: &Stored) -> Result<()> {
    create_folder()?;
    replace(Path::new(STORED), new.to_file().as_bytes())
}

/// Create the folder for this speaker's secrets, for root only.
pub fn create_folder() -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(FOLDER)
        .with_context(|| format!("create {FOLDER}"))
}

/// Write a file next to the old one and swap them, so that a power cut leaves one or the other.
fn replace(path: &Path, content: &[u8]) -> Result<()> {
    let new = path.with_extension("new");
    let _ = std::fs::remove_file(&new);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)
        .with_context(|| format!("create {}", new.display()))?;
    file.write_all(content)
        .and_then(|()| file.sync_all())
        .with_context(|| format!("write {}", new.display()))?;
    swap_in(&new, path)
}

/// Move a finished file into place for good.
pub fn swap_in(new: &Path, path: &Path) -> Result<()> {
    std::fs::rename(new, path).with_context(|| format!("replace {}", path.display()))?;
    // Not every file system can sync a folder.
    if let Some(folder) = path.parent() {
        let _ = File::open(folder).and_then(|f| f.sync_all());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// Makes real mounts, so it needs root and a mount namespace of its own. `make test-ssh`
    /// runs it that way. It covers /etc, /run and /lsync before it changes anything.
    #[test]
    #[ignore = "needs root in its own mount namespace"]
    fn changes_what_the_ssh_server_reads() {
        let run = |command: &str| {
            let mut sh = std::process::Command::new("sh");
            assert!(
                sh.args(["-ec", command]).status().unwrap().success(),
                "{command}"
            );
        };
        let ours = |what| std::fs::read_link(format!("/proc/{what}/ns/mnt")).unwrap();
        assert_ne!(
            ours("self"),
            ours("1"),
            "would change this computer's own files"
        );
        run("mkdir -p /lsync; mount -t tmpfs tmpfs /lsync; mount -t tmpfs tmpfs /run");
        run("mount -t tmpfs tmpfs /etc");
        let image = format!(
            "root:{}:1:0:99999:7:::\nbin:*:1:0:9:7:::\n",
            shadow::SHARED_HASH
        );
        std::fs::write(SHADOW, &image).unwrap();
        run("mount -o remount,ro /etc");
        let own = |text| {
            let password = shadow::Password::new(text).ok().unwrap();
            Stored::Password(shadow::Hash::of(&password).unwrap())
        };
        let in_use = || {
            let shadow = std::fs::read_to_string(SHADOW).unwrap();
            assert!(shadow.ends_with("\nbin:*:1:0:9:7:::\n"));
            shadow::root_field(&shadow).unwrap().to_string()
        };

        // Nothing stored: a speaker from before.
        apply_stored().unwrap();
        assert_eq!(access(), Some(Access::Shared));
        assert!(!has_stored());

        // Set, change, and remove.
        for (new, now) in [
            (own("the first password"), Access::Own),
            (own("the second password"), Access::Own),
            (Stored::Closed, Access::Closed),
            (own("the third password"), Access::Own),
        ] {
            set(&new).unwrap();
            assert_eq!(access(), Some(now));
            assert!(in_use() == new.field() && stored() == Some(new));
        }
        let mode = |path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            (mode(FOLDER), mode(STORED), mode(SHADOW)),
            (0o700, 0o600, 0o600)
        );

        // If it can't be kept, the change must not count either.
        let before = in_use();
        run("mount -o remount,ro /lsync");
        assert!(set(&own("the fourth password")).is_err());
        assert_eq!(in_use(), before);
        run("mount -o remount,rw /lsync");

        // A factory reset leaves a password alone, and closes a speaker that has none.
        crate::ssh::on_factory_reset().unwrap();
        assert_eq!(in_use(), before);
        run("while umount /etc/shadow 2>/dev/null; do :; done; rm -r /lsync/encore");
        assert_eq!(access(), Some(Access::Shared));
        crate::ssh::on_factory_reset().unwrap();
        assert_eq!(access(), Some(Access::Closed));

        // Damaged: closed, also when Encore applies it itself.
        run("umount /etc/shadow");
        std::fs::write(STORED, "$6$half").unwrap();
        apply_stored().unwrap();
        assert_eq!(access(), Some(Access::Closed));
        assert_eq!(std::fs::read_to_string(STORED).unwrap(), "$6$half");

        // Closed by the boot script, which couldn't store it.
        std::fs::remove_file(STORED).unwrap();
        apply_stored().unwrap();
        assert!(stored() == Some(Stored::Closed));

        // If a factory reset can't close SSH, it has to say so.
        run("umount /etc/shadow; rm -r /lsync/encore; mount -o remount,ro /lsync");
        assert!(crate::ssh::on_factory_reset().is_err());
        assert_eq!(access(), Some(Access::Shared));
    }

    #[test]
    fn replacing_leaves_one_private_file() {
        let folder = std::env::temp_dir().join(format!("encore-ssh-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("root.hash");
        // Left over from a power cut.
        std::fs::write(folder.join("root.new"), "half").unwrap();
        for content in ["closed\n", "closed again\n"] {
            replace(&path, content.as_bytes()).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content);
        }
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
