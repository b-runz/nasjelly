#!/bin/sh
# QNAP TS-119 service wrapper (plan-nas-ts119-usb-link §5.2).
# Idempotent: re-run after every reboot/plug event. Recreates the usbfs
# device node libusb needs and execs the server.
#
# Kernel 3.4.6 quirk (R8, confirmed live 2026-12-31): the usbfs char-device
# MINOR is NOT the Dev# printed by /proc/bus/usb/devices once a device has
# re-enumerated (boot churn desyncs them: the appliance sat at Dev#6 on
# minor 5). The authoritative mapping lives in sysfs — /sys/dev/char/189:<minor>
# symlinks resolve to the device's sysfs path. So: find the appliance by
# VID/PID under /sys/bus/usb/devices, locate its 189:<minor> entry, and mknod
# with THAT minor. The node *filename* keeps the Dev#/bus convention (udev-less
# libusb constructs open paths from sysfs devnum); the minor inside is what
# the kernel honours. Stale same-bus nodes are pruned so scanners cannot trip.
#
# Server-mode CLI takes the config path positionally (--config exists only
# for the usb-transcode-test harness).
set -eu

BASE=/share/HDA_DATA/nasjelly

# 1) Appliance sysfs dir (by VID/PID; hub entries carry no idVendor).
#    Candidate pairs come from the config (source of truth): the phone boots
#    on the gadget default 1d6b:0104 and re-enumerates onto the D1-pinned
#    1234:0001 once nasjelly-gadget.sh pins it (campaign R7 transition), so
#    either identity may be the live one — try candidates in order.
CANDS=$(awk -F'"' '/^[[:space:]]*candidates[[:space:]]*=/ {for (i = 2; i <= NF; i += 2) printf "%s ", $i}' \
    "$BASE/etc/nasjelly.toml")
if [ -z "$CANDS" ]; then
    echo "start.sh: no candidates list in $BASE/etc/nasjelly.toml" >&2
    exit 1
fi
APPSYS=
for pair in $CANDS; do
    VID=${pair%%:*}
    PID=${pair##*:}
    for d in /sys/bus/usb/devices/*/; do
        [ -f "${d}idVendor" ] || continue
        if [ "$(cat "${d}idVendor")" = "$VID" ] && [ "$(cat "${d}idProduct")" = "$PID" ]; then
            APPSYS=${d%/}
            break
        fi
    done
    if [ -n "$APPSYS" ]; then break; fi
done
if [ -z "$APPSYS" ]; then
    echo "start.sh: none of the candidates ($CANDS) in /sys/bus/usb/devices" >&2
    exit 1
fi
APPSYS_NAME=$(basename "$APPSYS")
DEVNUM=$(cat "${APPSYS}/devnum" 2>/dev/null || echo 0)

# 2) Its true usbfs minor via /sys/dev/char/189:* readlink match.
command -v readlink >/dev/null 2>&1 || { echo "start.sh: readlink missing" >&2; exit 1; }
MINOR=
for c in /sys/dev/char/189:*; do
    tgt=$(readlink "$c" 2>/dev/null) || continue
    case $tgt in
        *"$APPSYS_NAME") MINOR=${c##*:}; break ;;
    esac
done
if [ -z "$MINOR" ]; then
    echo "start.sh: no /sys/dev/char/189:* entry resolving to $APPSYS_NAME" >&2
    exit 1
fi

# 3) Recreate the node (tmpfs-backed -> gone each boot; R6) with the true
#    minor, and prune stale sibling nodes from earlier incarnations.
DIR=/dev/bus/usb/001
mkdir -p "$DIR"
NODE=$DIR/$(printf "%03d" "$DEVNUM")
rm -f "$NODE"
mknod "$NODE" c 189 "$MINOR"
chmod 666 "$NODE"
for n in "$DIR"/[0-9][0-9][0-9]; do
    [ -e "$n" ] || continue
    [ "$n" = "$NODE" ] || rm -f "$n"
done

exec "$BASE/bin/nasjelly" "$BASE/etc/nasjelly.toml"