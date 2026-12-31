# FINAL SPEC: NasJelly on the TS-119 — deploy + real-movie appliance transcode test

Status: approved direction (owner, 2026-12-31). Scope: get `nasjelly` running on
the QNAP TS-119 over ssh, with the redfin (postmarketOS Pixel 5) plugged into
its USB port as the hardware-transcode appliance, and prove video/audio
transcoding end-to-end with a real movie. Device-side facts, build/flash and
phone-service verification live in `postmarket-pixel5/docs/PLAN-2026-12-31-normal-os.md`
(single source of truth there); this doc owns everything NAS-side. Step letters
H*/G* refer to `plan-libusb-android-transcoding.md`; gates here are prefixed GN.

## 1. Goal & acceptance

| # | Criterion |
|---|---|
| A1 | `nasjelly` (static armv5te-musl, USB appliance support compiled in) runs on the TS-119, serves the test library on `:18099` |
| A2 | Appliance (`1d6b:0104`) discovered from the NAS; caps + ping round-trip logged (**GN1**) |
| A3 | Echo/credit-flow control healthy over the real cable on this kernel (**GN2** ≡ master-plan G3) |
| A4 | `usb-transcode-test` harness GREEN on the real movie, including one sustained window and one full-file run |
| A5 | Tier rows demonstrated on the real file: tier-1 audio offload (DTS→AC3, video copy) and tier-2 full transcode (V4L2 encode active on the phone) |
| A6 | Playback E2E: HLS of the movie served with appliance attribution; measured throughput + realtime factor recorded |
| A7 | Zero stall-guard episodes across the campaign; deviation log appended (§6.4) |

Non-goals for this campaign: kernel work of any kind, QNAP autostart automation
(first pass starts manually), performance tuning beyond recording the gate metrics.

## 2. Fixed facts (measured live, 2026-12-31 — do not re-derive)

### 2.1 NAS (QNAP TS-119, `ssh nas`)

- Kernel 3.4.6 armv5tel (Marvell Kirkwood, ARMv5TE, no FPU); ssh `admin` = uid 0.
- usbfs mounted rw (`none on /proc/bus/usb type usbfs`); **no** `/dev/bus/usb`
  by default — `mknod` recipe works and is verified (§5.2); nodes vanish on reboot.
- Storage: `/share/HDA_DATA` (sda3, ext4) **1.7 TB free** → runtime home.
  `/mnt/ext` is **100 % full — never use**. `/tmp` is tmpfs **64 MB** → too small
  for segment scratch on long windows; `transcode_dir` goes on the share.
- `/usr/bin/ffmpeg` = **2.8.5** (2016, gcc 4.2.1, QNAP cross-build) with
  `--disable-decoder=ac3,dca,truehd,eac3,hevc` and matching encoders disabled:
  the NAS cannot decode DTS/HEVC or encode AC3 locally. Appliance-borne work is
  unaffected; NAS-side usage is limited to probing + copy/mux paths (§7 R1).
- **No `ffprobe` anywhere found yet** → preflight inventory step, else deploy a
  static one (§7 R2).
- Tools present: busybox sh (quirky: no `grep -a/-o/-m`, no `find -L`, no `head -c`),
  `ip`, `iptables` (tables absent — irrelevant here), `insmod/rmmod` (not needed
  for this campaign), `/tmp` writable.
- Toolchain on the build host (verified): clang 23.1.7 + llvm-ar/llvm-ranlib +
  rust-lld; `clang --target=armv5te-unknown-linux-musleabi -march=armv5te
  -mfloat-abi=soft` compiles cleanly (smoke-tested); rustc 1.101 ships
  self-contained `armv5te-unknown-linux-musleabi` objects (crt*.o, libc.a) —
  the existing `.cargo/config.toml` rust-lld static setup already links them.

### 2.2 Appliance device (redfin, plugged into NAS USB)

