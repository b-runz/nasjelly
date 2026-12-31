#!/bin/sh
# Cross-compile wrapper for QNAP TS-119 (ARMv5TE, soft-float) C compilation.
# Used by: (1) the one-time musl sysroot build (B1), (2) cargo/cc-rs via
# CC_armv5te_unknown_linux_musleabi (B4).
#
# --sysroot is added whenever a musl sysroot exists (QNAP_SYSROOT env override,
# else the repo-local build/qnap-sysroot from B1/B2) so clang never falls back
# to host headers. During the musl bootstrap itself the sysroot does not exist
# yet, so no flag is added (chicken-and-egg handled by the -d guard).
#
# -fuse-ld=lld: the host's default GNU ld is x86_64-only; lld is required for
# any link step (musl's own libc.so, compiler smoke tests). Compile-only uses
# (cc-rs object compilation) are unaffected.
set -eu
SR=${QNAP_SYSROOT:-$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)/build/qnap-sysroot}
[ -d "$SR" ] || SR=
exec clang \
  --target=armv5te-unknown-linux-musleabi \
  -march=armv5te -mfloat-abi=soft -fuse-ld=lld \
  ${SR:+--sysroot="$SR"} \
  "$@"