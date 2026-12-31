//! USB hardware-transcode appliance transport (spec §5, step H1).
//!
//! Talks to the postmarketOS gadget (raw bulk OUT + bulk IN endpoint pair, VID/PID
//! per §11/D1 — default `0x1234:0x0001`) with libusb via [`rusb`], using the wire
//! format from [`nasjelly_tc_proto`] (shared with the device daemon).
//!
//! libusb is synchronous, so per §5 all device I/O runs on two dedicated threads
//! (a blocking writer on the OUT endpoint, a blocking reader on the IN endpoint)
//! bridged to the async world with channels:
//!
//! ```text
//! Session::write ──std mpsc (framed batches, ≤write_slice per bulk write — R8 slice discipline)──▶ writer thread ──▶ bulk OUT
//! bulk IN ──▶ reader thread (proto::FrameDecoder, defensive) ──tokio unbounded──▶ pump task ──▶ session streams / credit ledger
//! ```
//!
//! Hotplug uses rusb's context hotplug callbacks (§5): a monitor thread owns a
//! [`rusb::Context`], registers a VID/PID-filtered callback with enumeration, and
//! pumps `handle_events`; callbacks only forward lightweight identity events (per
//! libusb threading rules, no blocking descriptor/transfer work inside callbacks).
//!
//! Everything device-touching sits behind the [`WritePipe`]/[`ReadPipe`] traits plus
//! a factory closure, so the framing/thread-bridge/session logic is unit-tested
//! against an in-process loopback fake with **no hardware present** (see `mod tests`).
//! When the appliance is absent, [`connect_targets`] returns
//! [`TransportError::DeviceNotFound`] instead of panicking; with the `usb` feature
//! disabled the backend reports "not present" (the static musl QNAP release builds
//! without libusb).
//!
//! Step H3a additions on top of the H1 skeleton:
//! - control-plane commands `open`/`close`/`caps`/`ping` and the capability cache
//!   ([`crate::usb_ctrl`]); CTRL_RESP and EVENT travel on separate routing lanes,
//! - profile clamping + session-count enforcement at [`Appliance::open_source`],
//! - the SEEK send-path ([`Session::seek`]) for daemons advertising `features.seek`,
//!   with the reopen-based strategy (used while `seek = false`) living in
//!   `usb_backend`,
//! - ZLP-stall hardening: read timeouts and empty reads are *keep-polling* signals,
//!   never fatal; only a sustained silence past `TransferParams::stall_deadline`
//!   trips the watchdog, and bulk-OUT timeouts retry before declaring the link lost,
//! - multi-target discovery: a configurable VID/PID *list* with optional vendor
//!   interface-class (0xFF) matching, first config match wins and the rest are
//!   logged (the composite gadget keeps device-default IDs until D1 pins them).

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_core::Stream;
use nasjelly_tc_proto::flow::{CreditLedger, StatPayload};
use nasjelly_tc_proto::frame::{FrameType, MAX_PAYLOAD};
use nasjelly_tc_proto::{Encoder, FrameDecoder};
use serde::{Deserialize, Serialize};

use crate::usb_ctrl::{CapsReport, CtrlAck, SessionEvent};

/// Default gadget VID from spec §11/D1 (final values fixed at D1 bring-up; config
/// `[usb_device] vid/pid` overrides — wired in step H3).
pub const DEFAULT_VID: u16 = 0x1234;
/// Default gadget PID from spec §11/D1.
pub const DEFAULT_PID: u16 = 0x0001;

/// Largest number of framed bytes coalesced into a single bulk OUT write (§4.2:
/// "multiple frames per URB"). Bigger batches amortise the per-transfer overhead.
pub const URB_BATCH_MAX: usize = 256 * 1024;
/// Reader buffer: comfortably above one maximum-size frame (HEADER_LEN + MAX_PAYLOAD).
const READ_BUF: usize = 128 * 1024;
/// Bulk-OUT attempts per batch before the link is declared lost. A timeout means
/// the endpoint stalled; retrying covers transient glitches, while a real
/// disconnect surfaces as an I/O error on the first attempt anyway. Caveat: after
/// a partial delivery the retried batch can duplicate DATA_IN bytes — acceptable
/// because a stalled OUT with credited-free ring already implies a compromised
/// stream, and H4 failover replaces the session regardless.
const WRITE_MAX_ATTEMPTS: u32 = 3;

/// Tunables. Defaults are conservative starting points refined in H3/H4.
#[derive(Debug, Clone)]
pub struct TransferParams {
    /// Max wait for the CTRL_RESP answering `open_source` (also caps/ping waits).
    pub open_timeout: Duration,
    /// Poll interval while waiting for credit advertised by STAT frames.
    pub credit_poll: Duration,
    /// Max wait for credit before giving up. H4 maps this onto the fallback policy
    /// (`fallback_local`) rather than a hard process-level error.
    pub credit_deadline: Duration,
    /// Per-read polling slice for the reader thread (also the shutdown granularity).
    pub read_poll: Duration,
    /// Reader watchdog: after the first bytes arrived, this much total silence
    /// (no successful read at all) declares the appliance lost. Far above the
    /// daemon's ~15 ms STAT tick, so a live daemon can never trip it; ZLP-style
    /// short reads and timeouts below the deadline are keep-polling, not fatal.
    pub stall_deadline: Duration,
    /// Per-URB DATA_IN slice discipline (campaign R8, dev-pass 2026-12-31):
    /// the daemon reads bulk-OUT in ≤4 KiB slices because the UDC posts
    /// endpoint requests in ~4 KiB-class chunks (nasjelly-tcd RXBUF_SZ); the
    /// host mirrors that on the send side — DATA_IN frames chunk at
    /// `min(write_slice, MAX_PAYLOAD)` and each flush ships at most
    /// `write_slice` bytes (capped at URB_BATCH_MAX). 64 KiB frames coalesced
    /// into 256 KiB URBs amortise better but burst the host xHCI with -121
    /// (EOVERFLOW) under mixed load (TS-119 campaign 2026-12-31 ~13:15
    /// window); the 4 KiB default is the proven daemon-side value. Setting
    /// write_slice ≥ URB_BATCH_MAX restores full §4.2 coalescing.
    pub write_slice: usize,
}

impl Default for TransferParams {
    fn default() -> Self {
        TransferParams {
            open_timeout: Duration::from_secs(3),
            credit_poll: Duration::from_millis(5),
            credit_deadline: Duration::from_secs(10),
            read_poll: Duration::from_millis(100),
            stall_deadline: Duration::from_secs(30),
            write_slice: 4 * 1024,
        }
    }
}

/// One VID:PID discovery target (config `[usb_device] vid/pid` plus `candidates`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Target {
    pub vid: u16,
    pub pid: u16,
}

impl Target {
    /// Canonical `0xVVVV:0xPPPP` rendering for logs.
    pub fn spec(&self) -> String {
        format!("{:#06x}:{:#06x}", self.vid, self.pid)
    }
}

/// Parse one `"VID:PID"` candidate: hex with optional `0x` prefix, or decimal.
/// Bare hex as printed by `lsusb` (`1d6b:0104`) is honoured too: when either
/// component carries hex-only letters (a-f/A-F) the whole spec parses as hex;
/// all-digit specs stay decimal (`4660:1`), per the established convention.
/// Returns `None` (caller logs and skips) on anything malformed.
pub fn parse_target(spec: &str) -> Option<Target> {
    fn bare(s: &str) -> &str {
        let t = s.trim();
        match t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
            Some(h) => h,
            None => t,
        }
    }
    fn prefixed(s: &str) -> bool {
        let t = s.trim();
        t.starts_with("0x") || t.starts_with("0X")
    }
    fn hex_letters(s: &str) -> bool {
        bare(s)
            .chars()
            .any(|c| c.is_ascii_hexdigit() && !c.is_ascii_digit())
    }
    let (v, p) = spec.split_once(':')?;
    // 0x prefix ⇒ hex; otherwise lsusb-style bare hex (any a-f letter in
    // either component ⇒ hex); all-digit unprefixed stays decimal.
    let hex = prefixed(v) || prefixed(p) || hex_letters(v) || hex_letters(p);
    let parse = |s: &str| {
        let s = bare(s);
        if hex {
            u16::from_str_radix(s, 16).ok()
        } else {
            s.parse::<u16>().ok()
        }
    };
    Some(Target {
        vid: parse(v)?,
        pid: parse(p)?,
    })
}

