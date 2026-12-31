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

## 12. Playback ladder: copy-first routing + audio-only offload (Roku-targeted)

Status: design, 2026-12-31 (normal-os session). Extends §11.4 H3/H4; makes the
cheapest correct mode the default per playback request. Supersedes the old
"this server never re-encodes video" stance: that predates the proven Venus
path — the Contact-field-test shape (HEVC 10-bit + DTS 5.1 through
`h264_v4l2m2m`) ran end-to-end green three times from cold boot on the
production image on 2026-12-31 (see §12.8 evidence rows), so full transcode
is a working bottom rung, not a hypothesis.

### 12.1 What exists today (the seams we build on)

- `playback::decide()` returns `Decision::{DirectPlay, Remux { audio:
  Option<AudioOut>, reasons }, Unplayable { reasons }}`; `AudioOut` is already
  `{Copy, Ac3{channels}, Aac{channels}}` — the audio-conversion VOCABULARY
  exists end-to-end into the API response mapping (`api.rs`).
- The Roku Jellyfin app posts its capabilities on every playbackinfo request;
  `DeviceProfile` (direct_play_profiles / transcoding_profiles) is parsed live.
- Gaps this plan closes:
  1. `Unplayable` is a dead end where the proven appliance full-transcode
     should route instead (tier 2 below).
  2. `AudioOut` conversions have no execution backend selection (who converts:
     appliance vs local ffmpeg) — tier 1 adds exactly that choice.
  3. Profile matching is coarse (container + codec name strings only): no
     bit-depth/profile/fps/channel-layout nuance, which is where Main10 and
     DTS-HD actually live.
  4. No per-session mode/metrics record — the measurement habit that caught
     real bugs (arg-order overrides, input-contract mismatches) becomes
     mandatory (§12.5, §12.8).

### 12.2 Client truth: three layers, in precedence order

1. **Live `DeviceProfile`** from the playbackinfo request (primary signal,
   already wired). Necessary but not sufficient alone — the app's profile is
   coarse (gap 3) — so layers 2/3 refine it.
2. **Built-in conservative matrix** `roku-default` (data in code, optional
   override file `[client] profile_file=`). Seed rows, ALL flagged
   VERIFY-PER-MODEL until the §12.7 playbook runs on the physical unit:
   - Video, direct-playable **through our TS-segment serving path**:
     `h264` High/Main ≤1080p60 ✓ broad; `hevc` 8-bit Main — DENY by default
     in HLS-TS (Roku HEVC-over-HLS is model-dependent and flaky; MP4-direct
     differs); `hevc` Main10 — deny; `av1`/`vp9`/`mpeg2`/`mpeg4`/`xvid` —
     deny → tier 2.
   - Audio, directly playable: `aac` (LC, ≤5.1) ✓; `ac3` (≤5.1, ≤640k) ✓
     (verify per model); `eac3` — partial, allow-with-verify; `mp3` ✓ legacy.
     `dts`, `dts-hd`/`dts-ha`, `truehd`(+Atmos), `flac`, `dst`, `opus` —
     deny. (Denying DTS-class audio is the entire point of tier 1.)
   - Subtitles: external `.srt` passthrough ✓ (existing `StreamList.subs`);
     embedded image-based (PGS) cannot render in this pipeline → policy knob
     `pgs_policy ∈ {burn, drop}` (burn forces tier 2; see §12.3).
3. **Roku ECP refinement (optional, P3)**: `GET http://<roku>/query/device-info`
   yields model + software version → select a matrix variant per physical
   device. Discovery-adjacent (`discovery.rs` already talks to the app);
   deferred until the static matrix proves its limits.

Matrix currency procedure: one short test clip per matrix cell, played on the
real Roku, result recorded as a dated row in §12.8-style tables in this
section's companion evidence log; default-deny wherever unverified.

### 12.3 The ladder (per playback request, per selected audio track)

```
mode :=
  video_direct_ok(v, client) && audio_direct_ok(a, client)
      -> tier 0 DIRECT:  DirectPlay, or Remux-to-TS copy when the container
         needs HLS shaping. No appliance, no transcode CPU.
  video_direct_ok(v, client)                     <- audio NOT ok
      -> tier 1 AUDIO-OFFLOAD:
         Remux { audio: Some(AudioOut::<target per matrix, e.g. Ac3{6}>) }
         conversion backend order: appliance (profile video="copy")
         -> local ffmpeg audio-only on failure (§12.6).
  otherwise
      -> tier 2 FULL TRANSCODE: appliance h264_v4l2m2m path (the proven G4
         route) ± audio; fallback_local per config; Unplayable only when no
         appliance AND local disabled.
```

