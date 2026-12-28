# Plan: libUSB Hardware Transcoding Appliance on postmarketOS (Mainline Kernel)

Status: planning only — no code yet.
Branch: `plan/libusb-android-transcoding`

## 1. Goal

Use a mobile device running **postmarketOS with a mainline Linux kernel** as a
**USB-attached hardware transcoder appliance** for nasjelly.

- The host (server/NAS) runs nasjelly and talks to the device over USB using **libusb**
  from userspace — no kernel driver needed on the host.
- The device decodes/encodes via its SoC video hardware through **mainline V4L2 codec
  APIs** (stateless/stateful request API; vendor userspace like Rockchip MPP where
  mainline lags), and streams the result back over the same USB link.
- Because the kernel is mainline and we control the device, we can expose a **custom
  USB gadget function** via the standard configfs/libcomposite framework instead of
  being limited to standard classes (MTP, ADB, UVC, etc.).

Net effect: cheap pmOS-supported hardware becomes a hot-swappable transcode
accelerator with low latency and no network stack in the loop.

## 2. Why USB + custom kernel instead of the alternatives

| Option | Pros | Cons |
|---|---|---|
| Network (LAN/USB-Ethernet/RNDIS) | zero kernel work, existing stack | latency, TCP overhead, MTU issues, Wi-Fi jitter |
| ADB / existing classes | free | slow, chatty, not designed for bulk AV streams |
| Standard gadget class (UVC/MTP/NCM) | no kernel work | class semantics fight us; no bidirectional raw bulk w/ flow control |
| **Custom gadget + libusb on host** | full control of protocol, zero-copy-ish, low latency, host needs no driver | configfs gadget setup + daemon (all mainline, no out-of-tree kernel code) |

The decisive point: mainline Linux already ships the **configfs gadget framework**
(`libcomposite` + raw bulk function), so the device side needs *configuration and a
daemon*, not an out-of-tree kernel module. The gadget (e.g. "nasjelly-tc") is simply a
bidirectional byte pipe with our own framing, while the host side stays pure libusb
(portable across Linux/macOS/Windows).

> pmOS specifics: no Android userspace, no MediaCodec/NDK. Everything below is plain
> Linux: `dwc3`/`mtu3`/`musb` UDC drivers, configfs gadget, V4L2 request-API codecs,
> ffmpeg or vendor libraries (e.g. Rockchip `librockchip_mpp`) for encoders whose
> mainline V4L2 stateful support is still landing.

## 3. Architecture overview

```
+--------------------- host ----------------------+     USB      +------- postmarketOS device ----------+
| nasjelly (Rust)                                  |             |                                       |
|  probe -> decide transcode needed                |             |  mainline kernel: configfs/libcomp   |
|  session mgr -> libusb transfer loop             |<===========>|    composite gadget, raw bulk fn     |
|    - send encode jobs + source chunks            |  bulk pipe  |    (bulk IN + bulk OUT epairs)       |
|    - receive transcoded segments                |             |    exposed as ep nodes or chardev    |
|  repackage (HLS/fMP4/DASH) -> clients            |             |    (splice-friendly)                 |
+--------------------------------------------------+             |  userspace daemon (native Linux):    |
                                                                 |    parser -> V4L2 dec (request API) |
                                                                 |    -> scale -> V4L2/MPP enc        |
                                                                 |    -> mux fMP4 -> ring -> gadget   |
                                                                 +--------------------------------------+
```

Two planes over one physical link:

- **Control plane** (bulk OUT or dedicated interrupt/bulk endpoint): job control —
  open/close session, codec params, seeks, flush, keepalive.
- **Data plane** (bulk IN/OUT): source bytes in, transcoded bytes out. Framed with
  sequence numbers for recovery/backpressure.

## 4. Transport protocol options

### 4.1 Existing protocols (fallback / baseline)