/// Ordered discovery list: the primary `vid`/`pid` first, then every parseable
/// candidate, de-duplicated. Malformed candidate strings are logged and skipped —
/// a typo in the config must not break discovery of the real appliance.
pub fn target_list(primary: Target, candidates: &[String]) -> Vec<Target> {
    let mut list = vec![primary];
    for c in candidates {
        match parse_target(c) {
            Some(t) if !list.contains(&t) => list.push(t),
            Some(_) => {} // duplicate: already listed
            None => eprintln!(
                "warning: ignoring malformed [usb_device] candidate {c:?} (want \"VID:PID\")"
            ),
        }
    }
    list
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// No device with the given VID/PID is attached (graceful, expected pre-plug-in).
    DeviceNotFound { vid: u16, pid: u16 },
    /// libusb or channel failure; message carried for logs.
    Io(String),
    /// Peer said no (CTRL_RESP error), or framing/protocol violation.
    Protocol(String),
    /// The appliance disappeared mid-session (H4 turns this into failover).
    Disconnected,
    /// A bounded wait elapsed (credit starvation, missing CTRL_RESP, …).
    Timeout,
}

impl std::fmt::Display for TransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TransportError::DeviceNotFound { vid, pid } => {
                write!(
                    f,
                    "no USB appliance with VID {vid:#06x} / PID {pid:#06x} attached"
                )
            }
            TransportError::Io(m) => write!(f, "USB I/O error: {m}"),
            TransportError::Protocol(m) => write!(f, "protocol error: {m}"),
            TransportError::Disconnected => write!(f, "appliance disconnected"),
            TransportError::Timeout => write!(f, "timed out waiting for the appliance"),
        }
    }
}

impl std::error::Error for TransportError {}

fn io_err<E: std::fmt::Display>(e: E) -> TransportError {
    TransportError::Io(e.to_string())
}

/// Mutex helper that survives a poisoned lock instead of panicking (§9 discipline:
/// transport code must not take the process down).
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Codec parameters for `open_source`. Serialised as the CTRL_REQ `profile` object;
/// the exact control-plane schema is finalised in H3 — these fields cover the §11.7
/// Contact-movie case (HEVC Main10 source → H.264/AAC appliance transcode).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodecProfile {
    /// Jellyfin-style lowercase video codec id, e.g. `"h264"`, `"hevc"`.
    pub video: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_bitrate_kbps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<u32>,
}

/// `open` request payload. The provisional shape is kept frozen (H3a decision:
/// additive-only changes); the daemon tolerates unknown fields but none missing.
/// Serialised as the CTRL_REQ payload; see [`crate::usb_ctrl`] for the full
/// command table (`close`/`caps`/`ping` are built inline where they are sent).
#[derive(Serialize)]
pub struct OpenReq<'a> {
    cmd: &'static str,
    path: &'a str,
    profile: &'a CodecProfile,
}

impl<'a> OpenReq<'a> {
    pub fn new(path: &'a str, profile: &'a CodecProfile) -> OpenReq<'a> {
        OpenReq {
            cmd: "open",
            path,
            profile,
        }
    }
}

/// What the reader thread forwards to the pump task after defensive decoding.
enum InEvent {
    /// DATA_OUT payload (zero-copy: the payload is already a `Bytes`).
    Data(Bytes),
    /// CTRL_RESP payload routed to every waiting control lane.
    Resp(Vec<u8>),
    /// EVENT payload: caps ingestion happens in the pump, then routing.
    Event(Vec<u8>),
    /// Device signalled end of output; the data stream will close.
    Eod,
    /// Endpoint/handle failure: sessions are dead until reconnect (H4).
    Lost,
}

/// Routed to the session's control receiver. Split lanes (H3a): CTRL_RESPs answer
/// requests; EVENTs carry capabilities/session-state pushes.
#[derive(Debug)]
enum SinkMsg {
    Resp(Vec<u8>),
    Event(Vec<u8>),
}

/// Sinks of the (v1: single) active session. §4.3 may multiplex several; the v1
/// appliance keeps one data sink plus a list of control subscribers (the active
/// session plus transient waiters such as `refresh_caps`/`ping`).
#[derive(Debug)]
struct Sinks {
    data: Option<tokio::sync::mpsc::UnboundedSender<Bytes>>,
    ctrl: Vec<tokio::sync::mpsc::UnboundedSender<SinkMsg>>,
}

#[derive(Debug)]
struct Shared {
    shutdown: AtomicBool,
    lost: AtomicBool,
}

/// Snapshot of everything the upper layers need to know about device trust
/// state (step H4 surfaces this in logs, `/system/info/public` and the test CLI).
#[derive(Debug, Clone, Default)]
pub struct DeviceStatus {
    /// False once the link has been reported lost (reader/writer teardown).
    pub connected: bool,
    /// Cached capability report, if fetched or pushed at least once.
    pub caps: Option<Arc<CapsReport>>,
    /// Set when a caps fetch failed or a defence tripped; cleared on recovery.
    pub degraded: Option<String>,
}

impl DeviceStatus {
    /// One-line rendering for logs/status surfaces.
    pub fn summary(&self) -> String {
        match (&self.caps, &self.degraded) {
            (Some(c), None) => format!("healthy, {}", c.summary()),
            (Some(c), Some(r)) => format!("DEGRADED ({r}), last known {}", c.summary()),
            (None, Some(r)) => format!("DEGRADED ({r}), no capability report"),
            (None, None) => "no capability report yet".to_string(),
        }
    }
}

/// Write half of the gadget pipe (bulk OUT). Implemented by libusb endpoints in
/// production and by an in-process fake in tests.
pub trait WritePipe: Send {
    /// Blocking write of `data` to the device. Must deliver every byte or error.
    fn write_bulk(&mut self, data: &[u8]) -> Result<(), TransportError>;
}

/// Read half of the gadget pipe (bulk IN).
pub trait ReadPipe: Send {
    /// Blocking read of up to `buf.len()` bytes from the device.
    /// [`TransportError::Timeout`] means "nothing within the deadline" (keep polling);
    /// any other error means the pipe is broken.
    fn read_bulk(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError>;
}

/// Connected appliance: owns the transfer threads' ends of the channels and hands
/// out [`Session`]s. Must outlive every session opened from it.
#[derive(Debug)]
pub struct Appliance {
    out_tx: mpsc::Sender<Vec<u8>>,
    enc: Arc<Mutex<Encoder>>,
    credit: Arc<Mutex<CreditLedger>>,
    sinks: Arc<Mutex<Sinks>>,
    shared: Arc<Shared>,
    params: TransferParams,
    /// Cached capability report (`caps@0.1`), fetched via CTRL or ingested from
    /// the startup EVENT. `None` until a fetch/push succeeds (degraded marking
    /// then applies, see [`Appliance::refresh_caps`]).
    caps: Arc<Mutex<Option<Arc<CapsReport>>>>,
    degraded: Arc<Mutex<Option<String>>>,
    /// Active sessions vs the enforced ceiling (min of config and caps limits;
    /// v1 daemons advertise 1). Opened sessions increment, Session drop/finish
    /// decrement.
    sessions: Arc<AtomicUsize>,
    max_sessions: AtomicUsize,
}

impl Appliance {
    /// Production-shaped entry point: the caller supplies a factory that opens and
    /// claims the device and returns the two pipe halves. The factory runs on a
    /// blocking thread because libusb work is synchronous (§5, §9 "libusb async").
    pub async fn connect_with(
        opener: impl FnOnce() -> Result<(Box<dyn WritePipe>, Box<dyn ReadPipe>), TransportError>
        + Send
        + 'static,
        params: TransferParams,
    ) -> Result<Appliance, TransportError> {
        let (w, r) = tokio::task::spawn_blocking(opener)
            .await
            .map_err(|e| TransportError::Io(format!("transfer setup panicked: {e}")))??;
        Ok(Self::connect_with_io(w, r, params))
    }

