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