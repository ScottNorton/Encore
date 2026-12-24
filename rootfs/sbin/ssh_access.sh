#!/bin/sh
# ssh_access.sh -- decide who can log in over SSH, before SSH starts.
#
# Called by mount_partition.sh as soon as /lsync is mounted. The rootfs is read-only
# and the same on every speaker, so what belongs to one speaker is kept on /lsync and
# mounted over the file in /etc:
#
#   /lsync/encore/ssh/root.hash   the root password's hash, or the word "closed"
#   /lsync/encore/ssh/host_key    this speaker's own SSH host key
#
# Encore writes both files (encore-firmware/src/ssh/). This script only reads them,
# except on a new speaker, where it writes "closed".
#
#   root.hash missing   speaker from before this existed: the old shared password works
#   root.hash damaged   closed, because somebody had set it on purpose
#
# keep: every failure is logged and skipped. The boot must go on, and SSH must start.

LSYNC=/lsync
STORE=$LSYNC/encore/ssh
umask 077

say() { echo "ssh_access: $*"; }

# ── A speaker that never ran Encore starts out closed ──
# Only if /lsync is really there: otherwise "no Encore folder" says nothing. The folder
# is moved into place complete, so a power cut can't leave a new speaker looking old.
NEW=0
if grep -q " $LSYNC " /proc/mounts && [ ! -e $LSYNC/encore ] && [ ! -e $LSYNC/halo ]; then
    NEW=1
    rm -rf $LSYNC/encore.new
    mkdir -p $LSYNC/encore.new/ssh &&
        chmod 755 $LSYNC/encore.new &&
        echo closed > $LSYNC/encore.new/ssh/root.hash &&
        sync &&
        mv $LSYNC/encore.new $LSYNC/encore &&
        sync &&
        say "new speaker, SSH stays closed until a password is set" ||
        say "could not store that this speaker is new"
fi

# ── The password ──
# The whole file has to be exactly one of the two valid lines. The size check rules out
# anything before or after it. FIELD is what goes into root's line; "*" matches no password.
FIELD=
if [ -e $STORE/root.hash ]; then
    FIELD='*'
    SIZE=$(wc -c < $STORE/root.hash 2>/dev/null)
    if [ "${SIZE:-0}" -eq 107 ] 2>/dev/null; then
        LINE=$(grep -Ex '\$6\$[./0-9A-Za-z]{16}\$[./0-9A-Za-z]{86}' $STORE/root.hash 2>/dev/null)
        [ -n "$LINE" ] && FIELD=$LINE
    fi
    if [ "$FIELD" = '*' ] && [ "$(cat $STORE/root.hash 2>/dev/null)" != closed ]; then
        say "the stored password is damaged, SSH stays closed until a new one is set"
    fi
elif [ "$NEW" = 1 ]; then
    FIELD='*'
fi

if [ -n "$FIELD" ]; then
    SHADOW=/run/encore-shadow.boot
    rm -f $SHADOW
    if awk 'BEGIN { FS = OFS = ":" } $1 == "root" { $2 = field; n++ } { print } END { exit n != 1 }' \
            field="$FIELD" /etc/shadow > $SHADOW &&
        grep -qF "root:$FIELD:" $SHADOW &&
        mount -o bind $SHADOW /etc/shadow; then
        [ "$FIELD" = '*' ] && say "SSH is closed" || say "using this speaker's own password"
    else
        say "WARNING: could not apply the stored password"
    fi
fi

# ── The host key ──
# dropbearkey reads it with the same code the server uses. If it can't, the server
# starts with the key from the rootfs.
if [ -s $STORE/host_key ]; then
    if /usr/sbin/dropbearkey -y -f $STORE/host_key >/dev/null 2>&1 &&
        cp $STORE/host_key /run/encore-host-key.boot &&
        mount -o bind /run/encore-host-key.boot /etc/rsa_host_key; then
        say "using this speaker's own host key"
    else
        say "WARNING: could not use the stored host key"
    fi
fi
exit 0
