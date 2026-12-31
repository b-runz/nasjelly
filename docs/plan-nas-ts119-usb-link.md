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

### 2026-12-31 — Step 2: preflight, R1/R2 escalations fired, deploy

**Preflight inventory (§7 R1/R2):**

- R2 **FIRED**: no ffprobe anywhere (`/usr/local`, `/opt`, no entware).
- R1 **FIRED**: NAS ffmpeg 2.8.5 rejects nasjelly's segment dialect — dry-run
  of the exact `job_args` shape failed with *"H.264 bitstream malformed, no
  startcode found"* (2.8.5's mpegts muxer does not auto-insert
  `h264_mp4toannexb`; dev-host n9.1 does — verified both sides).
- Escalation executed as gated: static **ffmpeg + ffprobe** built from the
  existing FFmpeg toolchain work (b-runz fork `6c6975f92d`, worktree under
  `~/source/FFmpeg/build-ffmpeg-wt`) for armv5te-musl:
  - configure gotchas resolved: ffmpeg ignores `$CC` (needs `--cc=`); C++
    probe wants `<cc-with-++>.sh` (added thin exec-wrapper);
    `--enable-cross-compile` required (probes otherwise try to EXEC ARM
    binaries); `--disable-asm` (aligned-allocation gate; NAS serves no
    DSP-heavy path in this campaign).
  - Link shim (`build/toolchain-shim/`, generated by the sysroot script):
    rustup self-contained `crtbegin*/crtend*` (+ `crtbeginS.o` stood in for
    `crtbeginT.o` — safe: every consumer is pure C), empty `libgcc_s/eh.a`,
    `libgcc.a` = rustup's prebuilt `compiler_builtins` rlib objects (the
    `__aeabi_*` soft-ABI helpers musl's arm code calls) +
    `scripts/toolchain-shim-support.c` (mutex-serialised `__sync_*_{4,8}`
    legacy atomics ARMv5TE lacks in hardware; `rust_eh_personality` stub for
    dangling extab refs — never invoked in a pure-C binary).
  - Artifacts (static ELF ARM EABI5, stripped; qemu-arm smoke: ffprobe JSON
    matches probe.rs expectations, segment/csv/start-number dialect green):
    - `ffmpeg-static` SHA256
      `8fe256a3ce6581721c87c953017ec8b41b77baec2beb3b7a9a302ec02493963d`
    - `ffprobe-static` SHA256
      `8d773df665226ebed77cee2f6939f21a7e26d2566645603fc9893a98aaf74cb9`

**Deploy (§5.1–5.3)** — canonical copies now live in `deploy/qnap/`:
layout created under `/share/HDA_DATA/nasjelly/{bin,etc,tmp,logs}`;
`nasjelly` (SHA256 `fb869efe…91a3d`) + both static tools in `bin/`;
config points ffmpeg/ffprobe at the static builds (escalation deltas noted
in the file header). Deviations from the spec's literal text, all deliberate:

