# Plan: libUSB Hardware Transcoding Appliance on Custom-FW Android

Status: planning only — no code yet.
Branch: `plan/libusb-android-transcoding`

## 1. Goal

Use an Android device running **custom firmware** (kernel + userspace fully under our
control) as a **USB-attached hardware transcoder appliance** for nasjelly.

- The host (server/NAS) runs nasjelly and talks to the device over USB using **libusb**
  from userspace — no kernel driver needed on the host.
- The Android device decodes/encodes via its hardware video pipeline (MediaCodec /
  vendor VPU) at wire speed and streams the result back over the same USB link.
- Because we own the kernel, we can expose a **custom USB gadget function** instead of
  being limited to standard classes (MTP, ADB, UVC, etc.).

Net effect: cheap/off-the-shelf (or custom) Android hardware becomes a hot-swappable
transcode accelerator with low latency and no network stack in the loop.

## 2. Why USB + custom kernel instead of the alternatives

| Option | Pros | Cons |
|---|---|---|
| Network (LAN/USB-Ethernet/RNDIS) | zero kernel work, existing stack | latency, TCP overhead, MTU issues, Wi-Fi jitter |
| ADB / existing classes | free | slow, chatty, not designed for bulk AV streams |
| Standard gadget class (UVC/MTP/NCM) | no kernel work | class semantics fight us; no bidirectional raw bulk w/ flow control |
| **Custom gadget + libusb on host** | full control of protocol, zero-copy-ish, low latency, host needs no driver | requires custom FW kernel work |

The decisive point: with a custom kernel we can register a **raw bulk gadget function**
(gadget dev "nasjelly-tc") that is simply a bidirectional byte pipe with our own framing,
while the host side stays pure libusb (portable across Linux/macOS/Windows).

## 3. Architecture overview

```
+--------------------- host ----------------------+     USB      +--------- Android (custom FW) --------+
| nasjelly (Rust)                                  |             |                                       |
|  probe -> decide transcode needed                |             |  kernel: custom UDC gadget function  |
|  session mgr -> libusb transfer loop             |<===========>|    (raw bulk IN + bulk OUT epairs)  |
|    - send encode jobs + source chunks            |  bulk pipe  |  kernel<->userspace bridge:          |
|    - receive transcoded segments                |             |    configfs/functionfs or custom     |
|  repackage (HLS/fMP4/DASH) -> clients            |             |    misc chardev / netlink           |
+--------------------------------------------------+             |  userspace daemon (NDK/native):     |
                                                                 |    parser -> MediaCodec dec         |
                                                                 |    -> filter/scale -> MediaCodec enc|
                                                                 |    -> mux -> ring buffer -> UDC     |
                                                                 +--------------------------------------+
```

Two planes over one physical link:

- **Control plane** (bulk OUT or dedicated interrupt/bulk endpoint): job control —
  open/close session, codec params, seeks, flush, keepalive.
- **Data plane** (bulk IN/OUT): source bytes in, transcoded bytes out. Framed with
  sequence numbers for recovery/backpressure.

## 4. Transport protocol options

### 4.1 Existing protocols (fallback / baseline)

- **libusb over a raw bulk gadget function** via Linux `functionfs` (legacy) or
  `configfs` (modern). This is *not* a "standard protocol" per se — it's the generic
  escape hatch: gadget exposes vendor-specific bulk endpoints, host opens with libusb
  and claims interface 0. **This is our recommended baseline.**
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
- **DMA-buf sharing** between gadget driver and MediaCodec on Android (zero-copy
  inside the device) — needs custom kernel media plumbing, phase 3+.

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

## 6. Android device side design (custom FW)

### 6.1 Kernel

- Custom gadget function driver (or configfs composite):
  - bulk OUT + bulk IN endpoints (+ optional interrupt EP for stats),
  - expose as `/dev/nasjelly-tc` char device or ffs-style ep0 pairs,
  - ioctls/poll for read/write, zero-copy splice() support if cheap.
- UDC: needs a SoC with device-mode USB (many phones only have host-mode OTG —
  **hardware feasibility gate**, see risks).
- Power/thermal: custom FW can lock CPU/GPU/VPU governor profiles and disable suspend
  while a session is active ( wakelock via kernel or standard `PowerManager`).

### 6.2 Userspace daemon

- Native daemon (C/C++/Rust, NDK) talking to the char device + `AMediaCodec`/NDK
  `MediaCodec` C API (avoid Java overhead):
  - job parser → configure decoder (input codec sniffed from host or declared by
    job) → optional scale/deinterlace → encoder → fragmented MP4 muxer → writeback.
  - Ring buffers with credit-based flow control matching host protocol.
- Capability reporting: daemon advertises supported decode/encode profiles, max
  resolution/fps/bitrate, concurrent session count; host caches and respects it.
- Watchdog: kill stuck sessions, report events to host over STAT frames.

## 7. Expected performance envelope

| Link | Theoretical | Practical (bulk) | Note |
|---|---|---|---|
| USB 2.0 HS | 480 Mbps | ~35 MB/s | enough for 1–2× 1080p transcodes |
| USB 3.0 SS | 5 Gbps | ~350–400 MB/s | 4K HDR headroom |

- Latency budget target: < 30 ms device-side pipeline (decode→encode) excluding
  codec internal latency; USB adds < 1 ms per bulk transfer.
- Throughput of the *pipe* is rarely the bottleneck; encoder throughput on the SoC is.
  Plan measures both separately (loopback mode: pipe without transcoding).

## 8. Milestones

1. **M0 – Feasibility spike (kernel)**: bring up a minimal configfs composite gadget
   with two raw bulk endpoints on the target device; verify with a host-side libusb
   loopback benchmark (pyusb/rusb). *Gate: sustained > 30 MB/s on USB2 / > 200 MB/s
   on USB3.*
2. **M1 – Protocol + daemon skeleton**: framing library (shared C/Rust), daemon that
   echoes DATA_IN → DATA_OUT with flow control. Host-side `usb_dev.rs` loopback mode
   in nasjelly.
3. **M2 – Real transcode path**: daemon wired to MediaCodec; H.264 1080p → H.264
   (and HEVC where supported); nasjelly plays back through the appliance end-to-end.
4. **M3 – Productization**: capability negotiation, multi-session, hotplug/failover,
   thermal-aware scheduling, custom FW image build instructions.
5. **M4 – Zero-copy/latency tuning**: dma-buf sharing, splice, optional iso preview.

## 9. Risks & open questions

- **Device-mode USB hardware**: many consumer phones lack it; we may need a specific
  SoC/board (e.g. dev boards, older flagships with USB3 + periphery mode). Decide
  target hardware before M0.
- **Custom FW distribution**: which devices/bootloaders allow our kernel? Unlocking +
  verified-boot implications per device family.
- **Vendor MediaCodec quirks**: some SoCs limit concurrent sessions or 10-bit paths;
  capability negotiation must be empirical, not spec-driven.
- **libusb async on the host**: sync library needs careful threading; consider io_uring
  bulk (Linux has `USBDEVFS_BULK`) as an optimization later — but that breaks the
  "no host driver" portability story, so keep libusb as the contract.
- **Security**: the USB endpoint is an attack surface on the host; validate frames
  defensively (bounds-check len, reject oversized, fuzz the parser).
- **Power**: sustained encode will drain/brown out bus-powered setups; plan for
  externally powered hubs or devices with charge passthrough.

## 10. Deliverables of this plan phase

- [x] This document
- [ ] Target hardware shortlist + USB3 device-mode confirmation
- [ ] M0 benchmark results (fill into §7 once measured)