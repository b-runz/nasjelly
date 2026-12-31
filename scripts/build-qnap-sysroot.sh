#!/bin/sh
# One-time musl sysroot + UAPI-header bootstrap for the QNAP TS-119 cross build
# (plan-nas-ts119-usb-link §4 B1/B2). Idempotent: rebuild only after a
# deliberate version bump (see configs/qnap-toolchain.versions, risk R3).
#
# Inputs (pinned in configs/qnap-toolchain.versions):
#   - musl source tarball (cached under build/downloads/, SHA256-verified)
#   - THE kernel checkout: postmarket-pixel5/kernel/linux submodule, used for
#     userspace-safe UAPI headers via the kernel's own `make headers_install`
#     (strips __user/__kernel__, expands _UAPI guards — raw uapi copies do not
#     compile from user space).
#
# Output: build/qnap-sysroot/ (headers + static libc.a + crt objects; no
# shared libc.so — the final binary is fully static and rust-lld links
# against rustup's self-contained objects).
set -eu

REPO=$(cd "$(dirname "$0")/.." && pwd)
BUILD=$REPO/build
TARGET_ENV=unknown-linux-musleabi
SYSROOT=$BUILD/qnap-sysroot
MUSL_VERSION=1.2.6
MUSL_SHA256=d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a
KERNEL_SRC=${KERNEL_SRC:-$HOME/source/postmarket-pixel5/kernel/linux}
CC_WRAPPER=$REPO/scripts/qnap-armv5-clang.sh

mkdir -p "$BUILD/downloads" "$BUILD/toolchain-bin"
ln -sf "$(command -v llvm-ar)" "$BUILD/toolchain-bin/ar"
ln -sf "$(command -v llvm-ranlib)" "$BUILD/toolchain-bin/ranlib"
export PATH="$BUILD/toolchain-bin:$PATH"

TARBALL=$BUILD/downloads/musl-$MUSL_VERSION.tar.gz
if [ ! -f "$TARBALL" ]; then
  curl -fsSL -o "$TARBALL" "https://musl.libc.org/releases/musl-$MUSL_VERSION.tar.gz"
fi
echo "$MUSL_SHA256  $TARBALL" | sha256sum -c -

if [ ! -f "$SYSROOT/lib/libc.a" ]; then
  rm -rf "$BUILD/musl-$MUSL_VERSION"
  tar xzf "$TARBALL" -C "$BUILD"
  (
    cd "$BUILD/musl-$MUSL_VERSION"
    # SHARED_LIBS=: the soft-float ABI helper link (libc.so) needs compiler-rt
    # bits this toolchain lacks; the QNAP binary is fully static anyway.
    CC=$CC_WRAPPER SHARED_LIBS= ./configure --prefix="$SYSROOT"
    make SHARED_LIBS=
    make SHARED_LIBS= install
  )
fi

# Link-shim for toolchains whose configure/link probes demand gcc-style bits
# the musl sysroot lacks (crtbegin*/crtend*, -lgcc): rustup ships exactly the
# right crt objects for this triple in its self-contained dir; empty libgcc
# archives satisfy the -lgcc/-lgcc_s/-lgcc_eh search (nothing references them —
# the final binary is static and rustc supplies compiler_builtins at its own
# link). crtbeginT.o (clang's -static variant) is stood in by crtbeginS.o:
# safe here because every consumer is pure C (ffmpeg core, libusb) — the
# S/T distinction only matters for C++ exception/init-array handling.
RUST_SELF_CONTAINED=$(rustc --print sysroot)/lib/rustlib/armv5te-$TARGET_ENV/lib/self-contained
SHIM=$BUILD/toolchain-shim
mkdir -p "$SHIM"
for o in crtbegin.o crtbeginS.o crtend.o crtendS.o; do
  cp -f "$RUST_SELF_CONTAINED/$o" "$SHIM/"
done
cp -f "$SHIM/crtbeginS.o" "$SHIM/crtbeginT.o"
# libgcc.a gets rustup's prebuilt compiler_builtins objects for this exact
# triple: musl's arm code calls soft-ABI helpers (__aeabi_uidiv & co.) that
# only compiler-rt/libgcc normally supplies; rustc resolves them internally,
# pure-C links (ffmpeg) need them in the archive. Empty companions satisfy
# -lgcc_s/-lgcc_eh searches (nothing references unwinding here).
BUILTINS_RLIB=$(ls "$RUST_SELF_CONTAINED"/../libcompiler_builtins-*.rlib 2>/dev/null | head -1)
if [ -n "$BUILTINS_RLIB" ]; then
  rm -rf "$BUILD/.cb-extract" && mkdir -p "$BUILD/.cb-extract"
  (cd "$BUILD/.cb-extract" && llvm-ar x "$BUILTINS_RLIB")
  rm -f "$SHIM/libgcc.a"
  (cd "$BUILD/.cb-extract" && llvm-ar rcS "$SHIM/libgcc.a" *.o)
  rm -rf "$BUILD/.cb-extract"
else
  echo "warning: no compiler_builtins rlib for $TARGET_ENV; libgcc.a left as-is" >&2
fi
[ -f "$SHIM/libgcc.a" ] || llvm-ar rcS "$SHIM/libgcc.a" </dev/null
for a in libgcc_s.a libgcc_eh.a; do
  [ -f "$SHIM/$a" ] || llvm-ar rcS "$SHIM/$a" </dev/null
done

# Support symbols (mutex-serialised __sync_*_{4,8} legacy atomics for ARMv5TE,
# rust_eh_personality stub for extracted-builtins extab refs): compile once
# against the fresh sysroot and append to the shim libgcc.a.
QW=$REPO/scripts/qnap-armv5-clang.sh
QNAP_SYSROOT="$SYSROOT" "$QW" -O2 -c "$REPO/scripts/toolchain-shim-support.c" -o "$SHIM/toolchain-shim-support.o"
llvm-ar d "$SHIM/libgcc.a" toolchain-shim-support.o 2>/dev/null || true
llvm-ar rcS "$SHIM/libgcc.a" "$SHIM/toolchain-shim-support.o"

# UAPI headers: run the pinned kernel's own headers_install (ARCH=arm) and
# overlay linux/ + asm/ + asm-generic/ into the sysroot.
USR_INC=$BUILD/qnap-usr-include
rm -rf "$USR_INC"
make -C "$KERNEL_SRC" ARCH=arm headers_install INSTALL_HDR_PATH="$USR_INC" >/dev/null
for d in linux asm asm-generic; do
  rm -rf "$SYSROOT/include/$d"
  cp -r "$USR_INC/include/$d" "$SYSROOT/include/"
done

echo "sysroot ready: $SYSROOT"