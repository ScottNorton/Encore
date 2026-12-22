# shellcheck shell=bash
# scripts/common.sh — shared configuration for host-side device helpers.
#
# Source this from any script that talks to the speaker over SSH:
#
#     SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
#     . "$SCRIPT_DIR/../common.sh"    # from scripts/device/*.sh
#     . "$SCRIPT_DIR/../common.sh"    # from scripts/kexec/*.sh
#
# After sourcing you have:
#
#     $ENCORE_DEVICE_IP   — target speaker (default 192.168.43.1, the AP)
#     $ENCORE_SSH_PASS    — the speaker's root password, see .encore-env.example
#     $ENCORE_SSH_PORT    — 22, or 2222 for the USB cable
#     $ENCORE_SSH_OPTS    — ssh options for the legacy ssh-rsa algorithms
#     $ENCORE_SSH         — prebuilt `sshpass ... ssh root@$ENCORE_DEVICE_IP`
#     $ENCORE_SCP         — prebuilt `sshpass ... scp` (caller appends paths)
#     encore_ssh_problem  — explains why a login failed, if waiting won't help
#
# The password goes to sshpass through the environment (`sshpass -e`), so it doesn't show up
# in the process list and may contain any character.
#
# To override the device IP per machine, drop a .encore-env file at the
# repo root (gitignored, see .encore-env.example) or export
# ENCORE_DEVICE_IP in your shell before running a script. Most scripts
# also accept a positional IP as `$1` for one-off overrides.

# Load optional user-local overrides from the repo root.
_encore_repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [ -f "$_encore_repo_root/.encore-env" ]; then
    # shellcheck disable=SC1091
    . "$_encore_repo_root/.encore-env"
fi
unset _encore_repo_root

# Defaults. The AP IP is what every speaker serves on first boot before
# it's joined your WiFi. After it's on your LAN, override via .encore-env
# (e.g. ENCORE_DEVICE_IP=encore.local or your DHCP-assigned address).
: "${ENCORE_DEVICE_IP:=192.168.43.1}"
# Speakers from before each had a password of its own accept this one until it is changed.
if [ -z "${ENCORE_SSH_PASS:-}" ]; then
    ENCORE_SSH_PASS=ridiculous
    echo "ENCORE_SSH_PASS isn't set, trying the password all speakers used to have." >&2
fi

: "${ENCORE_SSH_PORT:=22}"

ENCORE_SSH_OPTS="-o Port=$ENCORE_SSH_PORT -o HostKeyAlgorithms=+ssh-rsa -o PubkeyAcceptedKeyTypes=+ssh-rsa -o StrictHostKeyChecking=accept-new"
ENCORE_SSH="sshpass -e ssh $ENCORE_SSH_OPTS root@$ENCORE_DEVICE_IP"
ENCORE_SCP="sshpass -e scp $ENCORE_SSH_OPTS"

export SSHPASS="$ENCORE_SSH_PASS"

# For scripts that keep trying: is this failure one that trying again won't fix?
# Takes the exit code and the error output of an `sshpass -e ssh ...` call. Prints what to do
# and returns 0 if so, otherwise returns 1.
encore_ssh_problem() {
    case "$2" in
        *"IDENTIFICATION HAS CHANGED"*)
            echo "The speaker's SSH host key has changed. That is expected once, after the update" >&2
            echo "that gives each speaker its own key. If that is why, forget the old one with" >&2
            echo "  ssh-keygen -R <address of the speaker>" >&2
            return 0 ;;
    esac
    if [ "$1" -eq 5 ]; then
        echo "The speaker refused the password. Put its own into .encore-env as ENCORE_SSH_PASS." >&2
        echo "If it has none yet, or it is lost, set one in the dashboard under About." >&2
        return 0
    fi
    return 1
}

export ENCORE_DEVICE_IP ENCORE_SSH_PASS ENCORE_SSH_PORT ENCORE_SSH_OPTS ENCORE_SSH ENCORE_SCP