    /// Wire the transfer threads and pump around already-open pipe halves.
    /// Must be called from within a tokio runtime context (spawns the pump task).
    pub fn connect_with_io(
        write: Box<dyn WritePipe>,
        read: Box<dyn ReadPipe>,
        params: TransferParams,
    ) -> Appliance {
        let shared = Arc::new(Shared {
            shutdown: AtomicBool::new(false),
            lost: AtomicBool::new(false),
        });
        let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
        let (ev_tx, ev_rx) = tokio::sync::mpsc::unbounded_channel::<InEvent>();
        let credit = Arc::new(Mutex::new(CreditLedger::new()));
        let sinks = Arc::new(Mutex::new(Sinks {
            data: None,
            ctrl: Vec::new(),
        }));

        spawn_writer_thread(write, out_rx, Arc::clone(&shared), ev_tx.clone());
        spawn_reader_thread(
            read,
            params.clone(),
            Arc::clone(&shared),
            ev_tx.clone(),
            Arc::clone(&credit),
        );
        let caps = Arc::new(Mutex::new(None));
        let degraded = Arc::new(Mutex::new(None));
        tokio::spawn(pump(
            ev_rx,
            Arc::clone(&sinks),
            Arc::clone(&shared),
            Arc::clone(&caps),
            Arc::clone(&degraded),
        ));

        Appliance {
            out_tx,
            enc: Arc::new(Mutex::new(Encoder::new())),
            credit,
            sinks,
            shared,
            params,
            caps,
            degraded,
            sessions: Arc::new(AtomicUsize::new(0)),
            // Conservative until the registry refines it with min(config, caps).
            max_sessions: AtomicUsize::new(1),
        }
    }

    /// Open a source on the appliance: clamps the profile against the cached
    /// capability report (when present), enforces the session ceiling, sends the
    /// CTRL_REQ `open` and waits for the verdict. Events arriving meanwhile do not
    /// end the wait (they are routed to control subscribers and caps-ingested by
    /// the pump). Errors: [`TransportError::Disconnected`] if the link is gone or
    /// dies while waiting, [`TransportError::Timeout`] past `open_timeout`,
    /// [`TransportError::Protocol`] when the device refuses (incl. `busy`).
    pub async fn open_source(
        &self,
        path: &str,
        profile: &CodecProfile,
    ) -> Result<Session, TransportError> {
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        // Session-ceiling enforcement (§4.3 / caps limits.max_sessions): refuse
        // locally rather than letting the daemon answer "busy".
        if self.sessions.load(Ordering::Acquire) >= self.max_sessions.load(Ordering::Acquire) {
            return Err(TransportError::Protocol(
                "appliance busy: session ceiling reached (max_sessions)".into(),
            ));
        }
        // H3a caps consumption: clamp what *we* request; never send more than the
        // device advertised it can handle (refusals of the source itself happen
        // earlier, in usb_ctrl::negotiate).
        let mut profile = profile.clone();
        if let Some(caps) = self.caps_snapshot() {
            let mut notes = Vec::new();
            caps.clamp(&mut profile, &mut notes);
            for n in notes {
                eprintln!("warning: usb appliance clamped profile: {n}");
            }
        }

        let (data_tx, data_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        let mut ctrl_rx = self.add_ctrl_sink();
        // Drain anything already queued on the fresh lane (stale RESPs from a
        // predecessor session; v1 has no response correlation ids, so quiescing
        // before sending is what keeps this open's ack unambiguous).
        while ctrl_rx.try_recv().is_ok() {}
        {
            let mut s = lock(&self.sinks);
            s.data = Some(data_tx);
        }
        let req = serde_json::to_vec(&OpenReq::new(path, &profile))
            .map_err(|e| TransportError::Protocol(format!("cannot serialise open request: {e}")))?;
        if let Err(e) = self.send_ctrl_req(&req) {
            self.abort_open();
            return Err(e);
        }

        // Wait for the verdict; interleaved EVENTs don't end the wait.
        let deadline = tokio::time::Instant::now() + self.params.open_timeout;
        let ack = loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                self.abort_open();
                return Err(TransportError::Timeout);
            }
            match tokio::time::timeout(left, ctrl_rx.recv()).await {
                Ok(Some(SinkMsg::Resp(bytes))) => break bytes,
                Ok(Some(SinkMsg::Event(_))) => continue, // pump already ingested caps/events
                Ok(None) => {
                    self.abort_open();
                    return Err(TransportError::Disconnected);
                }
                Err(_) => {
                    self.abort_open();
                    return Err(TransportError::Timeout);
                }
            }
        };
        let ack: CtrlAck = serde_json::from_slice(&ack).map_err(|e| {
            self.abort_open();
            TransportError::Protocol(format!("malformed CTRL_RESP: {e}"))
        })?;
        if !ack.ok {
            self.abort_open();
            return Err(TransportError::Protocol(
                ack.error.unwrap_or_else(|| "device refused open".into()),
            ));
        }
        self.sessions.fetch_add(1, Ordering::AcqRel);
        Ok(Session {
            out_tx: self.out_tx.clone(),
            enc: Arc::clone(&self.enc),
            credit: Arc::clone(&self.credit),
            params: self.params.clone(),
            shared: Arc::clone(&self.shared),
            sessions: Arc::clone(&self.sessions),
            data_rx: Some(data_rx),
            ctrl_rx,
            pending: Vec::new(),
            finished: false,
            torn_down: false,
        })
    }

    /// Pull the capability report with `{"cmd":"caps"}` and cache it (H3a rule 1).
    /// On success the cache is replaced, any degraded marking is cleared and a
    /// one-line summary is logged. On failure the device is marked DEGRADED (the
    /// reason surfaces via [`Appliance::status`]) and the error is returned —
    /// callers may still open sessions unclamped, with refusals caught by failover.
    pub async fn refresh_caps(&self) -> Result<Arc<CapsReport>, TransportError> {
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        let rx = self.add_ctrl_sink();
        let req = serde_json::to_vec(&serde_json::json!({ "cmd": "caps" }))
            .map_err(|e| TransportError::Protocol(format!("cannot serialise caps request: {e}")))?;
        let waited = self.await_ctrl_resp(rx, &req).await;
        match waited {
            Ok(bytes) => {
                let ack: CtrlAck = serde_json::from_slice(&bytes).unwrap_or_default();
                if !ack.ok {
                    let reason = format!(
                        "caps request refused: {}",
                        ack.error.unwrap_or_else(|| "no error given".into())
                    );
                    self.mark_degraded(reason.clone());
                    return Err(TransportError::Protocol(reason));
                }
                match CapsReport::extract(&bytes) {
                    Ok(report) => {
                        let report = Arc::new(report);
                        *lock(&self.caps) = Some(Arc::clone(&report));
                        self.set_max_sessions_from_caps();
                        *lock(&self.degraded) = None;
                        eprintln!("usb appliance capabilities: {}", report.summary());
                        Ok(report)
                    }
                    Err(e) => {
                        let reason = format!("unreadable capability report: {e}");
                        self.mark_degraded(reason.clone());
                        Err(TransportError::Protocol(reason))
                    }
                }
            }
            Err(e) => {
                let reason = format!("caps fetch failed: {e}");
                self.mark_degraded(reason.clone());
                Err(TransportError::Protocol(reason))
            }
        }
    }

    /// Liveness probe (`{"cmd":"ping"}`): used by the reconnect supervisor (H4)
    /// and the test harness before/after sessions.
    pub async fn ping(&self) -> Result<(), TransportError> {
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        let rx = self.add_ctrl_sink();
        let req = serde_json::to_vec(&serde_json::json!({ "cmd": "ping" })).unwrap();
        self.await_ctrl_resp(rx, &req).await?;
        Ok(())
    }

    /// Current trust-state snapshot for logs / status surfaces / the test CLI.
    pub fn status(&self) -> DeviceStatus {
        DeviceStatus {
            connected: !self.shared.lost.load(Ordering::Acquire),
            caps: self.caps_snapshot(),
            degraded: lock(&self.degraded).clone(),
        }
    }