- Enumerates as **`1d6b:0104`** rev 7.03 (gadget-default IDs until D1 pins
  them; `nasjelly.toml` candidates already match), strings Google /
  `Google Pixel 5` / serial `postmarketOS`; HS 480 Mbps behind an Alcor hub;
  bus-powered (MxPwr 2 mA reported) → charge before long sessions (§7 R5).
- Composite `acm.usb0 + ffs.tc + ncm.usb0`; the transcode channel is the
  vendor interface (class 0xFF): **bulk OUT 0x02 / bulk IN 0x83**. No host
  driver binds (and none is needed — userspace usbfs/libusb only). Endpoints
  are discovered from descriptors, never hardcoded.

### 2.3 Test asset (on the NAS, verified with its ffmpeg)

`/share/Multimedia/Burn.After.Reading.720p.BluRay.x264-REFiNED/refined-bar-blu720p.mkv`
— 4.7 GB, 95 min 56 s, 6527 kb/s overall:

- Video: h264 High, 1280x696, 23.98 fps
- Audio: **DTS, 48 kHz, 5.1** ← drives the tier-1 audio-offload row (same
  pattern as the validated `butterfly-effect.mkv` result)
- Subtitle: subrip (SRT — no burn-in policy involved)

## 3. Transport decision (H1-on-NAS)

**Primary: Option A — rusb with `vendored` libusb.** `rusb` 0.9.4 exposes
`features = ["vendored"]`; its backend `libusb1-sys` 0.7.0 carries the full
libusb 1.0.27 source and compiles ~12 C files via the `cc` crate — no
autotools, no pkg-config, no system libusb. This keeps the entire H1–H4 Rust
stack (`usb_dev.rs`/`usb_ctrl.rs`/`usb_backend.rs`, proto framing) unchanged:
the only new work is build plumbing (§4). The one-time artifacts (musl sysroot,
UAPI header overlay) are cacheable and pinned.

Decisions locked with it:

- **Vendored unconditionally** (also on dev machines): identical libusb
  version everywhere beats distro-version variance; costs seconds of build
  time. Rollback = drop the feature from the `rusb` dep line.
- **Fallback trigger**: if the vendored build fails to produce a loadable/
  working binary after two focused attempts, switch to Option B (thin raw
  usbfs backend over the existing `libc` dep — usbfs ioctls against
  `/proc/bus/usb/001/<dev>`; ABI stable since 2.6.x). Do not mix.

## 4. Build pipeline

| Step | Action |
|---|---|
| B1 | **musl sysroot (once)**: pinned musl 1.2.x tarball (record SHA256 beside `configs/toolchain.versions` philosophy in `postmarket-pixel5`), cross-built: wrapper `clang --target=armv5te-unknown-linux-musleabi -march=armv5te -mfloat-abi=soft` → `./configure --prefix=$SYSROOT && make install` into `build/qnap-sysroot/`. Stay on one 1.2.x line vs rustup's bundled musl (§7 R3). |
| B2 | **UAPI headers**: overlay `include/uapi/linux` from the pinned `kernel/linux` submodule into `$SYSROOT/include/` (supplies `linux/usbdevice_fs.h`, `magic.h`, `types.h`, `netlink.h`); add `asm/types.h` from `asm-generic` if the compiler asks. Custody rule satisfied: the kernel checkout is THE ONE kernel. |
| B3 | **Cargo wiring**: `rusb = { version = "0.9", optional = true, features = ["vendored"] }`. `usb` feature unchanged. |
| B4 | **Build script** `scripts/build-qnap.sh`: export `CC_armv5te_unknown_linux_musleabi`/`AR_…`/`RANLIB_…` = clang-wrapper/llvm-ar/llvm-ranlib (cc-rs convention: triple with non-alphanumerics → `_`; confirm via `cargo build -vv` that clang is invoked with `--target=armv5te-…`), `--sysroot=$SYSROOT` in the wrapper, and **`PKG_CONFIG_LIBDIR=/nonexistent`** so host `libudev` can't leak `USE_UDEV`/`linux_udev.c` into the cross build (verify absence in the build log). Then `cargo build --release --target armv5te-unknown-linux-musleabi` (default features). |
| B5 | **Artifact verification**: `file` → `static-pure, ELF 32-bit ARM EABI`; `readelf -d` → no needed libraries; optional qemu-arm static boot-smoke. Record SHA256. |
| B6 | **CI**: flip `.github/workflows/release.yml` to default features for this target (drop `--no-default-features`); keep artifact name `nasjelly-armv5-static`. Land as its own conventional commit(s). |

