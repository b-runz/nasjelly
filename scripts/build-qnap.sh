#!/bin/sh
# Cross-build nasjelly for the QNAP TS-119 (plan-nas-ts119-usb-link §4 B4/B5).
#
#   ./scripts/build-qnap-sysroot.sh   # one-time; see configs/qnap-toolchain.versions
#   ./scripts/build-qnap.sh           # this script (default features: usb ON)
#
# cc-rs convention: per-target env vars use the triple with non-alphanumerics
# replaced by "_" (CC_armv5te_unknown_linux_musleabi ...). The CC wrapper bakes
# in --target/-march/-mfloat-abi and adds --sysroot=$QNAP_SYSROOT.
#
# PKG_CONFIG_LIBDIR=/nonexistent keeps host libudev from leaking USE_UDEV /
# linux_udev.c into the cross build (risk R4); asserted below against the log.
set -eu

REPO=$(cd "$(dirname "$0")/.." && pwd)
TARGET=armv5te-unknown-linux-musleabi
SYSROOT=${QNAP_SYSROOT:-$REPO/build/qnap-sysroot}
LOG=$REPO/build/build-qnap.log

if [ ! -f "$SYSROOT/lib/libc.a" ]; then
  echo "error: sysroot missing; run scripts/build-qnap-sysroot.sh first" >&2
  exit 1
fi

export QNAP_SYSROOT="$SYSROOT"
# Literal names on purpose: `export CC_$X=...` indirection is not valid sh.
# llvm-binutils preferred; binutils ar/ranlib also handle ARM ELF (CI fallback).
AR_BIN=$(command -v llvm-ar || command -v ar)
RANLIB_BIN=$(command -v llvm-ranlib || command -v ranlib)
export CC_armv5te_unknown_linux_musleabi="$REPO/scripts/qnap-armv5-clang.sh"
export AR_armv5te_unknown_linux_musleabi="$AR_BIN"
export RANLIB_armv5te_unknown_linux_musleabi="$RANLIB_BIN"
export PKG_CONFIG_LIBDIR=/nonexistent

cd "$REPO"
cargo build --release --target $TARGET "$@" 2>&1 | tee "$LOG"

BIN=target/$TARGET/release/nasjelly

# R4 assertion: no udev path may have been compiled in.
if grep -q "linux_udev\|USE_UDEV" "$LOG"; then
  echo "error: libudev leaked into the cross build (R4)" >&2
  exit 1
fi

# B5 artifact verification
file "$BIN"
readelf -d "$BIN" 2>&1 | grep -q "There are no dynamic entries\|no dynamic section" \
  && echo "static: no dynamic entries (OK)" \
  || { echo "warning: binary has dynamic entries — inspect!" >&2; }
sha256sum "$BIN" | tee "$REPO/build/artifact-sha256.txt"