    /// Mark the device degraded with `reason` (caps failures, defence trips,
    /// watchdog fires). One log line per transition; cleared by a successful caps
    /// refresh or event ingestion. Surfaced by [`Appliance::status`] and by H4.
    pub fn mark_degraded(&self, reason: String) {
        let mut d = lock(&self.degraded);
        if d.as_ref() != Some(&reason) {
            eprintln!("warning: usb appliance DEGRADED: {reason}");
        }
        *d = Some(reason);
    }

    /// Clear a degraded marking (recovery path).
    pub fn clear_degraded(&self) {
        *lock(&self.degraded) = None;
    }

    /// Snapshot of the credit ledger (free input bytes currently credited).
    pub fn credit_available(&self) -> u64 {
        lock(&self.credit).available()
    }

    /// Credit-ledger counters `(stats applied, reserve attempts, reserves denied)`
    /// — reported by the G4 test harness.
    pub fn credit_counters(&self) -> (u64, u64, u64) {
        lock(&self.credit).counters()
    }

    /// True once the appliance link has been reported lost (H4 failover trigger).
    pub fn is_disconnected(&self) -> bool {
        self.shared.lost.load(Ordering::Acquire)
    }

    /// Cached capability report, if any.
    pub fn caps_snapshot(&self) -> Option<Arc<CapsReport>> {
        lock(&self.caps).clone()
    }

    /// Set the enforced session ceiling (registry: min of config `max_sessions`
    /// and `caps.limits.max_sessions`).
    pub fn set_max_sessions(&self, n: usize) {
        self.max_sessions.store(n.max(1), Ordering::Release);
    }

    fn set_max_sessions_from_caps(&self) {
        if let Some(caps) = self.caps_snapshot() {
            self.set_max_sessions(caps.limits.max_sessions);
        }
    }

    /// Subscribe a transient control lane (returns its receiver). Every CTRL_RESP
    /// and EVENT is delivered to all current subscribers; v1 control volume is tiny.
    /// Lanes prune themselves once their receiver drops (see `pump`).
    fn add_ctrl_sink(&self) -> tokio::sync::mpsc::UnboundedReceiver<SinkMsg> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<SinkMsg>();
        lock(&self.sinks).ctrl.push(tx);
        rx
    }

    /// Encode + queue a CTRL_REQ payload on the host→device lane.
    fn send_ctrl_req(&self, payload: &[u8]) -> Result<(), TransportError> {
        let frame = {
            let mut enc = lock(&self.enc);
            enc.push(FrameType::CtrlReq, payload)
                .map_err(|e| TransportError::Protocol(format!("cannot encode CTRL_REQ: {e}")))?
        };
        self.out_tx
            .send(frame)
            .map_err(|_| TransportError::Disconnected)
    }

    /// Send a CTRL_REQ and collect exactly one CTRL_RESP (skipping EVENTs) within
    /// `open_timeout`; transient lanes die with their receiver (pump prunes them).
    async fn await_ctrl_resp(
        &self,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<SinkMsg>,
        req: &[u8],
    ) -> Result<Vec<u8>, TransportError> {
        while rx.try_recv().is_ok() {} // stale-RESP drain, see open_source
        self.send_ctrl_req(req)?;
        let deadline = tokio::time::Instant::now() + self.params.open_timeout;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Err(TransportError::Timeout);
            }
            match tokio::time::timeout(left, rx.recv()).await {
                Ok(Some(SinkMsg::Resp(bytes))) => return Ok(bytes),
                Ok(Some(SinkMsg::Event(_))) => continue,
                Ok(None) => return Err(TransportError::Disconnected),
                Err(_) => return Err(TransportError::Timeout),
            }
        }
    }

    /// Roll back a failed/partial `open_source`: close the data sink and detach
    /// the session lane. (Transient caps/ping lanes are unaffected.)
    fn abort_open(&self) {
        let mut s = lock(&self.sinks);
        s.data = None;
    }
}

impl Drop for Appliance {
    fn drop(&mut self) {
        // Stop the threads at the next opportunity. Sessions holding out_tx clones
        // keep the channel alive until they drop; the shutdown flag makes the writer
        // exit regardless. Skeleton semantics: the Appliance must outlive its sessions.
        self.shared.shutdown.store(true, Ordering::Release);
    }
}

/// The streaming half of a session: transcoded bytes as they arrive. Implements
/// [`Stream`] so the HLS/fMP4 machinery can consume it exactly like local transcodes
/// (§5 "backpressure"). Ends when the device sends EOD or the link is lost.
#[derive(Debug)]
pub struct OutputStream(Option<tokio::sync::mpsc::UnboundedReceiver<Bytes>>);

impl Stream for OutputStream {
    type Item = Bytes;
    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        match self.0.as_mut() {
            Some(rx) => rx.poll_recv(cx),
            None => std::task::Poll::Ready(None),
        }
    }
}

impl OutputStream {
    /// Await the next chunk; `None` once the device finished or the link died.
    pub async fn recv(&mut self) -> Option<Bytes> {
        match self.0.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }
}

/// One open transcode job on the appliance. `write` feeds source bytes (chunked to
/// ≤64 KiB DATA_IN frames, credit-gated so the device input queue can never be
/// overrun — §4.2); `output_stream` yields the transcoded bytes; `finish` signals
/// end of data; `close` tears the job down explicitly (reopen-based seek and H4
/// failover use it); `seek` is the v1 SEND-path for daemons advertising
/// `features.seek = true` (fire-and-forget SEEK frame — while `seek = false`, as
/// today, callers use the reopen strategy in `usb_backend` instead).
#[derive(Debug)]
pub struct Session {
    out_tx: mpsc::Sender<Vec<u8>>,
    enc: Arc<Mutex<Encoder>>,
    credit: Arc<Mutex<CreditLedger>>,
    params: TransferParams,
    shared: Arc<Shared>,
    sessions: Arc<AtomicUsize>,
    data_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Bytes>>,
    /// Session control lane: EVENTs (caps pushes, session state) arrive here.
    ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<SinkMsg>,
    /// Framed bytes awaiting the next bulk write (multiple frames per URB).
    pending: Vec<u8>,
    finished: bool,
    /// True once a teardown (close exchange or drop-path frames) was issued;
    /// makes `close` idempotent and the Drop cleanup a no-op.
    torn_down: bool,
}