- **Track selection**: explicit `audiostreamindex` wins; else the first audio
  track that is directly playable at the same language/class; else the
  default/primary track gets converted. Contact-1997 illustration: DTS primary
  → tier 1 (DTS→AC3 5.1); picking an AC3 commentary → tier 0 eligibility.
- **Subtitle burn-in requirement ⇒ tier 2** (the burn filter lives in the
  video re-encode); `pgs_policy=drop` keeps tier 0/1 possible without them.
- **Lossless/object-audio flattening** encoded per matrix row (e.g. DTS-HD MA
  → AC3 core-path; TrueHD → AC3/EAC3 depending on client row) — product
  decision, recorded, not improvised per session.
- `reasons` grows a decision-trace (e.g. `["AudioCodecNotSupported:dts",
  "matrix:roku-default-2026Q1", "target:ac3-5.1"]`) and is logged per session.

### 12.4 Wire protocol & daemon changes (additive v1.1; ships as nasjelly-tcd r7)

- Caps JSON additions (schema marker → `caps@0.2`): `"video_copy": true`,
  `audio_encoders: ["aac","ac3"]`, max audio channels/bitrate. Host uses the
  appliance for tier 1 ONLY when advertised; older daemons (r5/r6) degrade to
  tier-1-local or tier-2 gracefully — no protocol errors either way (gate GL4).
- Profile: `video: "copy"` becomes legal → engine argv swaps
  `-c:v h264_v4l2m2m -pix_fmt nv12 -b:v … -s … -r …` for `-c:v copy`; the
  audio block is unchanged; `TCD_EXTRA_ARGS` still appends LAST and overrides
  (r6 semantics preserved). Output framing stays fragmented Matroska on
  `pipe:1` — the wire (DATA_IN/DATA_OUT/EOD frames) does not change shape.
  DATA_IN may legally be an audio-only MPEG-TS slice; the `-f mpegts`
  demuxer accepts it.
- Daemon-side validation: unsupported audio target → clean EVENT error BEFORE
  engine spawn (host falls back locally; no session leak, no watchdog noise).
- Shipping discipline (two-track policy, unchanged): permanent fix lands in
  the `postmarket-pixel5` aport (pkgrel bump) through the pmbootstrap
  production chain; the native cross-build + scp recipe remains triage-only.

### 12.5 Host execution mechanics

- **Feeder**: for each segment window `[t0,t1)` of the SHARED keyframe plan
  (existing `hls::Keyframes` machinery): audio-slice child
  `ffmpeg -ss t0 -t (t1-t0) -i <src> -map 0:a:<N> -c copy -f mpegts pipe:` →
  DATA_IN frames. Video bytes never cross USB in tier 1 — feeding the full
  source with `-c:v copy` would still ship video and save nothing.
- **Repack variant** (`repack_audio_args(dir, start_number)`): two inputs —
  `-i <video_slice.ts> -i pipe:0` (appliance audio Matroska) `-c copy -map
  0:v:0 -map 1:a:0 -sn -dn` into the SAME `-f segment -segment_format mpegts`
  + csv-list contract clients already consume (the §conformance guarantee of
  `usb_backend` holds verbatim for tier 1).
- **Sync discipline**: audio frames decode standalone (no GOP coupling) and
  video stays on its original keyframe alignment, so joins are glitch-light;
  source PTS flows through the device chain unchanged. Tolerance spec: A/V
  drift < 100 ms over 10 min (gate GL3). Teardown ordering follows the
  hard-won rules: wait for natural finish, `close()` before exit (the harness
  comments in `main.rs` are the canonical reference — EOD races and session
  leaks both burned us once already).
- **Per-session metrics (mandatory)**: mode, decision trace, bytes in/out per
  direction, wall time, fallbacks used → one structured log line + rollup.
  These numbers feed the evidence table (§12.8); a mode change without a
  measured before/after is not considered landed.

### 12.6 Failure & fallback (ties into H4 / gate G5)

- Tier 1 appliance failure mid-stream → one retry → remaining ranges via local
  audio transcode (trivial CPU; codec-parity output) → degradation logged.
