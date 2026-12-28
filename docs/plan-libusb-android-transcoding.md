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
- [ ] Target pmOS device shortlist + peripheral-mode UDC confirmation (check pmOS
      device wiki for `dwc3`/`musb` peripheral support)
- [ ] M0 benchmark results (fill into §7 once measured)