impl Session {
    /// Feed source bytes. Splits into ≤`write_slice` DATA_IN frames (R8:
    /// one slice per URB), reserving credit *before* queueing each frame;
    /// waits (bounded by `credit_deadline`) while the device ring is full.
    /// Errors: [`TransportError::Disconnected`] if the link died,
    /// [`TransportError::Timeout`] on credit starvation (H4 maps this onto
    /// the `fallback_local` policy), [`TransportError::Protocol`] after
    /// `finish`.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<(), TransportError> {
        if self.finished {
            return Err(TransportError::Protocol("session already finished".into()));
        }
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        // R8 slice discipline: frames chunk at min(write_slice, MAX_PAYLOAD)
        // and a flush ships at most write_slice bytes (URB_BATCH_MAX caps it).
        // The 4 KiB default = one slice per URB; write_slice ≥ URB_BATCH_MAX
        // restores full §4.2 coalescing (multiple frames per URB).
        let frame_max = self.params.write_slice.clamp(1, MAX_PAYLOAD);
        let batch_limit = self.params.write_slice.clamp(1, URB_BATCH_MAX);
        for piece in chunk_chunks(chunk, frame_max) {
            self.acquire_credit(piece.len() as u64).await?;
            let frame = {
                let mut enc = lock(&self.enc);
                enc.push(FrameType::DataIn, piece)
                    .map_err(|e| TransportError::Protocol(format!("cannot encode DATA_IN: {e}")))?
            };
            self.pending.extend_from_slice(&frame);
            if self.pending.len() >= batch_limit {
                self.flush_pending()?;
            }
        }
        // Every write() call ships at least one bulk transfer; bigger calls
        // coalesce multiple frames per URB only up to the slice discipline
        // above (§4.2, campaign R8).
        self.flush_pending()?;
        Ok(())
    }

    /// Take the transcoded-output half of this session. Calling it again yields an
    /// already-closed stream.
    pub fn output_stream(&mut self) -> OutputStream {
        OutputStream(self.data_rx.take())
    }

    /// Signal end of data: flush queued frames plus a final EOD frame (§4.2). The
    /// device answers with its own EOD once the output ring drains, closing the
    /// output stream. Idempotent; errors when the link is already gone are the
    /// caller's failover cue (H4), not panics.
    pub async fn finish(&mut self) -> Result<(), TransportError> {
        if !self.finished {
            self.finished = true;
            let eod = {
                let mut enc = lock(&self.enc);
                enc.push(FrameType::Eod, b"")
                    .map_err(|e| TransportError::Protocol(format!("cannot encode EOD: {e}")))?
            };
            self.pending.extend_from_slice(&eod);
            self.flush_pending()?;
        }
        Ok(())
    }

    /// Graceful teardown (CTRL `close`): the daemon stops the engine and drains
    /// the ring. Queued input is dropped first via FLUSH so a restart never
    /// inherits stale bytes.
    ///
    /// Unlike the drop-path cleanup this is a *synchronous* exchange: it waits
    /// (bounded by `open_timeout`) for the close CTRL_RESP and tolerates failure —
    /// the device watchdog and H4 failover cover a lost acknowledgement. Waiting
    /// matters because v1 responses carry no correlation id: a fire-and-forget
    /// close whose RESP lands after the next `open` request would falsely ack
    /// that open. Callers that intend to reopen (seek-by-reconnect) MUST use this
    /// method (not just `drop`) to keep the control lane quiesced. After `close`,
    /// writes fail with [`TransportError::Protocol`].
    pub async fn close(&mut self) -> Result<(), TransportError> {
        if self.torn_down {
            return Ok(());
        }
        // FLUSH first (only while the data phase is still open): drop any queued
        // input so a subsequent restart never inherits stale bytes. Daemons
        // without flush support ignore the frame.
        if !self.finished {
            if let Ok(flush) = lock(&self.enc).push(FrameType::Flush, b"") {
                let _ = self.out_tx.send(flush);
            }
        }
        let close = serde_json::to_vec(&serde_json::json!({ "cmd": "close" }))
            .unwrap_or_else(|_| b"{\"cmd\":\"close\"}".to_vec());
        let sent = {
            let mut enc = lock(&self.enc);
            enc.push(FrameType::CtrlReq, &close)
                .map_err(|e| TransportError::Protocol(format!("cannot encode close: {e}")))?
        };
        self.pending.extend_from_slice(&sent);
        let _ = self.flush_pending();
        self.finished = true;
        self.torn_down = true;

        // Wait for the verdict so the lane is quiesced before any successor
        // request; timeouts/disconnects are tolerated (best-effort teardown).
        let deadline = tokio::time::Instant::now() + self.params.open_timeout;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            match tokio::time::timeout(left, self.ctrl_rx.recv()).await {
                Ok(Some(SinkMsg::Resp(_))) => return Ok(()),
                Ok(Some(SinkMsg::Event(_))) => continue, // events don't answer requests
                Ok(None) => return Ok(()),               // lane closed: link gone or sink replaced
                Err(_) => return Ok(()),                 // timeout: tolerated, watchdog covers
            }
        }
    }

    /// SEEK send-path (schema-finalised H3a): sends `{"pos":byte_offset}` on a
    /// SEEK frame. Only useful when the capability report advertises
    /// `features.seek = true`; v1 daemons accept-and-log, so callers requiring
    /// real seeking use the reopen strategy (`usb_backend`). Fire-and-forget:
    /// no CTRL_RESP is expected for SEEK frames.
    pub async fn seek(&mut self, byte_offset: u64) -> Result<(), TransportError> {
        if self.finished {
            return Err(TransportError::Protocol("session already finished".into()));
        }
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        let frame = {
            let mut enc = lock(&self.enc);
            enc.push(FrameType::Seek, &crate::usb_ctrl::seek_payload(byte_offset))
                .map_err(|e| TransportError::Protocol(format!("cannot encode SEEK: {e}")))?
        };
        self.pending.extend_from_slice(&frame);
        self.flush_pending()?;
        Ok(())
    }

    /// Non-blocking poll of the next device EVENT (caps pushes, session-state
    /// notifications). `None` when no event is pending or the lane closed.
    /// `stalled`/`engine_error` events are failover hints ([`SessionEvent::is_failover_hint`]).
    pub fn poll_event(&mut self) -> Option<SessionEvent> {
        loop {
            match self.ctrl_rx.try_recv() {
                Ok(SinkMsg::Event(bytes)) => {
                    return Some(SessionEvent::parse(&bytes).unwrap_or(SessionEvent {
                        kind: crate::usb_ctrl::EventKind::Other("unparseable".into()),
                        raw: bytes,
                    }));
                }
                Ok(SinkMsg::Resp(_)) => continue, // responses belong to request waiters
                Err(_) => return None,
            }
        }
    }

    /// Reserve credit for `n` source bytes, waiting for STAT updates as needed.
    /// The ledger only ever grants what the device advertised, so passing this gate
    /// is the proof the input queue cannot overrun (§4.2 flow control).
    async fn acquire_credit(&mut self, n: u64) -> Result<(), TransportError> {
        let deadline = tokio::time::Instant::now() + self.params.credit_deadline;
        loop {
            if lock(&self.credit).reserve(n) {
                return Ok(());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(TransportError::Timeout);
            }
            tokio::time::sleep(self.params.credit_poll).await;
            if self.shared.lost.load(Ordering::Acquire) {
                return Err(TransportError::Disconnected);
            }
        }
    }

    fn flush_pending(&mut self) -> Result<(), TransportError> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let batch = std::mem::take(&mut self.pending);
        self.out_tx
            .send(batch)
            .map_err(|_| TransportError::Disconnected)
    }

    /// Queue FLUSH + CTRL `close` (best effort, no await) and mark the session
    /// torn down. Used by the Drop path; an explicit `close().await` beforehand
    /// makes this a no-op.
    fn teardown_frames(&mut self) -> Result<(), TransportError> {
        if !self.torn_down {
            self.torn_down = true;
            self.finished = true;
            // FLUSH first: drop any queued input so a subsequent restart never
            // inherits stale bytes. Daemons without flush support ignore the frame.
            if let Ok(flush) = lock(&self.enc).push(FrameType::Flush, b"") {
                let _ = self.out_tx.send(flush);
            }
            let close = serde_json::to_vec(&serde_json::json!({ "cmd": "close" }))
                .unwrap_or_else(|_| b"{\"cmd\":\"close\"}".to_vec());
            if let Ok(frame) = lock(&self.enc).push(FrameType::CtrlReq, &close) {
                let _ = self.out_tx.send(frame);
            }
            let _ = self.flush_pending();
        }
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Best-effort: tell the device to drop queued input and close the job so
        // an abandoned session doesn't wedge the ring (failures ignored — the link
        // may already be gone). Frees the session-ceiling slot exactly once.
        //
        // Hazard note (v1 schema has no response correlation ids): the fire-and-
        // forget CLOSE's RESP can still be in flight when a *later* open is sent,
        // and could falsely ack it. Callers that reopen immediately (seek-by-
        // reconnect, H4 failover retry) MUST use `close().await` first — it waits
        // out the exchange; open/refresh/ping additionally drain their fresh lane
        // before sending. Pure abandons followed by much-later opens are safe
        // because the stale RESP has arrived (and been drained) long before.
        let _ = self.teardown_frames();
        self.sessions.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Split `data` into slices of at most `max` bytes (last one may be shorter).
fn chunk_chunks(data: &[u8], max: usize) -> impl Iterator<Item = &[u8]> {
    (0..data.len())
        .step_by(max)
        .map(move |i| &data[i..data.len().min(i + max)])
}

// ---------------------------------------------------------------------------
// Transfer threads (the synchronous libusb side, §5)
// ---------------------------------------------------------------------------

fn spawn_writer_thread(
    mut io: Box<dyn WritePipe>,
    out_rx: mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<InEvent>,
) {
    std::thread::Builder::new()
        .name("nasjelly-usb-writer".into())
        .spawn(move || {
            loop {
                // recv_timeout so shutdown is noticed even when idle
                let batch = match out_rx.recv_timeout(Duration::from_millis(200)) {
                    Ok(b) => b,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if shared.shutdown.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                };
                // H3a hardening: a bulk-OUT *timeout* is treated as transient and
                // retried (the endpoint may have stalled on a glitch); any other
                // error — or exhausting the attempts — means the link is gone.
                // See WRITE_MAX_ATTEMPTS for the duplication caveat.
                let mut attempt = 0;
                loop {
                    match io.write_bulk(&batch) {
                        Ok(()) => break,
                        Err(TransportError::Timeout) if attempt + 1 < WRITE_MAX_ATTEMPTS => {
                            attempt += 1;
                            eprintln!(
                                "warning: USB appliance write timed out (attempt {} of {}); retrying",
                                attempt + 1,
                                WRITE_MAX_ATTEMPTS
                            );
                        }
                        Err(e) => {
                            shared.lost.store(true, Ordering::Release);
                            let _ = ev_tx.send(InEvent::Lost);
                            eprintln!("warning: USB appliance write failed: {e}");
                            return; // threads tear down via the pump's Lost handling
                        }
                    }
                }
            }
        })
        .expect("spawn USB writer thread");
}

fn spawn_reader_thread(
    mut io: Box<dyn ReadPipe>,
    params: TransferParams,
    shared: Arc<Shared>,
    ev_tx: tokio::sync::mpsc::UnboundedSender<InEvent>,
    credit: Arc<Mutex<CreditLedger>>,
) {
    std::thread::Builder::new()
        .name("nasjelly-usb-reader".into())
        .spawn(move || {
            let mut dec = FrameDecoder::new();
            let mut buf = vec![0u8; READ_BUF];
            // ZLP-stall hardening (device reality: the kernel tree has no ZLP ioctl,
            // so exact-multiple-of-maxpacket reads can stall short): read timeouts
            // and empty reads are KEEP-POLLING signals, never fatal — the daemon's
            // ~15 ms STAT cadence terminates any such stall within one tick. Only
            // total silence past `stall_deadline` (after traffic was ever seen)
            // trips the watchdog; that covers a hung daemon whose endpoints still
            // "succeed" slowly.
            let mut last_data = Instant::now();
            let mut ever_received = false;
            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                match io.read_bulk(&mut buf, params.read_poll) {
                    Ok(0) => continue, // empty transfer: keep polling
                    Ok(n) => {
                        ever_received = true;
                        last_data = Instant::now();
                        dec.feed(&buf[..n]);
                        drain_decoded(&mut dec, &ev_tx, &credit);
                    }
                    Err(TransportError::Timeout) => {
                        if ever_received && last_data.elapsed() > params.stall_deadline {
                            shared.lost.store(true, Ordering::Release);
                            let _ = ev_tx.send(InEvent::Lost);
                            eprintln!(
                                "warning: USB appliance silent for {:.1}s (watchdog, deadline {:.1}s)",
                                last_data.elapsed().as_secs_f64(),
                                params.stall_deadline.as_secs_f64()
                            );
                            break;
                        }
                        continue;
                    }
                    Err(e) => {
                        // Pipe broke (device pulled, endpoint stalled): surface once.
                        shared.lost.store(true, Ordering::Release);
                        let _ = ev_tx.send(InEvent::Lost);
                        eprintln!("warning: USB appliance read failed: {e}");
                        break;
                    }
                }
            }
            // Report anything still buffered before exiting.
            drain_decoded(&mut dec, &ev_tx, &credit);
        })
        .expect("spawn USB reader thread");
}