- **libusb over a raw bulk gadget function** via the mainline `configfs` +
  `libcomposite` framework (the legacy `functionfs` chardev approach is deprecated and
  removed in recent mainline). This is *not* a "standard protocol" per se — it's the
  generic escape hatch: gadget exposes vendor-specific bulk endpoints, host opens with
  libusb and claims interface 0. **This is our recommended baseline; it is entirely
  mainline, no kernel patches required.**
- **UVC (gadget)**: works with plain V4L2 on the host, but UVC is unidirectional-ish,
  adds class overhead, and the payload model (frames) doesn't match segmented media.
  Reject as primary; possible for a debug/preview stream only.
- **RNDIS/NCM over USB**: gives us TCP/IP for free; useful as a *debug fallback path*
  (then nasjelly could even treat the device as a LAN peer). Keep as a dev-mode option.
- **MTP/PTP/ADB**: rejected — latency and semantics wrong for streaming.

### 4.2 Custom wire protocol (recommended)

Simple, versioned, framing-focused. Keep it dumb; reliability comes from USB bulk
(which already has CRC + retry at link level), our protocol handles only framing,
ordering, flow control, and jobs.

```
frame := magic(2) | version(1) | type(1) | flags(2) | seq(4) | len(4) | payload
types: CTRL_REQ, CTRL_RESP, DATA_IN (source bytes), DATA_OUT (transcoded bytes),
       STAT, EVENT, SEEK, FLUSH, EOD
```

- One frame per URB-sized chunk (e.g. ≤ 64 KiB payloads; multiple frames per URB).
- `seq` enables resume after device reset and duplicate detection.
- Flow control: device advertises free ring-buffer credit in STAT; host never
  overruns the encoder input queue.
- Zero-copy-friendly: host maps source files and pushes DATA_IN frames as
  libusb async transfers; device hands decoded buffers straight to the VPU.

### 4.3 Optional upgrades (later phases)

- **Bulk streams with multiple endpoints** (separate in/out streams per session) to
  multiplex concurrent transcodes without head-of-line blocking.
- **isochronous endpoint** variant for low-latency preview passthrough.
- **DMA-buf sharing** between the V4L2 codec pipeline and the gadget endpoint
  userspace (zero-copy inside the device) — needs buffer-sharing plumbing between the
  UDC and V4L2 drivers, phase 3+.

## 5. Host side (nasjelly) design

- New module `usb_dev.rs`:
  - libusb binding (crate: `rusb` or `libusb` crate) — async via a dedicated thread +
    tokio channel bridge, since libusb is sync.
  - Device discovery by VID/PID of our gadget; hotplug via libusb hotplug callbacks.
  - Session API: `open_source(path, codec_params) -> Session`, `session.write(chunk)`,
    `session.output_stream() -> impl Stream`, `session.finish()`.
- Playback pipeline hook: `probe.rs` decides "device transcode" vs local transcode vs
  direct stream; config gets a `[usb_device]` section (enable, VID/PID, codec caps
  override, max sessions).
- Backpressure: output stream is fed into the same HLS/fMP4 machinery as local
  transcodes, so client-side behavior is unchanged.
- Failure policy: if the appliance disappears mid-stream, fall back to local
  transcode (or direct play) and mark the device degraded.

## 6. Device side design (postmarketOS, mainline kernel)

### 6.1 Kernel / gadget setup

- **No out-of-tree kernel code planned.** Use mainline pieces:
  - UDC driver for the SoC in peripheral mode (`dwc3`, `mtu3`, `musb` — whatever the
    pmOS port provides; check for a `udc` entry in sysfs),
  - `configfs` + `libcomposite` to build the composite gadget: bulk OUT + bulk IN
    endpoints (raw bulk function) + optional interrupt EP for stats; optionally bundle
    an existing function (NCM for rescue SSH) alongside for debugging.
  - Endpoint access path: open the gadget ep device nodes directly, or wrap them in a
    tiny chardev shim if poll/splice ergonomics demand it. Decide during M0.