- `start.sh` detects the appliance Dev# from `/proc/bus/usb/devices` instead
  of hardcoding `003` (spec's own comment defines N that way; replug-proof).
- Server-mode CLI takes the config path **positionally** (`--config` exists
  only for the `usb-transcode-test` harness) — spec §5.2's literal
  `--config …` form would misparse.
- NAS busybox has no `sha256sum` (only md5/sha1) and no `nohup`; launch uses
  `( … &)` with full redirection. Hashes recorded host-side (above).
- A stale pre-campaign nasjelly instance (pid-family from Dec 30, config
  `/share/Download/.nasjelly/nasjelly.toml`) holds **:8096** and UDP **7359**
  (discovery). Our instance runs on :18099 with discovery gracefully disabled
  (logged). Resolution needed before the A6 playback-E2E row if Roku discovery
  is exercised — likely kill the stale instance (owner confirm).

**Server started** — `nasjelly listening on http://0.0.0.0:18099` (A1 serving
side green; library folder present).

**H-a first attempt (GN1/GN2 trigger) — BLOCKED device-side.** Harness ran,
found and opened the appliance (`connected: 0x1d6b:0x0104 … bus 1 addr 3`),
then the first control-plane exchange returned `USB I/O error: Input/Output
Error`; reproduced identically on retry; clean non-zero exit with the printed
checklist (graceful failure ✓). Kernel dmesg shows the enumeration and no
transfer-level complaints. Signature (open ok → immediate EIO on the vendor
bulk endpoints, no kernel-side error) points at the gadget side not
servicing the function endpoints: **GN0's second checkbox — `nasjelly-tcd`
started on the phone — is unverified and suspected down** (or, less likely,
R5 brownout: bus-powered from the NAS port, 2 mA reported). Phone is plugged
into the NAS with no driver-bound network interface (NCM unbound, no adb on
QNAP) → not reachable from here for inspection or service control. Owner
action requested per the master plan's on-device checklist:
`rc-service nasjelly-gadget status`, `rc-service nasjelly-tcd status`,
`TCD_` tunables in the daemon environ, battery/charge state. Everything
NAS-side is staged: once the appliance answers, rerun the H-a invocation
(§6.2) unchanged — GN1 caps/ping logging and GN2 credit-flow evidence will
come from that single run.

Evidence logs on the NAS: `logs/2026-12-31-H-a.log`,
`logs/2026-12-31-H-a-retry.log`, `logs/server.log`.

**NAS-side verification while the appliance link is blocked** (all green,
via the live server on :18099 + curl):

- Auth → `/userviews` → BurnAfterReading folder → item id → `/playbackinfo`:
  probed via the deployed static ffprobe (h264 High 696p, DTS 48 kHz 5.1(side),
  subrip, 5756.374 s — matches §2.3). Ladder decision for this source:
  `Remux { audio: Ac3 { channels: 6 }, audio_backend: Local, reasons:
  [matrix:roku-default-2026Q1, ContainerNotSupported, AudioCodecNotSupported:dts,
  target:ac3-6] }` — the H-a tier shape, with backend **Local** solely because
  the appliance caps were unreachable (graceful degradation logged:
  `usb appliance: cannot connect: USB I/O error` → 200 OK in 95 ms/5 ms cached;
  §6.5-style resilience demonstrated early, unprompted).
- Static ffmpeg carries the native `dca` (DTS) decoder + `ac3_fixed`/`aac`
  encoders, so the local tier-1 rung is executable on the NAS itself.
- **Local tier-1 HLS smoke through the full contract**: master.m3u8 served
  (TARGETDURATION 17, sequential `hls/N.ts`); segment 0 (14.765 s of content)
  fetched 200/video/mp2t 7 300 604 B starting `47 40` (TS sync ✓) in 20.7 s;
  segment 1 (10.427 s) in 9.7 s → steady-state ≈ **1.0× realtime** on Kirkwood
  for decode-DTS+encode-AC3+copy-video (informational; campaign tier work is
  appliance-borne). `transcode_dir` landed on the ext4 share (`nasjelly-hls/`),
  not /tmp tmpfs ✓; housekeeping idle-stop armed (job left self-stopping).

This de-risks A6's segment/serving machinery on real hardware independent of
the USB link; the appliance rows (GN1/GN2, H-a…H-d, tier-2) remain gated on
the phone-side check above.

### 2026-12-31 (cont.) — phone rebooted; root cause found; appliance GREEN

Owner rebooted the phone onto the NAS port. Re-enumeration exposed the
campaign's first real kernel quirk, and the rest cascaded from there:

**Root cause of the earlier EIO (R8 materialized).** Kernel 3.4.6 desyncs
the usbfs char-device **minor** from the Dev# printed in
/proc/bus/usb/devices once a device re-enumerates (boot churn left the
appliance at Dev#6 on minor **5**). Opening the Dev#-named node returned
ENODEV; libusb surfaced it as "USB I/O error" on every exchange. Proved
with `scripts/usbfs-probe.c` (raw ioctls through the same cross pipeline):
descriptor/config/claim/clear-halt all fine on minor 5, bulk OUT accepted —
transport healthy, node wrong. `start.sh` rewritten to resolve the minor
via `/sys/dev/char/189:*` readlinks matched against the VID/PID sysfs path
(node keeps the Dev# filename convention; prunes stale siblings).
Also learned: `open_source` needs an **absolute** source path (relative →
CTRL timeout), and busybox here has no `timeout`/`nohup`/`sha256sum`.

**GN1 — GREEN.** Post-fix, the server logs:
`usb appliance connected: 0x1d6b:0x0104 (bus 1 addr 6)` +
`usb appliance capabilities: mode=transcode daemon=nasjelly-tcd 0.2.0
proto=v1 limits=1920x1080@30 <= 8000kbps sessions=1 decode=[h264,hevc]
encode=[h264] audio_dec=[aac,ac3,mp3,opus,flac,vorbis] audio_enc=[aac,ac3]
seek=false echo=true`. Ping-RTT logging has no caller yet (H4 supervisor
pending) — noted, not gating.

**Harness rows (real cable, real movie):**

- Fixture control (master-plan recipe, 2 s h264/aac MPEG-TS): **rc=0** —
  48 KiB in / 420 KiB out / 0.8 s (known-good shape: 94/397/0.8).
- H-c form (`--audio-only --audio-codec ac3 --audio-channels 6 --window 60`
  on Burn After Reading): **rc=0** — output ffprobes `ac3/48000/6ch`; the
  daemon **decodes DTS despite caps not listing it** (see findings).
- H-a form (`--audio-only --window 60`, harness defaults aac/stereo):
  **rc=0** — output `aac/48000/2ch`.
- Accounting caveat (both): harness `PUSH_CAP` = 8 MiB truncates the feed
  before a 60 s × 1536 kbps window completes (effective in ≈ 1118 kbps vs
  expected 11250 KiB; harness prints both numbers and passes anyway).
  Whole-file streaming is explicitly H3 territory → **H-d (full file) is
  blocked by harness design**, and H-b (--window 300) will measure a
  capped ~43 s effective sustained window, not 300 s. Structural finding,
  owner decision needed on raising PUSH_CAP vs re-scoping the rows.
- Full-path control on **Matroska** input fails (fixture remuxed to .mkv:
  open ok, push ok, 0 bytes back; same shape as the original movie run)
  while MPEG-TS input succeeds → the daemon's input pipeline handles TS but
  not MKV (device-side ffmpeg build gap, or forced TS demux). Tier rows are
  unaffected (their feeds are `-f mpegts` by construction); recorded as a
  device-image finding.

**A5 tier-1 + A6 playback E2E — demonstrated through the real API path.**
First attempt exposed a host-side bug: §12.6 retry re-ran the video-slice
ffmpeg without `-y`, colliding with its own leftover (`File already
exists`) and degrading even when the appliance was fine; the exists()-guard
could also have served a half-written repack. Fixed in `usb_backend.rs`
(`-y` on slice+repack builders, repack writes `.part` + atomic rename,
test extended) — artifact rebuilt (SHA256 `f7295bfe…c220af`), redeployed.
Clean rerun with ladder-routed URLs (`AudioBackend=appliance`):

```
tier1: c126ea2d…:tier1:1:ac36 window 0 in 3107 KiB out 777 KiB (2.8s since start)
tier1: c126ea2d…:tier1:1:ac36 window 1 in 4404 KiB out 1152 KiB (8.0s since start)
seg 0: 200, 7 359 824 B, 3.25 s → h264 + ac3 5.1
seg 1: 200, 9 546 264 B, 5.06 s → h264 + ac3 5.1
```

Appliance attribution confirmed by the `tier1:` accounting lines and the
`nasjelly-tier1/` job dirs (intermediates cleaned; only final `.ts` remain).
Bytes_in per window matches DTS elementary ≈ bitrate × segment duration;
per-segment wall time 3–5 s vs ~15–23 s for the local converter measured
earlier — the offload advantage is visible. A6 metric capture continues
from here (throughput/realtime-factor rows pending formal H-b run).

**Transient link observations (watch items, not gate failures).** During a
mixed-load window the kernel logged repeated `usb_submit_urb returned -121`
(EOVERFLOW) plus one `did not claim interface 2` event, and the server's
cached connection took an ENODEV read failure ("No such device") —
mid-campaign link loss is H4 territory by design; dedicated tier-1 runs
afterwards were clean (no recurrence, no stall/degraded spam). If -121
reappears under load, the pre-authorized mitigation is R8's: mirror the
daemon's ≤4 KiB slice discipline host-side (Session::write currently splits
≤64 KiB; TransferParams has no size knob yet — would be a small change).

**Findings queue for the owner** (device image / campaign scope decisions):

1. Daemon input pipeline rejects Matroska (full-path control only; TS ok).
2. Caps `audio_dec` omits dts although the engine decodes it (reporting
   inaccuracy — matrix/ladder gating trusts this list elsewhere).
3. Harness PUSH_CAP=8 MiB caps every long window; H-d impossible until H3.
4. Stale pre-campaign nasjelly holds :8096 + UDP 7359 (our discovery stays
   disabled; matters only if A6 exercises Roku discovery).
5. R5: phone remains bus-powered off the NAS (2 mA reported) — charge before
   H-b/soak-length runs.

**Gadget dev-pass handoff written** (owner plugs the phone into the dev PC
for implementation + testing there): see
`postmarket-pixel5/docs/DEV-PASS-2026-12-31-gadget-gaps.md` — findings F1–F7
mapped to tcd/gadget source lines (input-fmt forced `mpegts` ⇒ the MKV
full-path gap; hardcoded stale caps `audio_decode` literal vs the pinned
engine's real DTS capability; open-path timeout contract; instability-window
division of responsibility; `TCD_MODE=echo` procedure for formal GN2; D1
VID/PID pin pointers; tier-2 readiness checks), plus dev-loop mechanics
(triage rebuild recipe, push/restart commands, USB-reenumeration warning)
and a regression matrix with the verified-good baselines. The two functional
gaps were root-caused in source, not just observed: `nasjelly-tcd.c:151/164`
(`-f mpegts` forcing) and `:535` (caps literal).