/// Decode whatever complete frames the reader buffer holds and forward them.
/// Defensive per §9: the proto decoder rejects/resyncs hostile input; STAT payloads
/// are length-validated here; anything malformed is logged and skipped, never fatal.
/// A tripped flood guard is surfaced to the pump as a synthetic `stalled` session
/// event (H4 degraded-marking cue) without killing the reader thread.
fn drain_decoded(
    dec: &mut FrameDecoder,
    ev_tx: &tokio::sync::mpsc::UnboundedSender<InEvent>,
    credit: &Mutex<CreditLedger>,
) {
    loop {
        match dec.next_frame() {
            Ok(Some(f)) => match f.ty {
                FrameType::DataOut => {
                    let _ = ev_tx.send(InEvent::Data(f.payload));
                }
                FrameType::Stat => match StatPayload::decode(&f.payload) {
                    Ok(s) => {
                        lock(credit).apply_stat(&s);
                    }
                    Err(e) => eprintln!("warning: malformed STAT payload ignored: {e}"),
                },
                FrameType::CtrlResp => {
                    let _ = ev_tx.send(InEvent::Resp(f.payload.to_vec()));
                }
                FrameType::Event => {
                    let _ = ev_tx.send(InEvent::Event(f.payload.to_vec()));
                }
                FrameType::Eod => {
                    let _ = ev_tx.send(InEvent::Eod);
                }
                // Host→device types arriving on the IN endpoint would be a peer bug
                // (or an attack); framing was valid, we just drop them.
                FrameType::CtrlReq | FrameType::DataIn | FrameType::Seek | FrameType::Flush => {}
            },
            Ok(None) => break,
            Err(e) => {
                // Flood guard tripped or unrecoverable region: the bad bytes were
                // discarded by the decoder; log, give the pump a defence-trip cue
                // and let the next read resync.
                eprintln!("warning: USB appliance input rejected: {e}");
                let synthetic = serde_json::json!({
                    "event": "session",
                    "state": "stalled",
                    "detail": format!("decoder defence: {e}"),
                });
                if let Ok(payload) = serde_json::to_vec(&synthetic) {
                    let _ = ev_tx.send(InEvent::Event(payload));
                }
                break;
            }
        }
    }
}

/// Async pump: routes decoded device events to the active session's sinks and into
/// the capability cache. Credit is applied on the reader thread (it owns the
/// authoritative STAT stream). Ends when the reader thread goes away, closing any
/// dangling sinks so streams terminate.
async fn pump(
    mut ev_rx: tokio::sync::mpsc::UnboundedReceiver<InEvent>,
    sinks: Arc<Mutex<Sinks>>,
    shared: Arc<Shared>,
    caps: Arc<Mutex<Option<Arc<CapsReport>>>>,
    degraded: Arc<Mutex<Option<String>>>,
) {
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            InEvent::Data(b) => {
                if let Some(tx) = lock(&sinks).data.as_ref() {
                    let _ = tx.send(b); // consumer gone → drop silently
                }
            }
            InEvent::Resp(payload) => broadcast_ctrl(&sinks, &SinkMsg::Resp(payload)),
            InEvent::Event(payload) => {
                // H3a caps rule 1: a capabilities EVENT refreshes the cache
                // passively (no CTRL round-trip needed) and clears any degraded
                // marking — fresh, trustworthy device info just arrived.
                // Session-state events ride the same lane; callers interpret them
                // via SessionEvent::parse.
                let is_caps = SessionEvent::parse(&payload)
                    .map(|e| e.kind == crate::usb_ctrl::EventKind::Capabilities)
                    .unwrap_or(false);
                if is_caps {
                    if let Ok(report) = CapsReport::extract(&payload) {
                        *lock(&caps) = Some(Arc::new(report));
                        *lock(&degraded) = None;
                    }
                }
                broadcast_ctrl(&sinks, &SinkMsg::Event(payload));
            }
            InEvent::Eod => {
                let mut s = lock(&sinks);
                s.data = None; // closing the sender ends the output stream
            }
            InEvent::Lost => {
                shared.lost.store(true, Ordering::Release);
                let mut s = lock(&sinks);
                s.data = None;
                s.ctrl.clear(); // waiters see their lanes close → Disconnected
            }
        }
    }
    let mut s = lock(&sinks);
    s.data = None;
    s.ctrl.clear();
}