## 5. Deploy & run (over ssh)

### 5.1 Layout on the NAS (persistent volume)

```
/share/HDA_DATA/nasjelly/
├── bin/nasjelly            # + ffprobe(/ffmpeg) if §7 R1/R2 escalation lands
├── etc/nasjelly.toml       # §5.3
├── tmp/                    # transcode_dir (ext4-backed, NOT /tmp tmpfs)
├── logs/                   # campaign evidence (§6.4)
└── start.sh                # §5.2 wrapper
```

### 5.2 `start.sh` (idempotent; re-run after every reboot/plug event)

```sh
#!/bin/sh
# usbfs device node for libusb (major 189; N = Dev# from /proc/bus/usb/devices)
mkdir -p /dev/bus/usb/001
[ -e /dev/bus/usb/001/003 ] || mknod /dev/bus/usb/001/003 c 189 3
chmod 666 /dev/bus/usb/001/003
exec /share/HDA_DATA/nasjelly/bin/nasjelly \
     --config /share/HDA_DATA/nasjelly/etc/nasjelly.toml
```

(Nodes are tmpfs-backed → recreated each boot; QNAP autostart hook is a
later convenience, not a gate.)

### 5.3 `nasjelly.toml` (NAS variant — deltas vs the dev file)

```toml
username = "brj"            # test creds; LAN trial only
password = "testpw"
port = 18099
ffmpeg = "/usr/bin/ffmpeg"          # 2.8.5 — see §7 R1 for escalation path
ffprobe = "<resolved in preflight>" # §7 R2
transcode_dir = "/share/HDA_DATA/nasjelly/tmp"

[usb_device]
enable = true
candidates = ["1d6b:0104"]  # gadget-default IDs until D1 pins 1234:0001
require_vendor_class = true
max_sessions = 1
fallback_local = true

[client]
ladder = true               # playback ladder ON for the campaign

[[folders]]
name = "BurnAfterReading"
path = "/share/Multimedia/Burn.After.Reading.720p.BluRay.x264-REFiNED"
```

Run/stop: `nohup …/start.sh > …/logs/server.log 2>&1 &` over ssh; stop = kill
pid from `ps`. Library scan + playback exercised against the folder above.

## 6. Test campaign

Phone-side preconditions (services started, tunables exported, binary hashes)
are verified **from the dev machine** per the master plan's test procedure —
outside this spec's scope, one checkbox here: *appliance image booted,
`nasjelly-gadget` + `nasjelly-tcd` started* (GN0).

### 6.1 Gates

| Gate | Procedure | Pass criterion |
|---|---|---|
| GN0 | Device enumerated on NAS (`/proc/bus/usb/devices` shows `1d6b:0104`, 5 ifaces, ff iface w/ two bulk eps) | present |
| GN1 | Start server; watch logs | appliance found, **caps fetched** (profiles/limits/encoders incl. h264), **ping RTT** logged |
| GN2 | Harness echo/short-window run over the real cable | credit flow control healthy: no overrun, no stall, no park-breaker spam (= master-plan G3 on this kernel) |

### 6.2 Harness rows (real movie, `usb-transcode-test`)