- **USB device-mode (peripheral) capability is the hard hardware gate**: many phones
  only support host/OTG. The pmOS port matrix shows which devices have a working UDC;
  some pmOS targets are boards (Rockchip devices, etc.) where peripheral USB3 is
  easier. Verify before M0 — see risks.
- Power/thermal (no Android PowerManager): pin CPU/governor profiles via sysfs, hold
  wakeup sources during sessions, keep charging sane under sustained load; a service
  (systemd or OpenRC, depending on the pmOS init) manages session-scoped power state.

### 6.2 Userspace daemon

- Native daemon (Rust or C) on pmOS, built with normal distro toolchains (musl on the
  alpine-based pmOS):
  - gadget endpoints ↔ ring buffers ↔ codec pipeline:
    job parser → **V4L2 request-API decoder** (stateful, or stateless + control loop)
    → optional scaling/format conversion → **encoder** (V4L2 stateful where mainline
    support exists, otherwise vendor userspace such as Rockchip MPP on RK3399/RK3588
    -class devices) → fragmented MP4 muxer → writeback.
  - ffmpeg (`libavcodec` with `h264_v4l2m2m` / `hevc_v4l2m2m` / `h264_mpp`) can stand
    in for the decode/scale/mux glue in early milestones to shorten M2.
  - Ring buffers with credit-based flow control matching host protocol.
- Capability reporting: daemon advertises supported decode/encode profiles, max
  resolution/fps/bitrate, concurrent session count; host caches and respects it.
- Watchdog: kill stuck sessions (teardown via fd close / `VIDIOC_REQBUFS` reset),
  report events to host over STAT frames.
- Service management: systemd unit (or runit/OpenRC equivalent); the gadget needs no
  login session — daemon starts at boot and idles on ep reads.

## 7. Expected performance envelope

| Link | Theoretical | Practical (bulk) | Note |
|---|---|---|---|
| USB 2.0 HS | 480 Mbps | ~35 MB/s | enough for 1–2× 1080p transcodes |
| USB 3.0 SS | 5 Gbps | ~350–400 MB/s | 4K HDR headroom |

- Latency budget target: < 30 ms device-side pipeline (decode→encode) excluding
  codec internal latency; USB adds < 1 ms per bulk transfer.
- Throughput of the *pipe* is rarely the bottleneck; encoder throughput on the SoC is.
  Plan measures both separately (loopback mode: pipe without transcoding).
- Note: many pmOS-supported phones are USB 2.0 only; the 1080p row above is the
  realistic default case. USB3 device-mode exists mainly on boards/some flagships.

## 8. Milestones

1. **M0 – Feasibility spike (gadget + codec)**: on the target pmOS device, bring up a
   minimal configfs/libcomposite gadget with two raw bulk endpoints; verify with a
   host-side libusb loopback benchmark (pyusb/rusb). In parallel, prove the local
   V4L2/MPP decode+encode path with ffmpeg at target resolution. *Gates: sustained
   > 30 MB/s on USB2 / > 200 MB/s on USB3, and a working 1080p transcode loop.*
2. **M1 – Protocol + daemon skeleton**: framing library (shared Rust crate), daemon
   that echoes DATA_IN → DATA_OUT with flow control over the gadget endpoints.
   Host-side `usb_dev.rs` loopback mode in nasjelly.
3. **M2 – Real transcode path**: daemon wired to V4L2/MPP codecs; H.264 1080p →
   H.264 (and HEVC where the SoC supports it); nasjelly plays back through the
   appliance end-to-end.
4. **M3 – Productization**: capability negotiation, multi-session, hotplug/failover,
   thermal-aware scheduling, pmOS image build instructions (deviceopts; upstream the
   device-port gadget/codec fixes where they belong).
5. **M4 – Zero-copy/latency tuning**: dma-buf sharing between V4L2 and the gadget ep
   userspace, splice, optional iso preview.

## 9. Risks & open questions

- **Device-mode USB hardware**: many phones lack peripheral-mode USB; the pmOS device
  wiki/port matrix shows which devices have a working UDC. Boards (e.g. Rockchip
  devices) are often easier for USB3 peripheral. Decide target hardware before M0.
