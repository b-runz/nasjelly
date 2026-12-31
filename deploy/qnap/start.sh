#!/bin/sh
# QNAP TS-119 service wrapper (plan-nas-ts119-usb-link §5.2).
# Idempotent: re-run after every reboot/plug event. Recreates the usbfs
# device node libusb needs and execs the server. Auto-started at boot by
# Entware's rc.unslung via /etc/init.d/S90nasjelly (same chain that starts
# S88transmission); also safe to run by hand.
#
# Deployment lives under the persistent Download share: everything outside
# /share/Download is wiped on reboot. The dot-directory keeps the deployment
# invisible to the media library listing (dot entries are skipped).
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
# Boot-order quirk: NAS and phone can cold-boot together, so the appliance may
# not be enumerated yet when this runs. Wait up to WAIT_SECS (default 300) for
# any config candidate; the server starts either way (fallback_local covers
# the no-appliance window — re-run this script after a late plug event).
#
# Server-mode CLI takes the config path positionally (--config exists only
# for the usb-transcode-test harness).
set -eu

BASE=/share/HDA_DATA/Download/.nasjelly
WAIT_SECS=${WAIT_SECS:-300}

# 0) Pidfile before any wait/exec so the service supervisor can stop us
#    mid-wait; the exec'd server keeps the same pid.
mkdir -p "$BASE/tmp" "$BASE/logs"
echo $$ > "$BASE/tmp/nasjelly.pid"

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
find_appliance() {
    for pair in $CANDS; do
        VID=${pair%%:*}
        PID=${pair##*:}
        for d in /sys/bus/usb/devices/*/; do
            [ -f "${d}idVendor" ] || continue
            if [ "$(cat "${d}idVendor")" = "$VID" ] && [ "$(cat "${d}idProduct")" = "$PID" ]; then
                APPSYS=${d%/}
                return 0
            fi
        done
    done
    return 1
}

DEADLINE=$(( $(date +%s) + WAIT_SECS ))
while :; do
    if find_appliance; then break; fi
    if [ "$(date +%s)" -ge "$DEADLINE" ]; then
        echo "start.sh: no candidate ($CANDS) after ${WAIT_SECS}s; starting server without appliance (fallback_local)" >&2
        break
    fi
    sleep 5
done

if [ -n "$APPSYS" ]; then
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
fi

exec "$BASE/bin/nasjelly" "$BASE/etc/nasjelly.toml"