//! The shell that SSH over the USB cable gives. Not part of `scripts/test/ssh_in_image.sh`,
//! because Linux only lets a program with a single thread change its mount namespace, and QEMU
//! adds threads of its own.
#![cfg(target_os = "linux")]

mod ssh {
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    /// Run the program the way Dropbear does: as the shell, in a mount namespace of its own.
    /// `make test-ssh` gives this test one.
    #[test]
    #[ignore = "needs root in its own mount namespace"]
    fn the_usb_shell_sees_the_normal_files() {
        let view = |of: &str| std::fs::read_link(format!("/proc/{of}/ns/mnt")).unwrap();
        let normal = view("1");
        assert_ne!(view("self"), normal, "needs a mount namespace of its own");

        let mut shell = Command::new(env!("CARGO_BIN_EXE_usb_ssh"));
        shell.arg0("sh").env("HOME", "/usr");
        shell.args([
            "-c",
            "readlink /proc/self/ns/mnt; pwd; echo \"$SHELL $1\"",
            "sh",
            "a b",
        ]);
        let done = shell.output().unwrap();
        assert_eq!(String::from_utf8_lossy(&done.stderr), "");
        assert_eq!(
            String::from_utf8_lossy(&done.stdout),
            format!("{}\n/usr\n/bin/sh a b\n", normal.display())
        );
        assert!(done.status.success());
    }
}
