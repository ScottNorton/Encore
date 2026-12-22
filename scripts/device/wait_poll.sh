#!/bin/bash
# Poll for device to come back up after reboot
. "$(dirname "$0")/../common.sh"
HOST="${1:-$ENCORE_DEVICE_IP}"
SSH_CMD="sshpass -e ssh $ENCORE_SSH_OPTS -o ConnectTimeout=3 root@$HOST"
for i in $(seq 1 40); do
    sleep 3
    RESULT=$($SSH_CMD echo UP 2>&1)
    RC=$?
    if [ $RC -eq 0 ]; then
        echo "Device back after $((i*3))s"
        exit 0
    fi
    encore_ssh_problem "$RC" "$RESULT" && exit 1
    echo "try $i..."
done
echo "Timeout waiting for device"
exit 1