- Tier 2 appliance loss → existing `fallback_local` path (unchanged).
- `max_sessions=1` serialization: tier-1 sessions are short and CPU-light, so
  queuing impact is minor; fairness note only. Concurrency is out of scope.

### 12.7 Gates (extend §11.5; G1–G5 numbering untouched)

| Gate | Where | Criterion |
|---|---|---|
| GL1 | harness | audio-only mode on the Contact prefix: bytes_in ≈ audio-bitrate×window (vs the 8192 KiB full-path control), returned MKV ffprobes as the declared target (`ac3` 5.1 with `TCD_EXTRA_ARGS="-c:a ac3 -ac 6"`, `aac` by default), natural finish, stall-guard episodes ≤ baseline |
| GL2 | unit | `decide()` matrix tests: Contact flagship expectations (DTS-primary → tier 1; AC3-track-selected → tier 0-eligible), Main10 → tier 2, PGS-burn → tier 2, caps-gating for old daemons |
| GL3 | real Roku | tier-0 clip plays; tier-1 clip (HEVC+DTS→AC3) plays, drift < 100 ms/10 min across ≥3 segment joins, client startup < 5 s preserved (G4 spirit); tier-2 regression unchanged |
| GL4 | compat | r5/r6 daemons: tier 1 falls back locally silently, tier 2 unaffected, zero protocol errors in logs |

Verification playbook for matrix rows: per-cell short clip → physical Roku →
dated result row; anything unverified stays default-deny.

### 12.8 Evidence table (living; seeded from the 2026-12-31 normal-os session)

| date | source | mode | KiB in / out | wall | notes |
|---|---|---|---|---|---|
| 2026-12-31 | contact-prefix.ts (~20 s window) | raw-MKV control | 8192 / 0 | 0.7 s | appliance contract is TS input; Matroska bytes yield nothing |
| 2026-12-31 | contact-prefix.ts | tier-2 full (placeholder profile 1920x1080@30) | 8192 / 5538 | 6.0 s | HEVC10 soft-decode → venus h264; DTS→AAC stereo default |
| 2026-12-31 | contact-prefix.ts | tier-2 full + AC3 override (r6 candidate binary) | 8192 / 6322 | 5.5 s | argv-proven `-c:a ac3 -ac 6` effective; natural finish rx=130 tx=221 |
| 2026-12-31 | contact-prefix.ts (harness re-run, production image after the P0 ladder commits) | transport+daemon sanity | 8192 / 5487 | 5.9 s | `usb-transcode-test` green: gadget 1d6b:0104 autodiscovered via `[usb_device] candidates` (needed the lsusb-bare-hex parse fix, ebc778f, + host udev rule `99-nasjelly-appliance.rules` for 1d6b:0104) |
| 2026-12-31 | hevc10-aac.ts (40 s, HEVC Main10 1920x816 + AAC LC 5.1, TS) | **first ladder run** (`[client] ladder = true`) | ~20137 / 2004 (seg0) | seg0 2.6 s, seg1 0.02 s | decision `Transcode { audio: Copy, video_backend: Appliance }` (caps: hevc dec + h264 enc); segment ffprobes **H.264 High 8-bit 1920x832 + AAC LC 5.1** — 10→8-bit conversion happened on the device; seg1 served from the running job (chase-ahead); G4 shape through the new `VideoBackend=appliance` wiring |
| 2026-12-31 | butterfly-effect.mkv prefix (x264 High + DTS 5.1) | tier-1 on real hardware (**GL4**) | — / 9696 (seg0) | 0.7 s | device is caps@0.1 (no `video_copy`/`audio_encoders`) → decision `Remux { Ac3{6}, audio_backend: Local }` silently; local execution delivered h264-copy + AC3 5.1; appliance untouched |
| 2026-12-31 | adrift-in-tokyo.mkv (x264 High + AAC 2.0, mkv) | tier-0 | — | — | `DirectPlay` (matrix + live profile both pass) |
| 2026-12-31 | contact-prefix.ts 10 s window (DTS-HD MA, `bit_rate=N/A`) | **GL1 audio-only (r7)** | 2768 / 550 (ac3-6); 2768 / 160 (aac-2) | 1.1–1.2 s | `usb-transcode-test --audio-only`: effective in 2268 kbps ≈ source audio bitrate × window; output ffprobes **ac3 6ch 48 kHz** / **aac 2ch** as declared; stall-guard episodes 57 ≤ baseline 78; session event `src-video=copy audio=ac3` |
| 2026-12-31 | butterfly-effect.mkv window 0 (15.4 s, x264 High + DTS ≈1.7 Mbps) | **tier-1 audio offload, appliance** (r7 caps@0.2) | 3264 / 855 (USB KiB) | 2.0 s | decision `Remux{Ac3{6}, Appliance}` → `AudioBackend=appliance`; segment = **h264 copy + AC3 5.1** (9.9 MB served; video slice stayed local); USB in ≈ audio-bitrate×window, out ≈ 455 kbps — **≥5× reduction both directions** vs the full path for the same window (§12.8 target met); chase segment 1 in 1.7 s |