Binary form: `nasjelly usb-transcode-test [--config P] [--audio-only]
[--audio-codec C] [--audio-channels N] [--window S] SOURCE` (exits 1 with a
clear message if built without the `usb` feature — A1 regression guard).

| Row | Invocation intent | Expected signature |
|---|---|---|
| H-a | `--window 60` default matrix | tier-1 decision `Remux{Ac3{6}, Appliance}`; USB-in ≈ audio-bitrate × window; video slice stays local |
| H-b | `--window 300` | sustained throughput stable over 5 min; realtime factor recorded |
| H-c | `--audio-only --audio-codec ac3 --audio-channels 6` | GL1-parity accounting (bytes_in ≈ audio kbps × window), natural finish |
| H-d | full file (no `--window`) | completes; wall-time vs 95:56 runtime recorded; zero stall episodes |

### 6.3 Tier-2 full transcode row

Force the transcode rung for this source via a `[client] profile_file` override
so the ladder routes it to the appliance (mechanism per master plan §12).
Pass criterion: appliance telemetry shows **V4L2 encoder active** (encoded
frame count climbing, `/dev/video0` busy on-phone out-of-band), served segment
ffprobes as re-encoded h264, A/V sync spot-checked.

### 6.4 Evidence & logging convention

Per row: raw log → `logs/<date>-<row>.log`; record bytes_in/out (KiB),
wall-time, realtime factor, stall episodes (must be 0), segment ffprobe
summaries, NAS CPU sample (low NAS CPU = offload proof), SHA256 of
`nasjelly` + `nasjelly-tcd` + `ffmpeg-patched`. Results table appended to this
doc (master-plan §log style). Commit log entries follow repo conventions.

### 6.5 Resilience rows (stretch, after A1–A6 green)

- Cable pull while idle → `DeviceNotFound` handled gracefully, `fallback_local`
  engages; re-plug → recovery without restarting the NAS.
- Server restart loop ×3 → GN1/GN2 re-green each time.
- NAS reboot → `start.sh` restores service unattended (manual run counts for
  this campaign).

## 7. Risks & mitigations

| # | Risk | Mitigation |
|---|---|---|
| R1 | NAS ffmpeg 2.8.5 CLI dialect vs nasjelly's segment/mux invocations (copy paths) | Preflight dry-run of one segment job; if incompatible → deploy static ffmpeg (armv5te-musl, from the existing FFmpeg toolchain work) to `bin/`, config points there. Escalation is gated, not assumed. |
| R2 | No ffprobe → probing blocked | Preflight inventory (`/usr/local/*`, `/opt`, entware paths); if absent → ship static ffprobe (same build as R1). Blocking for A1. |
| R3 | musl skew: sysroot headers vs rustup-bundled `libc.a` | Same 1.2.x line both sides; sysroot hash pinned; rebuild only on a deliberate bump. |
| R4 | Host `libudev` leaking into the cross build (`USE_UDEV`) | `PKG_CONFIG_LIBDIR=/nonexistent` (B4) + build-log assertion. |
| R5 | Phone bus-powered from NAS port; battery drain / brownout during long encodes | Charge first; monitor out-of-band; bound window lengths until soak behavior is known. |
| R6 | `/dev/bus/usb` nodes lost on reboot | `start.sh` recreates idempotently (§5.2). |
| R7 |VID/PID drift if D1 later pins `1234:0001` | `candidates` list carries both during transition (config comment). |
| R8 | Old-kernel (3.4.6) usbfs quirks | Mirror the daemon's ≤4 KiB slice discipline host-side where the harness allows; daemon stall guards stay untouched. |

## 8. Execution order

1. B1–B5 locally → verified static artifact (SHA256 recorded). *Checkpoint:
   artifact clean or Option B trigger.*
2. Preflight on NAS: ffprobe/ffmpeg resolution (R1/R2), layout §5.1, config
   §5.3, `start.sh`, GN0 enumeration check.
