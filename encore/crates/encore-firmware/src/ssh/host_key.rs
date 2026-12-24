//! An SSH host key of this speaker's own.
//!
//! The rootfs has the same key on every speaker, and it is in Harman's public firmware. Anyone
//! with it can pose as a speaker and catch the password typed into it. So each speaker makes
//! one, once. The SSH server reads its key only when it starts, so the new one counts from the
//! next restart, when `ssh_access.sh` mounts it over `/etc/rsa_host_key`.

use super::{store, HostKey};
use anyhow::{bail, Context, Result};
use rand::RngCore;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use tracing::info;

const OWN: &str = "/lsync/encore/ssh/host_key";
const NEW: &str = "/lsync/encore/ssh/host_key.new";
const IN_USE: &str = "/etc/rsa_host_key";
const DROPBEARKEY: &str = "/usr/sbin/dropbearkey";

pub fn status() -> HostKey {
    match (std::fs::read(OWN), std::fs::read(IN_USE)) {
        (Ok(own), Ok(in_use)) if own == in_use => HostKey::Own,
        (Ok(own), _) if !own.is_empty() => HostKey::Next,
        _ => HostKey::Shared,
    }
}

/// Make the key unless there is a usable one.
pub fn ensure() -> Result<()> {
    if usable(OWN) {
        return Ok(());
    }
    // Right after a first boot the kernel may not have collected enough randomness, and then
    // speakers could end up with the same key. This waits until it has. dropbearkey doesn't.
    rand::rngs::OsRng
        .try_fill_bytes(&mut [0u8; 32])
        .map_err(|e| anyhow::anyhow!("no randomness: {e}"))?;
    store::create_folder()?;
    let _ = std::fs::remove_file(NEW);
    let mut make = dropbearkey();
    make.args(["-t", "rsa", "-s", "2048", "-f", NEW]);
    // SAFETY: only calls nice(), which is safe between fork and exec.
    unsafe {
        make.pre_exec(|| {
            // It takes a while and mustn't disturb the music.
            libc::nice(19);
            Ok(())
        });
    }
    let made = make.status().context("run dropbearkey")?;
    if !made.success() || !usable(NEW) {
        let _ = std::fs::remove_file(NEW);
        bail!("dropbearkey didn't make a usable key ({made})");
    }
    std::fs::set_permissions(NEW, std::fs::Permissions::from_mode(0o600))?;
    std::fs::File::open(NEW)?.sync_all()?;
    store::swap_in(Path::new(NEW), Path::new(OWN))?;
    info!("SSH: made a host key for this speaker, in use after the next restart");
    Ok(())
}

/// Can the SSH server read this key? dropbearkey uses the same code to load it.
fn usable(path: &str) -> bool {
    Path::new(path).exists()
        && dropbearkey()
            .args(["-y", "-f", path])
            .status()
            .is_ok_and(|s| s.success())
}

fn dropbearkey() -> Command {
    let mut command = Command::new(DROPBEARKEY);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}