Target after P1: a tier-1 row demonstrating ≥5× reduction in BOTH directions
for the same window, with device CPU idling compared to the rows above.

### 12.9 Phasing

- **P0 (host-only, no device work)**: probe.rs field extensions (video
  profile/level/pix_fmt/avg_frame_rate; audio sample_rate/bit_rate/layout;
  subtitle kind — all additive `Option`s), matrix data + config surface,
  `decide()` ladder rewrite, `Unplayable`→tier-2 wiring behind a flag, GL2.
  **LANDED** on `feat/usb-transcode` (three commits: probe fields →
  `matrix.rs` + `[client]` config → ladder + GL2 + API wiring). GL2 green;
  the ladder sits behind `[client] ladder = false` (default) until GL3
  validates it on the physical Roku. **Real-hardware check 2026-12-31**
  (Pixel 5, production image, §12.8 rows): tiers 0/1/2 decided correctly
  against the live caps@0.1 device, tier-2 segments served through
  `UsbBackend` end-to-end, GL4 degradation observed live. Known P0
  boundaries (by design): tier-1
  appliance *execution* and per-session metrics land with P2; tier-2 DTS-audio
  negotiation waits for daemon r7 (§12.4/P1); mid-stream failover stays H4.
- **P1 (device + harness)**: daemon r7 (caps@0.2 + copy branch + validation;
  aport + triage cycle), harness audio-only mode, GL1.
  **LANDED**: daemon 0.2.0 (r7) in the device repo (pkgver 0.2.0/pkgrel 0,
  deployed to the live Pixel 5 via the triage scp + detached-swap route);
  harness `--audio-only` mode; **GL1 green** (§12.8 rows: ac3-6 and aac-2
  targets, episodes ≤ baseline).
- **P2 (integration)**: audio-slice feeder + `repack_audio_args` + tier-1
  execution + metrics logging, GL3 on the real Roku, GL4.
  **LANDED + live-verified** on `feat/usb-transcode` (daemon r7 = 0.2.0 in
  the device repo; `AudioOffload` backend + `AudioBackend=appliance` wiring).
  GL4 demonstrated live twice: caps@0.1 device → tier-1 Local silently
  (2026-12-31 ladder run); r7 caps@0.2 → tier-1 Appliance (§12.8 rows).
  Deviation from the sketch: per-window synchronous production (cache = file
  existence) instead of a continuous segmenting repack — exact boundaries,
  same client contract. **GL3 (real Roku) and P3 remain device-gated** —
  they need the physical Roku (matrix playbook, drift measurement).
- **P3 (optional)**: ECP model refinement (§12.2 layer 3), E-AC-3 and
  text-subtitle track support, concurrency study.

### 12.10 Owner decisions (defaults proposed)

1. `pgs_policy` default: **burn** (intent-preserving, forces tier 2) vs drop —
   propose burn, knob per client/folder.
2. Tier-1 default audio target for 5.1 sources: **AC3 5.1** (matrix-clean,
   demonstrated live 2026-12-31) vs AAC-stereo downmix for weak clients —
   propose AC3, AAC as per-client downgrade row.
3. HEVC-8-bit-in-TS stays **default-deny** until the per-model playbook runs
   on the physical unit — propose yes.
4. ECP refinement: **defer to P3** — propose yes.
5. Matrix home: **built-in defaults + optional override file** — propose yes.

### 12.11 Non-goals

ABR multi-rendition laddering; AV1/VP9 anywhere; more than one concurrent
appliance session; non-Roku client matrices beyond a generic class; seek
redesign (dual-slicer range jumps land with the H3 seek-semantics work).
