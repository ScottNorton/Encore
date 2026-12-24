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
fn has_stored() -> bool {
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

/// What to do with the stored state when Encore starts.
#[derive(Debug, PartialEq)]
enum AtStart {
    Nothing,
    Apply,
    /// The boot script closed a new speaker but couldn't store that. Without this, the speaker
    /// would look like an old one after the next restart.
    KeepClosed,
}

/// Without the boot script (only the Encore binary was updated) nothing here may close SSH,
/// because the dashboard couldn't open it again. A password the owner has set still counts:
/// otherwise the shared one would work again without anyone noticing.
fn at_start(stored: Option<&Stored>, in_use: Option<&str>, boot_script: bool) -> AtStart {
    let closed = Stored::Closed.field();
    match stored {
        None if boot_script && in_use == Some(closed) => AtStart::KeepClosed,
        None => AtStart::Nothing,
        Some(Stored::Closed) if !boot_script => AtStart::Nothing,
        // Normally the boot script has done it already.
        Some(stored) if in_use == Some(stored.field()) => AtStart::Nothing,
        Some(_) => AtStart::Apply,
    }
}

pub fn apply_stored(boot_script: bool) -> Result<()> {
    let _one = CHANGING.lock().unwrap_or_else(|e| e.into_inner());
    let current = std::fs::read_to_string(SHADOW).context("read /etc/shadow")?;
    let stored = stored();
    match (
        at_start(stored.as_ref(), shadow::root_field(&current), boot_script),
        stored,
    ) {
        (AtStart::Apply, Some(stored)) => apply(&stored),
        (AtStart::KeepClosed, _) => keep(&Stored::Closed),
        _ => Ok(()),
    }
}

/// Close SSH unless something is stored already. Returns whether it did.
pub fn close_for_reset(boot_script: bool) -> Result<bool> {
    if !boot_script || has_stored() {
        return Ok(false);
    }
    set(&Stored::Closed)?;
    Ok(true)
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
        apply_stored(true).unwrap();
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
        assert!(!close_for_reset(true).unwrap());
        assert_eq!(in_use(), before);
        run("while umount /etc/shadow 2>/dev/null; do :; done; rm -r /lsync/encore");
        assert_eq!(access(), Some(Access::Shared));
        // Only the binary was updated: neither the reset nor a restart touches SSH.
        assert!(!close_for_reset(false).unwrap());
        apply_stored(false).unwrap();
        assert!(access() == Some(Access::Shared) && !has_stored());
        assert!(close_for_reset(true).unwrap());
        assert_eq!(access(), Some(Access::Closed));
        run("umount /etc/shadow");
        apply_stored(false).unwrap();
        assert_eq!(access(), Some(Access::Shared));
        apply_stored(true).unwrap();

        // Damaged: closed, also when Encore applies it itself.
        run("umount /etc/shadow");
        std::fs::write(STORED, "$6$half").unwrap();
        apply_stored(true).unwrap();
        assert_eq!(access(), Some(Access::Closed));
        assert_eq!(std::fs::read_to_string(STORED).unwrap(), "$6$half");

        // Closed by the boot script, which couldn't store it.
        std::fs::remove_file(STORED).unwrap();
        apply_stored(true).unwrap();
        assert!(stored() == Some(Stored::Closed));

        // If a factory reset can't close SSH, it has to say so.
        run("umount /etc/shadow; rm -r /lsync/encore; mount -o remount,ro /lsync");
        assert!(close_for_reset(true).is_err());
        assert_eq!(access(), Some(Access::Shared));
    }

    #[test]
    fn without_the_boot_script_only_the_owners_password_is_applied() {
        let password = shadow::Password::new("the owner's password").ok().unwrap();
        let own = Stored::Password(shadow::Hash::of(&password).unwrap());
        let shared = Some(shadow::SHARED_HASH);
        for (stored, in_use, with, without) in [
            (None, shared, AtStart::Nothing, AtStart::Nothing),
            (None, Some("*"), AtStart::KeepClosed, AtStart::Nothing),
            (
                Some(&Stored::Closed),
                shared,
                AtStart::Apply,
                AtStart::Nothing,
            ),
            (
                Some(&Stored::Closed),
                Some("*"),
                AtStart::Nothing,
                AtStart::Nothing,
            ),
            (Some(&own), shared, AtStart::Apply, AtStart::Apply),
            (
                Some(&own),
                Some(own.field()),
                AtStart::Nothing,
                AtStart::Nothing,
            ),
        ] {
            assert_eq!(at_start(stored, in_use, true), with);
            assert_eq!(at_start(stored, in_use, false), without);
        }
        // Returns before it looks at any file.
        assert!(!close_for_reset(false).unwrap());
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