3. Deploy + start → **GN1** green. *Checkpoint: caps/ping logged.*
4. **GN2** → harness rows H-a…H-d (§6.2). *Checkpoint: A4.*
5. Tier-2 row (§6.3) → A5.
6. Playback E2E + metrics → A6/A7; evidence appended (§6.4).
7. Stretch resilience rows (§6.5); commit spec updates + results.

## 9. Campaign log

### 2026-12-31 — Step 1 (B1–B5) + GN0

**GN0 — GREEN.** Appliance enumerated on the NAS (`/proc/bus/usb/devices`):
`1d6b:0104` rev 7.03, Google / `Google Pixel 5` / serial `postmarketOS`,
HS 480 behind Alcor hub (Genus 058f:6254), Dev#=3 → node recipe
`/dev/bus/usb/001/003` (189:3) per §5.2 confirmed. 5 interfaces; vendor iface
(Cls=ff) exposes bulk OUT `0x02` + bulk IN `0x83`, MxPS 512, no host driver
bound — matches §2.2 exactly.

**B1/B2 — musl sysroot + UAPI overlay** (`scripts/build-qnap-sysroot.sh`,
idempotent; pins in `configs/qnap-toolchain.versions`):

- musl **1.2.6** official tarball, SHA256
  `d585fd3b613c66151fc3249e8ed44f77020cb5e6c1e635a616d3f9f82460512a`
  (cross-checked byte-identical against the Alpine distfiles mirror;
  same 1.2.x line as rustup's bundled armv5te objects — R3 satisfied).
- Cross-built with clang wrapper (`scripts/qnap-armv5-clang.sh`:
  `--target=armv5te-unknown-linux-musleabi -march=armv5te -mfloat-abi=soft
  -fuse-ld=lld`, `--sysroot` when `QNAP_SYSROOT` set). Shared `libc.so` link
  skipped deliberately (`SHARED_LIBS=`): soft-float ABI helpers need
  compiler-rt bits this toolchain lacks, and the QNAP binary is fully static
  anyway (rust-lld links rustup's self-contained crt/libc objects).
- UAPI headers come from the pinned kernel checkout's own
  `make ARCH=arm headers_install` (submodule `1afdfe0ab…`, THE one kernel):
  raw uapi copies do **not** compile from user space (`__user` annotations,
  `#warning` guard); the processed export does. Overlaid `linux/` + `asm/` +
  `asm-generic/` into the sysroot; smoke TU (usbdevice_fs/netlink structs +
  ioctls) compiles to ARM EABI5 objects.

**B3/B4/B5 — build** (`scripts/build-qnap.sh`): vendored rusb compiled in
(`CARGO_FEATURE_VENDORED=1` confirmed), `PKG_CONFIG_LIBDIR=/nonexistent` +
build-log assertion: zero `USE_UDEV`/`linux_udev` occurrences (R4 clean).
cc-rs picks the wrapper via `CC_armv5te_unknown_linux_musleabi` (verified in
`cargo build -vv`). Artifact:

```
target/armv5te-unknown-linux-musleabi/release/nasjelly
ELF 32-bit LSB executable, ARM, EABI5 version 1 (SYSV), statically linked, stripped
no dynamic entries (readelf -d)
SHA256 fb869efe5330f0c7946db30b2fda8d659c427040a303b0909298454026591a3d
```

Reproducible: clean sysroot rebuild + rebuild → identical SHA256.
Boot-smoke (optional per B5, done): `qemu-arm nasjelly` loads config and
listens on :18099. Host suite green: `cargo fmt`/`clippy --all-targets`/
`test --all` (92+28+2 pass).

**B6 — CI flipped** to default features for `armv5te-unknown-linux-musleabi`
(sparse blobless clone of the pinned kernel fork feeds `headers_install` in
CI; sysroot cached by `configs/qnap-toolchain.versions` hash). Not yet
exercised by a real tag push — first `v*` tag is the verification.