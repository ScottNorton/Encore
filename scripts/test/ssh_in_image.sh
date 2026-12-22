#!/bin/bash
# ssh_in_image.sh -- log in over SSH to a built firmware image, without a speaker.
#
# Runs the image's own shell, tools and Dropbear under QEMU, with ssh_access.sh deciding who
# gets in, and tries passwords against it. Needs root, qemu-user (registered with binfmt),
# squashfs-tools, sshpass, iproute2 and openssl. CI runs it after building the image.
#
# Usage: sudo bash scripts/test/ssh_in_image.sh build/firmware/rootfs.squashfs
set -euo pipefail

IMAGE=$(realpath "${1:?usage: $0 rootfs.squashfs}")
[ "$(id -u)" = 0 ] || { echo "needs root" >&2; exit 1; }
# Everything is mounted in a namespace of its own and is gone when this ends.
if [ -z "${IN_NAMESPACE:-}" ]; then
    IN_NAMESPACE=1 exec unshare --mount --net --pid --fork --kill-child --propagation private --mount-proc \
        bash "$0" "$IMAGE"
fi

PORT=2222
WORK=$(mktemp -d)
ROOT=$WORK/root
SERVER=
HELPERS=()
clean_up() {
    stop
    [ ${#HELPERS[@]} = 0 ] || kill "${HELPERS[@]}" 2>/dev/null || true
    # The computer's own /dev is mounted in there, so only delete once nothing is.
    if ! mountpoint -q "$ROOT" || umount -R "$ROOT"; then rm -rf --one-file-system "$WORK"; fi
}
trap clean_up EXIT
ip link set lo up
OLD=ridiculous
OWN='own: $6$ pass!'
NEXT='the next password'
FAILED=0

mkdir "$ROOT"
unsquashfs -no-progress -f -d "$ROOT" "$IMAGE" >/dev/null
mkdir -p "$ROOT"/{lsync,run,tmp,proc,dev}

ok()  { echo "  ok    $*"; }
bad() { echo "  FAIL  $*"; FAILED=1; }
# Replaces the shell it runs in, so that `$!` is the pid of the program itself.
exec_in_image() { exec env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin chroot "$ROOT" "$@"; }
in_image() { (exec_in_image "$@"); }

# Start over with an empty /run and /lsync, and everything else read-only as on the speaker.
fresh() {
    stop
    umount -R "$ROOT" 2>/dev/null || true
    mount --bind "$ROOT" "$ROOT"
    mount -t proc -o ro proc "$ROOT/proc"
    mount --rbind /dev "$ROOT/dev"
    mount -t tmpfs tmpfs "$ROOT/run"
    mount -t tmpfs tmpfs "$ROOT/tmp"
    [ "${1:-}" = no-lsync ] || mount -t tmpfs tmpfs "$ROOT/lsync"
    mount -o remount,bind,ro "$ROOT"
    # The strictest case: a mount that isn't kept private shows up everywhere.
    mount --make-rshared "$ROOT"
}

stop() {
    if [ -n "$SERVER" ]; then
        kill "$SERVER" 2>/dev/null || true
        wait "$SERVER" 2>/dev/null || true
    fi
    SERVER=
}

# What the speaker does: the script first, then the server with the options from init.rc.
boot() {
    in_image /bin/sh /sbin/ssh_access.sh || bad "ssh_access.sh returned an error"
    # A port of its own each time, so that no case can meet the server of the one before.
    PORT=$((PORT + 1))
    exec_in_image /usr/sbin/dropbear -r /etc/rsa_host_key -F -E -B -p "$PORT" \
        2>"$WORK/server.log" &
    SERVER=$!
    for _ in $(seq 100); do
        kill -0 "$SERVER" 2>/dev/null || break
        (exec 3<>"/dev/tcp/127.0.0.1/$PORT") 2>/dev/null && return
        sleep 0.1
    done
    bad "the SSH server did not start"
    cat "$WORK/server.log"
}

# Where a login comes from, where it goes, and which port. The USB cases change these.
FROM=()
VIA=()
HOST=127.0.0.1
AT=
SAY='echo in'
login() {
    SSHPASS=$1 "${FROM[@]}" sshpass -e ssh -p "${AT:-$PORT}" -o HostKeyAlgorithms=+ssh-rsa \
        -o PubkeyAcceptedKeyTypes=+ssh-rsa -o PubkeyAuthentication=no -o ConnectTimeout=10 \
        -o PreferredAuthentications=none,password,keyboard-interactive \
        -o NumberOfPasswordPrompts=1 -o RequiredRSASize=1024 \
        -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
        "${VIA[@]}" root@"$HOST" "$SAY" 2>"$WORK/ssh.log" </dev/null
}
gets_in() { [ "$(login "$1")" = in ] && ok "$2" || { bad "$2"; cat "$WORK/ssh.log"; }; }
# A refusal only counts if the server really turned the password down.
stays_out() {
    if login "$1" >/dev/null; then bad "$2"
    elif grep -q "Permission denied" "$WORK/ssh.log"; then ok "$2"
    else bad "$2 (no answer to the password)"; cat "$WORK/ssh.log"; fi
}
nobody_gets_in() {
    stays_out "$OLD" "the old shared password is refused"
    stays_out "" "an empty password is refused"
    stays_out "*" "the closed marker is no password"
}
# Only the key itself: ssh-keyscan also prints the port, which differs each time.
# Emulated, the server is sometimes too slow for the first try.
key() {
    local found
    for _ in 1 2 3 4 5; do
        found=$(ssh-keyscan -T 10 -p "$PORT" -t rsa 127.0.0.1 2>"$WORK/keyscan.log" | awk '$2 == "ssh-rsa" { print $3 }') || true
        [ -z "$found" ] || break
        sleep 1
    done
    echo "$found"
}
hash() { openssl passwd -6 -salt "$(openssl rand -hex 8)" "$1"; }
store() { mkdir -p "$ROOT/lsync/encore/ssh"; cat > "$ROOT/lsync/encore/ssh/root.hash"; }

echo "A speaker that already ran Encore"
fresh; mkdir "$ROOT/lsync/encore"; boot
gets_in "$OLD" "the old shared password still works"
stays_out "$OWN" "another password is refused"
SHARED_KEY=$(key)
[ -n "$SHARED_KEY" ] && ok "the server has a host key" || bad "the server has no host key"

echo "A speaker still named halo inside"
fresh; mkdir "$ROOT/lsync/halo"; boot
gets_in "$OLD" "the old shared password still works"

echo "/lsync can't be mounted"
fresh no-lsync; boot
gets_in "$OLD" "the old shared password still works"

echo "A new speaker"
fresh; boot
nobody_gets_in
[ "$(cat "$ROOT/lsync/encore/ssh/root.hash")" = closed ] && ok "closed is stored" || bad "closed is stored"
[ "$(stat -c %a "$ROOT/lsync/encore/ssh/root.hash")" = 600 ] && ok "only root can read it" || bad "only root can read it"
echo "  ... after a restart"
umount "$ROOT/etc/shadow"; stop; boot
nobody_gets_in

echo "A power cut while a new speaker was being marked"
fresh; mkdir -p "$ROOT/lsync/encore.new/ssh"; boot
nobody_gets_in

echo "A speaker with a password of its own"
fresh; hash "$OWN" | store
in_image /usr/sbin/dropbearkey -t rsa -s 2048 -f /lsync/encore/ssh/host_key >/dev/null 2>&1
boot
gets_in "$OWN" "its own password works"
nobody_gets_in
OWN_KEY=$(key)
[ -n "$OWN_KEY" ] && [ "$OWN_KEY" != "$SHARED_KEY" ] && ok "it has its own host key" || bad "it has its own host key"

echo "  ... changed while the server runs, the way Encore does it"
LINE=$(hash "$NEXT")
awk -F: -v OFS=: -v h="$LINE" '$1 == "root" { $2 = h } { print }' "$ROOT/etc/shadow" > "$ROOT/run/next"
chmod 600 "$ROOT/run/next"; mount --bind "$ROOT/run/next" "$ROOT/etc/shadow"
gets_in "$NEXT" "the new password works at the next login"
stays_out "$OWN" "the one before is refused"
stays_out "$OLD" "the old shared password is refused"

echo "Damaged files"
GOOD=$(hash "$OWN")
damaged() { fresh; printf "$2" "$GOOD" | store; boot; echo " $1"; nobody_gets_in; stays_out "$OWN" "its own password is refused"; }
damaged "empty" ""
damaged "cut off" "%.60s"
damaged "without the line break" "%s"
damaged "something before it" "x\n%s\n"
damaged "a second line" "%s\nroot::0:0:::::\n"
damaged "a colon in it" "%.106s:\n"

echo "A damaged host key"
fresh; hash "$OWN" | store; echo junk > "$ROOT/lsync/encore/ssh/host_key"; boot
gets_in "$OWN" "logging in still works"
KEY_NOW=$(key)
if [ "$KEY_NOW" = "$SHARED_KEY" ]; then ok "with the key from the image"; else
    bad "with the key from the image"
    echo "got '$KEY_NOW', expected '$SHARED_KEY'"
    cat "$WORK/keyscan.log" "$WORK/server.log"
fi

echo "SSH over the USB cable"
# Two computers, each in a network of its own: one on the cable, one on the WiFi. The one on the
# WiFi sends packets for the speaker's USB address straight to the speaker, as an attacker would.
computer() { unshare --net sleep infinity & HELPERS+=($!); sleep 0.5; }
plug_in() {
    ip link add usb0 type veth peer name eth0 netns "$ON_CABLE"
    ip addr add 10.55.55.1/24 dev usb0
    ip link set usb0 up
    nsenter -t "$ON_CABLE" -n ip addr add 10.55.55.10/24 dev eth0
    nsenter -t "$ON_CABLE" -n ip link set eth0 up
}
computer; ON_CABLE=${HELPERS[0]}
computer; ON_WIFI=${HELPERS[1]}
ip link add wlan0 type veth peer name eth0 netns "$ON_WIFI"
ip addr add 192.168.1.50/24 dev wlan0
ip link set wlan0 up
nsenter -t "$ON_WIFI" -n ip addr add 192.168.1.20/24 dev eth0
nsenter -t "$ON_WIFI" -n ip link set eth0 up
nsenter -t "$ON_WIFI" -n ip route add 10.55.55.1 via 192.168.1.50

cable() { FROM=(nsenter -t "$ON_CABLE" -n) HOST=10.55.55.1 AT=2222; }
wifi() { FROM=(nsenter -t "$ON_WIFI" -n) HOST=$1 AT=$2; }
here() { FROM=() HOST=$1 AT=$2; }
nobody_answers() {
    if login "$OLD" >/dev/null || ! grep -qE "refused|timed out" "$WORK/ssh.log"; then
        bad "$1"; cat "$WORK/ssh.log"
    else ok "$1"; fi
}
# The kernel accepts these before the program can turn them away.
hung_up() {
    if login "$OLD" >/dev/null || ! grep -qE "closed by|reset by" "$WORK/ssh.log"; then
        bad "$1"; cat "$WORK/ssh.log"
    else ok "$1"; fi
}
start_usb_ssh() {
    exec_in_image /usr/bin/usb_ssh 2>"$WORK/usb.log" &
    HELPERS+=($!)
    sleep 2
}

plug_in
for state in "own password" "closed"; do
    echo " $state on the WiFi"
    fresh; if [ "$state" = closed ]; then echo closed; else hash "$OWN"; fi | store
    boot; start_usb_ssh
    cable
    gets_in "$OLD" "the default password works on the cable"
    stays_out "$OWN" "another one doesn't"
    # What is started from there must not work with the default password.
    SAY='readlink /proc/self/ns/mnt'
    [ "$(login "$OLD")" = "$(readlink /proc/self/ns/mnt)" ] && ok "the shell sees the normal files" ||
        { bad "the shell sees the normal files"; cat "$WORK/ssh.log"; }
    SAY='echo in'
    # Also proves that the attacker's packets for the USB address do reach the speaker.
    wifi 10.55.55.1 "$PORT"
    [ "$state" = closed ] || gets_in "$OWN" "from the WiFi, port 22 takes the speaker's own password"
    stays_out "$OLD" "from the WiFi, port 22 still refuses the default one"
    wifi 10.55.55.1 2222; nobody_answers "from the WiFi, nobody answers for the USB address"
    wifi 192.168.1.50 2222; nobody_answers "from the WiFi, nobody answers for the WiFi address"
    here 10.55.55.1 2222; hung_up "a program on the speaker itself is cut off"
    VIA=(-B usb0); hung_up "nor if it uses the USB device"; VIA=()
    here 127.0.0.1 2222; nobody_answers "not on localhost either"
    [ "$state" = closed ] || kill "${HELPERS[-1]}"
done

echo " The USB link restarts"
ip link del usb0; sleep 3; plug_in; sleep 5
cable; gets_in "$OLD" "the cable works again"
wifi 10.55.55.1 2222; nobody_answers "the WiFi still gets no answer"
[ "$FAILED" = 0 ] || cat "$WORK/usb.log"

echo " /lsync can't be mounted"
grep -q '/usr/bin/usb_ssh' "$ROOT/sbin/mount_partition.sh" && ok "the boot starts it" || bad "the boot starts it"
kill "${HELPERS[-1]}"; fresh no-lsync
# The real script, with stand-ins for what needs the speaker's hardware.
mkdir "$ROOT/tmp/stand-ins"
for tool in insmod ifconfig nohup sleep; do
    printf '#!/bin/sh\necho "%s $*" >> /tmp/calls\n' "$tool" > "$ROOT/tmp/stand-ins/$tool"
    chmod 755 "$ROOT/tmp/stand-ins/$tool"
done
env -i PATH=/tmp/stand-ins:/usr/sbin:/usr/bin:/sbin:/bin chroot "$ROOT" /bin/sh /sbin/usb_gadget.sh || true
[ "$(grep -c '^insmod .*\.ko$' "$ROOT/tmp/calls")" = 4 ] && ok "the USB link still comes up" ||
    { bad "the USB link still comes up"; cat "$ROOT/tmp/calls"; }
start_usb_ssh; cable; gets_in "$OLD" "and SSH answers on it"
rm "$ROOT/run/encore-shadow.usb"; gets_in "$OLD" "also after its password file was lost"

stop
[ "$FAILED" = 0 ] && echo "All good." || echo "Something failed, see above."
exit "$FAILED"