- **pmOS port maturity**: DRAM/Wi-Fi/PMIC quirks vary per device port; pick one with
  an active port and stable sustained-transfer behavior.
- **Mainline codec driver coverage is uneven**: V4L2 stateful decode/encode, 10-bit
  paths, and multi-session limits vary per SoC; some paths need vendor userspace
  (MPP) or still need upstream work. Capability negotiation must be empirical, not
  spec-driven.
- **Bootloader**: unlocking + (possibly) verified-boot handling is per-device; pmOS
  documents this well for supported devices.
- **libusb async on the host**: sync library needs careful threading; consider io_uring
  bulk (Linux has `USBDEVFS_BULK`) as an optimization later — but that breaks the
  "no host driver" portability story, so keep libusb as the contract.
- **Security**: the USB endpoint is an attack surface on the host; validate frames
  defensively (bounds-check len, reject oversized, fuzz the parser).
- **Power**: sustained encode will drain/brown out bus-powered setups; plan for
  externally powered hubs or devices with charge passthrough.

## 10. Deliverables of this plan phase

- [x] This document
- [x] Cross-repo implementation spec for Pixel 5 → §11
- [ ] M0 gadget loopback benchmark on redfin (fill into §7 once measured)
- [ ] Venus **encoder** proof (currently untested — gate G2 below)

---

## 11. Implementation spec: Pixel 5 (redfin) + `postmarket-pixel5`

Self-contained spec for making **nasjelly + a Pixel 5 running pmOS** work as the
hw-transcode appliance. Written to be executable from a clean checkout of the two
repos alone.

### 11.1 Repos and roles

| Repo | Path | Role in this feature |
|---|---|---|
| `nasjelly` | `~/source/nasjelly` (this repo, branch `plan/libusb-android-transcoding`) | Host side: libusb transport, session mgmt, playback integration |
| `postmarket-pixel5` | `~/source/postmarket-pixel5` | Device side: kernel config, device package, transcode daemon APKBUILD, build/flash |
| `mainline-redfin-kernel` | submodule `postmarket-pixel5/kernel/linux` (GitHub `b-runz/mainline-redfin-kernel`, branch `redfin`) | Only touched if a kernel config/dts change is needed (expected: none — see 11.3) |

Do not edit the kernel repo from the distribution repo except via the normal DEV
loop (`DEV=1 scripts/build-and-flash.sh`); commit kernel changes in the kernel repo.

### 11.2 What is already proven on redfin (from `postmarket-pixel5/docs`)

- **USB gadget works on this device today**: the initramfs composes a configfs gadget
  with RNDIS (`usb0`, 172.16.42.1) and `serial-console.sh` reconfigures it at boot —
  so DWC3 peripheral mode + typec orientation on redfin is functional.
- **Kernel config already has everything needed** (verified in
  `apkbuilds/device/testing/linux-google-redfin/config-google-redfin.aarch64`):
  `CONFIG_USB_DWC3=y`, `CONFIG_USB_DWC3_DUAL_ROLE=y`, `CONFIG_USB_DWC3_QCOM=y`,
  `CONFIG_TYPEC_QCOM_PMIC=m`, `CONFIG_USB_LIBCOMPOSITE=y`, `CONFIG_USB_CONFIGFS=y`,
  `CONFIG_USB_CONFIGFS_F_FS=y`. All built-in, not modules.
- **Venus VPU**: `qcom-venus-decoder` (`/dev/video0`) is bit-exact proven (H3–H6);
  `qcom-venus-encoder` (`/dev/video1`) **exists but has never been tested** — this is
  the single biggest technical unknown (gate G2, §11.5).