/// Deliver a control message to every subscribed lane, pruning closed ones so
/// transient caps/ping waiters never accumulate.
fn broadcast_ctrl(sinks: &Mutex<Sinks>, msg: &SinkMsg) {
    let mut s = lock(sinks);
    s.ctrl.retain(|tx| !tx.is_closed());
    for tx in &s.ctrl {
        let cloned = match msg {
            SinkMsg::Resp(b) => SinkMsg::Resp(b.clone()),
            SinkMsg::Event(b) => SinkMsg::Event(b.clone()),
        };
        let _ = tx.send(cloned);
    }
}

// ---------------------------------------------------------------------------
// Live libusb backend (feature `usb`)
// ---------------------------------------------------------------------------

/// Presence check used by the probe decision hook (step H3 prep): single VID/PID
/// pair, no class filtering. Kept for the existing hook/tests; multi-target
/// discovery with vendor-class matching is [`appliance_present_any`].
pub fn appliance_present(vid: u16, pid: u16) -> bool {
    appliance_present_any(&[Target { vid, pid }], false).is_some()
}

/// Multi-target presence check (H3a discovery rules): scan the bus once, match
/// every target in priority order, optionally require a vendor-specific (0xFF)
/// interface — the composite gadget keeps device-default VID/PIDs until D1 pins
/// them, so the class bit is what distinguishes *our* function from look-alikes.
/// The first config-list match wins; concurrent matches are logged, not opened.
/// Without the `usb` feature (static musl QNAP release) this always reports
/// absent — gracefully, never an error.
pub fn appliance_present_any(targets: &[Target], require_vendor_class: bool) -> Option<Target> {
    #[cfg(feature = "usb")]
    {
        scan_bus(targets, require_vendor_class).ok().map(|(_, t)| t)
    }
    #[cfg(not(feature = "usb"))]
    {
        let _ = (targets, require_vendor_class);
        None // built without libusb support: treat the appliance as absent
    }
}

/// One bus-scan candidate: (target priority index, target, device).
#[cfg(feature = "usb")]
type Matched = (usize, Target, rusb::Device<rusb::Context>);

/// Enumerate and pick a device per [`appliance_present_any`] rules. Returns the
/// chosen libusb device together with the target it matched.
#[cfg(feature = "usb")]
fn scan_bus(
    targets: &[Target],
    require_vendor_class: bool,
) -> Result<(rusb::Device<rusb::Context>, Target), TransportError> {
    use rusb::UsbContext as _;
    let ctx = rusb::Context::new().map_err(io_err)?;
    let list = ctx.devices().map_err(io_err)?;
    let Some(primary) = targets.first() else {
        return Err(TransportError::DeviceNotFound {
            vid: DEFAULT_VID,
            pid: DEFAULT_PID,
        });
    };

    // Collect (priority, target, device) for every VID/PID match, then apply the
    // class filter. If the filter removes everything but VID/PID matches existed,
    // fall back to the unfiltered set with a warning: a mis-set filter bit must
    // not blind discovery of the real appliance.
    let mut matched: Vec<Matched> = Vec::new();
    for dev in list.iter() {
        let Ok(desc) = dev.device_descriptor() else {
            continue;
        };
        if let Some(t) = targets
            .iter()
            .find(|t| t.vid == desc.vendor_id() && t.pid == desc.product_id())
        {
            let idx = targets.iter().position(|x| x == t).unwrap_or(usize::MAX);
            matched.push((idx, *t, dev));
        }
    }
    if matched.is_empty() {
        return Err(TransportError::DeviceNotFound {
            vid: primary.vid,
            pid: primary.pid,
        });
    }
    let passes_filter = |m: &Matched| !require_vendor_class || has_vendor_interface(&m.2);
    let mut keep: Vec<usize> = (0..matched.len())
        .filter(|&i| passes_filter(&matched[i]))
        .collect();
    if keep.is_empty() {
        let names: Vec<String> = matched.iter().map(|m| describe(&m.2)).collect();
        eprintln!(
            "warning: usb devices {} matched by VID/PID but none expose a vendor (0xFF) interface; falling back to VID/PID-only match",
            names.join(", ")
        );
        keep = (0..matched.len()).collect();
    }
    // Priority order: smallest target index wins.
    keep.sort_by_key(|&i| matched[i].0);
    if keep.len() > 1 {
        let rest: Vec<String> = keep[1..]
            .iter()
            .map(|&i| format!("{} ({})", matched[i].1.spec(), describe(&matched[i].2)))
            .collect();
        eprintln!(
            "usb discovery: picked {} ({}); also present, not opened: {}",
            matched[keep[0]].1.spec(),
            describe(&matched[keep[0]].2),
            rest.join(", ")
        );
    }
    let chosen = keep.remove(0);
    let (_, target, dev) = matched.swap_remove(chosen);
    Ok((dev, target))
}

#[cfg(feature = "usb")]
fn has_vendor_interface(dev: &rusb::Device<rusb::Context>) -> bool {
    // The active configuration carries the bound interfaces; fall back to config
    // 1 when nothing is active yet (freshly enumerated gadget).
    let cfg = dev
        .active_config_descriptor()
        .or_else(|_| dev.config_descriptor(1))
        .or_else(|_| dev.config_descriptor(0));
    let Ok(cfg) = cfg else { return false };
    cfg.interfaces()
        .flat_map(|i| i.descriptors())
        .any(|d| d.class_code() == 0xFF)
}

#[cfg(feature = "usb")]
fn describe(dev: &rusb::Device<rusb::Context>) -> String {
    format!(
        "{} on bus {} addr {}",
        dev_vid_pid(dev),
        dev.bus_number(),
        dev.address()
    )
}

#[cfg(feature = "usb")]
fn dev_vid_pid(dev: &rusb::Device<rusb::Context>) -> String {
    match dev.device_descriptor() {
        Ok(d) => format!("{:#06x}:{:#06x}", d.vendor_id(), d.product_id()),
        Err(_) => "????".to_string(),
    }
}

/// Connect to the appliance: tries every target in priority order inside one
/// blocking open (production entry point, §5/H1 + H3a discovery rules). Zero
/// candidates → [`TransportError::DeviceNotFound`] for the primary target — the
/// clean "no appliance" path callers already handle.
pub async fn connect_targets(
    targets: &[Target],
    require_vendor_class: bool,
    params: TransferParams,
) -> Result<Appliance, TransportError> {
    let targets = targets.to_vec();
    Appliance::connect_with(
        move || {
            #[cfg(feature = "usb")]
            {
                let (dev, target) = scan_bus(&targets, require_vendor_class)?;
                eprintln!(
                    "usb appliance connected: {} ({})",
                    target.spec(),
                    describe(&dev)
                );
                return open_appliance_io(dev);
            }
            #[cfg(not(feature = "usb"))]
            {
                let p = targets.first().copied().unwrap_or(Target {
                    vid: DEFAULT_VID,
                    pid: DEFAULT_PID,
                });
                let _ = require_vendor_class;
                Err(TransportError::DeviceNotFound {
                    vid: p.vid,
                    pid: p.pid,
                })
            }
        },
        params,
    )
    .await
}

