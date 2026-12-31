#!/bin/sh
# QNAP TS-119 service wrapper (plan-nas-ts119-usb-link §5.2).
# Idempotent: re-run after every reboot/plug event. Recreates the usbfs
# device node libusb needs (nodes live in tmpfs -> gone each boot; R6) and
# execs the server. Deviation from the spec's literal text: the Dev# is
# detected from /proc/bus/usb/devices instead of hardcoded 003 (the spec's
# own comment defines N that way), so a replug that renumbers the device
# cannot strand the node. Server-mode CLI takes the config path positionally
# (--config exists only for the usb-transcode-test harness).
set -eu

BASE=/share/HDA_DATA/nasjelly
DEVS=/proc/bus/usb/devices

DEV=$(awk '
  /^T:/ { if (match($0, /Dev#[= ]*[0-9]+/)) { s = substr($0, RSTART, RLENGTH); gsub(/[^0-9]/, "", s); dev = s } }
  /^P:/ { if (index($0, "Vendor=1d6b") && index($0, "ProdID=0104")) { print dev; exit } }
' "$DEVS")

if [ -z "${DEV:-}" ]; then
  echo "start.sh: appliance 1d6b:0104 not enumerated in $DEVS" >&2
  exit 1
fi

NUM=$(printf "%03d" "$DEV")
mkdir -p /dev/bus/usb/001
[ -e "/dev/bus/usb/001/$NUM" ] || mknod "/dev/bus/usb/001/$NUM" c 189 "$DEV"
chmod 666 "/dev/bus/usb/001/$NUM"

exec "$BASE/bin/nasjelly" "$BASE/etc/nasjelly.toml"