- Build/flash flow: `AVB_KEY=... scripts/build-and-flash.sh` (clean/mirror/DEV modes,
  see that repo's README). Evidence convention: `docs/evidence/H<n>/`.

### 11.3 Device-side steps (postmarket-pixel5)

**D1 — Gadget loopback proof (no code, manual, via SSH over the existing usb0 RNDIS).**
Add an f_fs function alongside rndis.usb0 (mirror the `serial-console.sh` reconfigure
pattern, or use a scratch gadget `g-tc` to avoid disturbing the rescue path):

```sh
mount -t configfs none /sys/kernel/config 2>/dev/null || true
cd /sys/kernel/config/usb_gadget
gt=g-tc
mkdir $gt && cd $gt
mkdir functions/ffs.tc
# descriptors: vendor-specific interface, bulk OUT ep1 + bulk IN ep2 (+ ints
# tbd), bDeviceClass=0xff — minimal 0x1234:0x0001
ln -s functions/ffs.tc configs/... # via gadget setup (ffs has no auto-config;
# write UDC name last: after `echo ... > UDC`, daemon opens ep0 -> ep files appear)
```

Host side (any Linux box): `python -m pip install pyusb`, claim interface 0, run a
bidirectional loopback benchmark with 64 KiB transfers. **Gate G1: sustained
> 30 MB/s each direction** (Pixel 5 is USB 3.1 Gen1; expect far more if the link
negotiates SuperSpeed — record actual `lsusb -t` speed).
If f_fs ep-file ergonomics fight us (poll/splice), fallback: keep f_fs but wrap in a
small chardev via `CONFIG_USB_RAW_GADGET`-style userspace is NOT needed — f_fs is
fine; only escalate to a kernel patch if G1 fails.

**D2 — Venus encoder proof (on device, before any daemon work).**

```sh
ffmpeg -f rawvideo -pix_fmt nv12 -s 1920x1080 -r 30 -i /dev/zero \
  -frames:v 300 -c:v h264_v4l2m2m -b:v 4M -f mp4 out.mp4   # /dev/video1
# or via v4l2-ctl --set-std / --try-vbi ... ; simplest: ffmpeg -c:v h264_v4l2m2m
```

Record: profiles/levels via `v4l2-ctl --list-codecs`, max res/fps, concurrent-session
limit, 10-bit support. **Gate G2: sustained ≥ 1× realtime 1080p H.264 encode.**
If `h264_v4l2m2m` won't drive venus-enc, try the stateless path
(`v4l2-stateless` + `h264_v4l2m2m` fallbacks) or file an upstream bug — do not fork
the venus driver for M2. Evidence → `docs/evidence/H7/`.

**D3 — New APKBUILD: `nasjelly-tcd` (transcode daemon).**
Create `apkbuilds/device/testing/nasjelly-tcd/` (or `apkbuilds/community/` if placed
outside `device/`; add to `configs/channels.cfg` visibility as needed):

- Language: **Rust** (musl target available via Alpine `rust` apkb; matches nasjelly
  code reuse for the framing crate) or C if build weight matters. Decision at D3 time.
- Shared crate `nasjelly-tc-proto` (framing, seq, flow control) — develop in the
  nasjelly repo under `proto/` and vendor/publish as an apk dep, or duplicate minimally
  until stable. Spec: keep the wire format frozen at v1 before D4.
- Daemon responsibilities: open f_fs ep0 → ep files; parse CTRL frames; drive
  ffmpeg (`-c:v h264_v4l2m2m` … `-f mp4`/`matroska` pipe) as the M2 transcode engine
  (hand-rolled V4L2 later, M3+); STAT/credit flow control; watchdog; JSON capability
  report emitted at startup for the host to read over the control plane.
- Installs: `/usr/bin/nasjelly-tcd`, `/etc/init.d/nasjelly-tcd` (OpenRC),
  udev-free (ep files are owned by the daemon's user; ship a `video`-group-style
  solution via the init script running as root and dropping privs, or set
  `RUNDIR` perms — decide at implementation).

**D4 — Device package integration (`device-google-redfin`).**

- `depends+=nasjelly-tcd`.
- Ship a gadget-config snippet + OpenRC `.start`: on boot (and on `usb0` gadget
  change) create `g-tc` with the `ffs.tc` function and bind to the same UDC as the
  existing rndis gadget (composite: rndis + ffs). Model on `serial-console.sh`
  step-2/3 logic; prefer a dedicated script
  `files/nasjelly-gadget.sh` installed by the device package.
- Do **not** put gadget setup in initfs (keep first-boot rescue path untouched);
  rootfs boot is fine.
- kernel-cmdline / modules: none expected (all built-in; venus already loaded).

**D5 — Build, flash, evidence.**

- `AVB_KEY=... DEV=1 scripts/build-and-flash.sh` for the dev loop; final artifact via
  clean mode (committed sha512sums untouched unless kernel `_commit` changes).
- Record H7+ evidence in `docs/evidence/` following the existing format:
  G1 loopback numbers, `lsusb -t`, G2 encoder proof, end-to-end transcode run,
  `dmesg` venus IRQ counters.

### 11.4 Host-side steps (nasjelly)

**H1 — `src/usb_dev.rs`**: libusb binding via `rusb` (add to `Cargo.toml`);
 discovery by VID/PID `0x1234:0x0001` (final VID/PID set in D1); hotplug via
 `rusb` context hotplug; sync-transfer thread bridged to tokio channels.

**H2 — Framing crate** `proto/` (workspace member): encode/decode §4.2 frames,
 seq/credit state machine; shared with `nasjelly-tcd` (D3).

**H3 — Session API + playback integration**: `probe.rs` capability check →
 `transcode_backend::UsbAppliance` implementing the same interface as the local
 ffmpeg path; config `[usb_device] enable/vid/pid/max_sessions/fallback_local`.

**H4 — Failover**: appliance disconnect mid-stream → mark degraded, fall back to
 local transcode or direct play; retry with backoff.

### 11.5 Gates & acceptance criteria

| Gate | Where | Criterion |
|---|---|---|
| G1 | D1 | libusb loopback > 30 MB/s sustained both directions; record negotiated speed |
| G2 | D2 | Venus encoder ≥ 1× realtime 1080p H.264; capability list recorded |
| G3 | D3+D4+H1+H2 | Host↔daemon echo loopback through the real gadget, credit flow control under a 2× oversubscribe attempt (no overrun, no stall) |
| G4 | H3 | nasjelly plays a 1080p HEVC source through the appliance end-to-end (HLS or direct), client startup < 5 s |
| G5 | H4 | Kill daemon mid-stream → host recovers via fallback without crash |

**Gate G2 (D2) extension from §11.7**: the encoder proof must additionally answer
"does venus-dec on lito decode HEVC **Main10** (yuv420p10le)?" and "does venus-enc
accept/emit 10-bit, or must the pipeline convert 10→8-bit before encode?" — the
Contact test file is Main10.

### 11.6 Suggested commit/branch layout

- `nasjelly`: keep `plan/libusb-android-transcoding` for the spec; implementation on
  `feat/usb-transcode` (H1–H4 as separate commits/PRs).
- `postmarket-pixel5`: `feat/usb-transcode` branch; D3 APKBUILD + D4 device package
  changes in one commit each; D1/D2 are evidence-only (no tree changes except
  `docs/evidence/H7/`).
- Kernel repo: untouched unless G1 forces a config/dts change (then a small PR on
  `redfin` branch + `_commit` bump + checksum regen per the pixel5 README).

### 11.7 Field test: real movie ("Contact") from the NAS

End-to-end acceptance run once H3 lands: play a real feature film from the NAS
through the appliance on the Pixel 5. This is the practical form of gate G4.

**Prerequisites:**

- Pixel 5 (serial `0A211FDD4001BN`, the H5/H6 test unit) is **attached in fastboot**
  (verified 2026-12-28). The appliance test needs it **booted into pmOS** instead:
  `fastboot boot`/flash the latest `postmarket-pixel5` image, then re-attach over
  data USB (not the fastboot port path) to the nasjelly host.
- NAS reachable via Tailscale: `ssh nas` → `ts-119-spike-1` (user `admin`, key
  `~/.ssh/id_ed25519_ts_brj_one`) — **verified working 2026-12-28**.
- **Test source (verified 2026-12-28)**, note the path is `/share/Download` (no "s"):

  ```
  /share/Download/Contact (1997) (1080p BluRay x265 HEVC 10bit DTS 5.1 Qman) [UTR]/Contact (1997).1080p.BluRay.10-bit.x265.DTS.5.1 Qman[UTR].mkv
  ```

  Probed via `/opt/bin/ffprobe` on the NAS (no `ffprobe` on PATH there):

  | Property | Value | Consequence for the appliance |
  |---|---|---|
  | Video | HEVC Main10 (`profile=2`), 1920×800 (2.35:1 scope), `yuv420p10le` | **10-bit decode must be proven at G2**, not just 8-bit |
  | Audio 0 | DTS (profile 60 → DTS-HD family) 5.1 | Alpine ffmpeg typically lacks DTS decoding → appliance must **transcode audio to AAC** (or host extracts/passes through); DTS-HD MA passthrough is out of scope |
  | Audio 1–3 | AC3 5.1/2.0 tracks | secondary; pick main track by language/index, document choice |
  | Subtitles | PGS (bitmap) in-mux + external `.srt` alongside the mkv | don't burn PGS; serve the external SRT via nasjelly's existing subtitle path (`vtt.rs`) |
  | Duration / bitrate | 8981 s (~2 h 30 m), ~9.7 Mbps total | full-film sustained-load run; file is 10.9 GB — stream, never copy to the phone |

**Steps:**

1. **Probe the source**: already done above — copy the table into the H8 evidence
   log; re-verify path exists with
   `ssh nas "ls '/share/Download/Contact (1997)*'"` if the library moves it.
2. **Confirm device in pmOS**: `adb`-free check — SSH to the phone over its usb0
   RNDIS address (`ssh mainline@172.16.42.x`), `v4l2-ctl --list-devices` shows both
   Venus nodes, `nasjelly-tcd` running, gadget `g-tc` bound (`ls
   /sys/kernel/config/usb_gadget`).
3. **Direct appliance test (bypass UI)**: from the host, run the nasjelly test hook
   (`cargo run --features … -- usb-transcode-test '<contact mkv path on NAS>'`
   or equivalent debug subcommand added in H3). Verify:
   - playback session starts, frames flow within the G4 startup budget (< 5 s),
   - `nasjelly-tcd` logs show venus dec+enc active (no SW fallback) **on the 10-bit
     HEVC stream**, audio transcode to AAC active (DTS not decodable on-device),
   - a client (browser/VLC) plays the repackaged stream without stalls for ≥ 5 min
     mid-film (seek test: jump ±10 min, must recover),
   - external SRT served alongside (PGS not burned).
4. **Failover check (G5)**: `kill -9` the daemon on the phone mid-playback → client
   must not hard-crash; host logs the degraded-device event and falls back
   (local transcode or direct play per config).
5. **Record evidence** → `postmarket-pixel5/docs/evidence/H8/`: source ffprobe
   output, negotiated USB speed (`lsusb -t`), venus IRQ counters before/after
   (`cat /sys/kernel/debug/...` or dmesg), client playback log, wall-clock timings.

**Notes:**

- If venus 10-bit HEVC decode fails at G2 (venus supports Main10 on some targets but
  lito must be verified), the fallback order is: (a) 10-bit decode + 8-bit encode is
  still a valid transcode win if only the *encoder* lacks 10-bit; (b) if the decoder
  lacks Main10, test with an 8-bit HEVC title first and file the 10-bit gap as an
  upstream issue — do not block G4 on it, document the substitution.
- Keep the film local to the NAS: the phone never stores it; the host streams it
  through the appliance, matching the production topology.
- Battery/thermal: run plugged in; a 2.5 h film at 1080p10bit transcode is a
  sustained load — note surface temp and any throttling in the evidence (feeds the
  M3 thermal-aware scheduling work).