#[cfg(feature = "usb")]
fn open_appliance_io(
    device: rusb::Device<rusb::Context>,
) -> Result<(Box<dyn WritePipe>, Box<dyn ReadPipe>), TransportError> {
    let handle = Arc::new(device.open().map_err(io_err)?);
    // Select the gadget's configuration (single-config composites: config 1).
    // On a composite that is already configured and has kernel drivers bound
    // (NCM/ACM), calling set_active_configuration() again fails with EBUSY.
    // Only set it when the device is unconfigured or on a different config.
    let active_cfg = device.active_config_descriptor().ok().map(|c| c.number());
    let cfg_num = active_cfg.unwrap_or(1);
    if active_cfg != Some(cfg_num) {
        handle.set_active_configuration(cfg_num).map_err(io_err)?;
    }

    // Pick OUR function's interface (H3a composite hardening): the gadget bundles
    // other functions next to ffs.tc — notably the RNDIS rescue path, which also
    // owns bulk endpoints. Claiming interface 0 blindly could grab RNDIS, so scan
    // for the interface carrying a bulk OUT+IN pair, preferring the vendor-specific
    // (class 0xFF) one per the D1 descriptor plan.
    let cfg_desc = device.active_config_descriptor().map_err(io_err)?;
    let mut candidates: Vec<(bool, u8, u8, u8)> = Vec::new(); // (vendor, iface, out_ep, in_ep)
    for iface in cfg_desc.interfaces() {
        let vendor = iface.descriptors().any(|d| d.class_code() == 0xFF);
        let mut out_ep: Option<u8> = None;
        let mut in_ep: Option<u8> = None;
        for setting in iface.descriptors() {
            for ep in setting.endpoint_descriptors() {
                if ep.transfer_type() != rusb::TransferType::Bulk {
                    continue;
                }
                let addr = ep.address();
                if addr & 0x80 != 0 {
                    in_ep.get_or_insert(addr);
                } else {
                    out_ep.get_or_insert(addr);
                }
            }
        }
        if let (Some(o), Some(i)) = (out_ep, in_ep) {
            candidates.push((vendor, iface.number(), o, i));
        }
    }
    let chosen = candidates
        .iter()
        .find(|c| c.0)
        .or_else(|| candidates.first());
    let Some((vendor, iface_num, out_ep, in_ep)) = chosen.copied() else {
        return Err(TransportError::Protocol(
            "gadget exposes no bulk OUT+IN endpoint pair (is the f_fs function bound?)".into(),
        ));
    };
    if !vendor {
        eprintln!(
            "warning: no vendor-class (0xFF) interface with a bulk pair; using interface {} of the composite",
            iface_num
        );
    }
    // Detach any bound kernel driver for OUR interface, then claim it.
    if handle.kernel_driver_active(iface_num).unwrap_or(false) {
        let _ = handle.detach_kernel_driver(iface_num);
    }
    handle.claim_interface(iface_num).map_err(io_err)?;

    Ok((
        Box::new(LibusbWrite {
            handle: Arc::clone(&handle),
            out_ep,
        }),
        Box::new(LibusbRead { handle, in_ep }),
    ))
}

#[cfg(feature = "usb")]
struct LibusbWrite {
    handle: Arc<rusb::DeviceHandle<rusb::Context>>,
    out_ep: u8,
}

#[cfg(feature = "usb")]
impl WritePipe for LibusbWrite {
    fn write_bulk(&mut self, data: &[u8]) -> Result<(), TransportError> {
        let mut rest = data;
        while !rest.is_empty() {
            match self
                .handle
                .write_bulk(self.out_ep, rest, Duration::from_secs(5))
            {
                Ok(0) => {
                    let _ = self.handle.clear_halt(self.out_ep);
                    return Err(TransportError::Io("bulk OUT wrote 0 bytes".into()));
                }
                Ok(n) => rest = &rest[n..],
                Err(rusb::Error::Timeout) => {
                    let _ = self.handle.clear_halt(self.out_ep);
                    return Err(TransportError::Timeout);
                }
                Err(e) => {
                    let _ = self.handle.clear_halt(self.out_ep);
                    return Err(io_err(e));
                }
            }
        }
        Ok(())
    }
}

#[cfg(feature = "usb")]
struct LibusbRead {
    handle: Arc<rusb::DeviceHandle<rusb::Context>>,
    in_ep: u8,
}

#[cfg(feature = "usb")]
impl ReadPipe for LibusbRead {
    fn read_bulk(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        match self.handle.read_bulk(self.in_ep, buf, timeout) {
            Ok(n) => Ok(n),
            Err(rusb::Error::Timeout) => Err(TransportError::Timeout),
            Err(e) => {
                let _ = self.handle.clear_halt(self.in_ep);
                Err(io_err(e))
            }
        }
    }
}

/// Lightweight hotplug identity forwarded out of libusb callbacks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceIdent {
    pub vid: u16,
    pub pid: u16,
    pub bus: u8,
    pub address: u8,
}

/// Handle for a registered hotplug monitor; dropping it stops the event thread and
/// deregisters the libusb callback.
#[cfg(feature = "usb")]
pub struct HotplugMonitor {
    shutdown: Arc<AtomicBool>,
    // Keeping the registration alive is what keeps the callback registered.
    _registration: rusb::Registration<rusb::Context>,
    thread: Option<std::thread::JoinHandle<()>>,
}

#[cfg(feature = "usb")]
impl Drop for HotplugMonitor {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        if let Some(t) = self.thread.take() {
            // Bounded: the event thread polls handle_events with ≤200 ms slices.
            let _ = t.join();
        }
    }
}

struct IdentForwarder {
    tx: tokio::sync::mpsc::UnboundedSender<DeviceIdent>,
    /// H3a multi-target discovery: the monitor registers unfiltered (rusb's
    /// builder accepts one VID/PID at a time) and applies the config target
    /// list here, where checking identity is cheap and callback-safe.
    targets: Vec<Target>,
}

#[cfg(feature = "usb")]
impl rusb::Hotplug<rusb::Context> for IdentForwarder {
    fn device_arrived(&mut self, device: rusb::Device<rusb::Context>) {
        self.forward(device);
    }
    fn device_left(&mut self, device: rusb::Device<rusb::Context>) {
        self.forward(device);
    }
}

#[cfg(feature = "usb")]
impl IdentForwarder {
    /// Callback-safety rule (rusb docs): inside hotplug callbacks only Device-taking
    /// functions are safe — no blocking descriptor/handle/transfer work. Fetch the
    /// cheap identity and forward it; consumers re-enumerate to act on it.
    fn forward(&self, device: rusb::Device<rusb::Context>) {
        if let Ok(desc) = device.device_descriptor() {
            if !self
                .targets
                .iter()
                .any(|t| t.vid == desc.vendor_id() && t.pid == desc.product_id())
            {
                return; // not an appliance candidate: ignore silently
            }
            let _ = self.tx.send(DeviceIdent {
                vid: desc.vendor_id(),
                pid: desc.product_id(),
                bus: device.bus_number(),
                address: device.address(),
            });
        }
    }
}

/// Register hotplug callbacks for every configured target (§5: "hotplug via rusb
/// context hotplug"). Arrivals/departures surface on the returned receiver;
/// already-connected matching devices are reported immediately
/// (LIBUSB_HOTPLUG_ENUMERATE). H4 consumes this for failover/reconnect.
#[cfg(feature = "usb")]
pub fn spawn_hotplug_monitor(
    targets: &[Target],
) -> Result<
    (
        HotplugMonitor,
        tokio::sync::mpsc::UnboundedReceiver<DeviceIdent>,
    ),
    TransportError,
> {
    use rusb::UsbContext as _;
    let ctx = rusb::Context::new().map_err(io_err)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<DeviceIdent>();
    let mut builder = rusb::HotplugBuilder::new();
    builder.enumerate(true);
    let registration = builder
        .register(
            &ctx,
            Box::new(IdentForwarder {
                tx: tx.clone(),
                targets: targets.to_vec(),
            }),
        )
        .map_err(io_err)?;
    let shutdown = Arc::new(AtomicBool::new(false));
    let ctx_thread = ctx.clone();
    let sh = Arc::clone(&shutdown);
    let thread = std::thread::Builder::new()
        .name("nasjelly-usb-hotplug".into())
        .spawn(move || {
            // libusb delivers callbacks from whichever thread polls events; 200 ms
            // slices keep shutdown latency bounded.
            while !sh.load(Ordering::Acquire) {
                match ctx_thread.handle_events(Some(Duration::from_millis(200))) {
                    Ok(()) => {}
                    Err(e) => {
                        eprintln!("warning: USB hotplug event loop stopped: {e}");
                        break;
                    }
                }
            }
        })
        .map_err(io_err)?;
    Ok((
        HotplugMonitor {
            shutdown,
            _registration: registration,
            thread: Some(thread),
        },
        rx,
    ))
}

#[cfg(test)]
mod tests;
