#!/bin/sh
# Cross-compile wrapper for QNAP TS-119 (ARMv5TE, soft-float) C compilation.
# Used by: (1) the one-time musl sysroot build (B1), (2) cargo/cc-rs via
# CC_armv5te_unknown_linux_musleabi (B4).
#
# When QNAP_SYSROOT is set (exported by scripts/build-qnap.sh for the cargo
# build), --sysroot is added so clang finds the musl headers/libraries built
# in B1/B2. It is intentionally NOT set during the musl bootstrap itself.
#
# -fuse-ld=lld: the host's default GNU ld is x86_64-only; lld is required for
# any link step (musl's own libc.so, compiler smoke tests). Compile-only uses
# (cc-rs object compilation) are unaffected.
set -eu
exec clang \
  --target=armv5te-unknown-linux-musleabi \
  -march=armv5te -mfloat-abi=soft -fuse-ld=lld \
  ${QNAP_SYSROOT:+--sysroot="$QNAP_SYSROOT"} \
  "$@"