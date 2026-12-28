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
//! Session::write ──std mpsc (framed batches, ≤URB_BATCH_MAX per bulk write)──▶ writer thread ──▶ bulk OUT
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
//! When the appliance is absent, [`connect`] returns [`TransportError::DeviceNotFound`]
//! instead of panicking; with the `usb` feature disabled the backend reports "not
//! present" (the static musl QNAP release builds without libusb).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::Duration;

use bytes::Bytes;
use futures_core::Stream;
use nasjelly_tc_proto::flow::{CreditLedger, StatPayload};
use nasjelly_tc_proto::frame::{FrameType, MAX_PAYLOAD};
use nasjelly_tc_proto::{Encoder, FrameDecoder};
use serde::{Deserialize, Serialize};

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

/// Tunables. Defaults are conservative starting points; H3/H4 may refine (e.g.
/// failover instead of hard timeouts).
#[derive(Debug, Clone)]
pub struct TransferParams {
    /// Max wait for the CTRL_RESP answering `open_source`.
    pub open_timeout: Duration,
    /// Poll interval while waiting for credit advertised by STAT frames.
    pub credit_poll: Duration,
    /// Max wait for credit before giving up (skeleton: hard error; H4: failover).
    pub credit_deadline: Duration,
    /// Per-read polling slice for the reader thread (also the shutdown granularity).
    pub read_poll: Duration,
}

impl Default for TransferParams {
    fn default() -> Self {
        TransferParams {
            open_timeout: Duration::from_secs(3),
            credit_poll: Duration::from_millis(5),
            credit_deadline: Duration::from_secs(10),
            read_poll: Duration::from_millis(100),
        }
    }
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
                write!(f, "no USB appliance with VID {vid:#06x} / PID {pid:#06x} attached")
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

/// Minimal tolerant view of a CTRL_RESP (skeleton; H3 grows the real schema).
#[derive(Debug, Deserialize)]
struct Ack {
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Serialize)]
struct OpenReq<'a> {
    cmd: &'static str,
    path: &'a str,
    profile: &'a CodecProfile,
}

/// What the reader thread forwards to the pump task after defensive decoding.
enum InEvent {
    /// DATA_OUT payload (zero-copy: the payload is already a `Bytes`).
    Data(Bytes),
    /// CTRL_RESP / EVENT payload routed to the current session.
    Ctrl(Vec<u8>),
    /// Device signalled end of output; the data stream will close.
    Eod,
    /// Endpoint/handle failure: sessions are dead until reconnect (H4).
    Lost,
}

/// Routed to the session's control receiver.
enum SinkMsg {
    Resp(Vec<u8>),
    #[allow(dead_code)] // TODO(H3): split CTRL_RESP from EVENT once the schema grows
    Event(Vec<u8>),
}

/// Sinks of the (v1: single) active session. §4.3 may multiplex several; the skeleton
/// keeps one set of sinks — TODO(H3): per-session routing when max_sessions > 1.
#[derive(Debug)]
struct Sinks {
    data: Option<tokio::sync::mpsc::UnboundedSender<Bytes>>,
    ctrl: Option<tokio::sync::mpsc::UnboundedSender<SinkMsg>>,
}

#[derive(Debug)]
struct Shared {
    shutdown: AtomicBool,
    lost: AtomicBool,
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
        let sinks = Arc::new(Mutex::new(Sinks { data: None, ctrl: None }));

        spawn_writer_thread(write, out_rx, Arc::clone(&shared), ev_tx.clone());
        spawn_reader_thread(
            read,
            params.clone(),
            Arc::clone(&shared),
            ev_tx.clone(),
            Arc::clone(&credit),
        );
        tokio::spawn(pump(ev_rx, Arc::clone(&sinks), Arc::clone(&shared)));

        Appliance {
            out_tx,
            enc: Arc::new(Mutex::new(Encoder::new())),
            credit,
            sinks,
            shared,
            params,
        }
    }

    /// Open a source on the appliance: sends the CTRL_REQ and waits for the CTRL_RESP.
    /// TODO(H3): negotiate against the device capability report (§6.2) and grow the
    /// control schema beyond the provisional open/close/caps shape.
    pub async fn open_source(
        &self,
        path: &str,
        profile: &CodecProfile,
    ) -> Result<Session, TransportError> {
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        let (data_tx, data_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        let (ctrl_tx, mut ctrl_rx) = tokio::sync::mpsc::unbounded_channel::<SinkMsg>();
        {
            let mut s = lock(&self.sinks);
            s.data = Some(data_tx);
            s.ctrl = Some(ctrl_tx);
        }
        let req = serde_json::to_vec(&OpenReq { cmd: "open", path, profile })
            .map_err(|e| TransportError::Protocol(format!("cannot serialise open request: {e}")))?;
        let frame = {
            let mut enc = lock(&self.enc);
            enc
                .push(FrameType::CtrlReq, &req)
                .map_err(|e| TransportError::Protocol(format!("cannot encode CTRL_REQ: {e}")))?
        };
        self.out_tx.send(frame).map_err(|_| TransportError::Disconnected)?;

        // Wait for the verdict; interleaved EVENTs don't end the wait.
        let deadline = tokio::time::Instant::now() + self.params.open_timeout;
        let ack = loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                self.clear_sinks();
                return Err(TransportError::Timeout);
            }
            match tokio::time::timeout(left, ctrl_rx.recv()).await {
                Ok(Some(SinkMsg::Resp(bytes))) => break bytes,
                Ok(Some(SinkMsg::Event(_))) => continue, // TODO(H3): surface events
                Ok(None) => {
                    self.clear_sinks();
                    return Err(TransportError::Disconnected);
                }
                Err(_) => {
                    self.clear_sinks();
                    return Err(TransportError::Timeout);
                }
            }
        };
        let ack: Ack = serde_json::from_slice(&ack)
            .map_err(|e| TransportError::Protocol(format!("malformed CTRL_RESP: {e}")))?;
        if !ack.ok {
            self.clear_sinks();
            return Err(TransportError::Protocol(
                ack.error.unwrap_or_else(|| "device refused open".into()),
            ));
        }
        Ok(Session {
            out_tx: self.out_tx.clone(),
            enc: Arc::clone(&self.enc),
            credit: Arc::clone(&self.credit),
            params: self.params.clone(),
            shared: Arc::clone(&self.shared),
            data_rx: Some(data_rx),
            _ctrl_rx: ctrl_rx,
            pending: Vec::new(),
            finished: false,
        })
    }

    /// Snapshot of the credit ledger (free input bytes currently credited).
    pub fn credit_available(&self) -> u64 {
        lock(&self.credit).available()
    }

    /// True once the appliance link has been reported lost (H4 failover trigger).
    pub fn is_disconnected(&self) -> bool {
        self.shared.lost.load(Ordering::Acquire)
    }

    fn clear_sinks(&self) {
        let mut s = lock(&self.sinks);
        s.data = None;
        s.ctrl = None;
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
/// end of data.
#[derive(Debug)]
pub struct Session {
    out_tx: mpsc::Sender<Vec<u8>>,
    enc: Arc<Mutex<Encoder>>,
    credit: Arc<Mutex<CreditLedger>>,
    params: TransferParams,
    shared: Arc<Shared>,
    data_rx: Option<tokio::sync::mpsc::UnboundedReceiver<Bytes>>,
    /// Kept alive so routed EVENT/CTRL traffic doesn't close mid-session.
    /// TODO(H3): expose events to callers.
    _ctrl_rx: tokio::sync::mpsc::UnboundedReceiver<SinkMsg>,
    /// Framed bytes awaiting the next bulk write (multiple frames per URB).
    pending: Vec<u8>,
    finished: bool,
}

impl Session {
    /// Feed source bytes. Splits into ≤[`MAX_PAYLOAD`] DATA_IN frames, reserving
    /// credit *before* queueing each frame; waits (bounded by `credit_deadline`)
    /// while the device ring is full. Errors: [`TransportError::Disconnected`] if
    /// the link died, [`TransportError::Timeout`] on credit starvation,
    /// [`TransportError::Protocol`] after `finish`.
    pub async fn write(&mut self, chunk: &[u8]) -> Result<(), TransportError> {
        if self.finished {
            return Err(TransportError::Protocol("session already finished".into()));
        }
        if self.shared.lost.load(Ordering::Acquire) {
            return Err(TransportError::Disconnected);
        }
        for piece in chunk_chunks(chunk, MAX_PAYLOAD) {
            self.acquire_credit(piece.len() as u64).await?;
            let frame = {
                let mut enc = lock(&self.enc);
                enc
                    .push(FrameType::DataIn, piece)
                    .map_err(|e| TransportError::Protocol(format!("cannot encode DATA_IN: {e}")))?
            };
            self.pending.extend_from_slice(&frame);
            if self.pending.len() >= URB_BATCH_MAX {
                self.flush_pending()?;
            }
        }
        // Every write() call ships at least one bulk transfer; bigger calls coalesce
        // multiple frames per URB up to URB_BATCH_MAX (§4.2).
        self.flush_pending()?;
        Ok(())
    }

    /// Take the transcoded-output half of this session. Calling it again yields an
    /// already-closed stream.
    pub fn output_stream(&mut self) -> OutputStream {
        OutputStream(self.data_rx.take())
    }

    /// Signal end of data: flush queued frames plus a final EOD frame (§4.2).
    /// TODO(H3/H4): wait for the device's EOD / graceful teardown acknowledgement,
    /// with failover when the appliance disappears.
    pub async fn finish(&mut self) -> Result<(), TransportError> {
        if !self.finished {
            self.finished = true;
            let eod = {
                let mut enc = lock(&self.enc);
                enc
                    .push(FrameType::Eod, b"")
                    .map_err(|e| TransportError::Protocol(format!("cannot encode EOD: {e}")))?
            };
            self.pending.extend_from_slice(&eod);
            self.flush_pending()?;
        }
        Ok(())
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
        self.out_tx.send(batch).map_err(|_| TransportError::Disconnected)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Best-effort: tell the device to drop queued input so an abandoned session
        // doesn't wedge the ring. Failures are ignored (link may already be gone).
        // TODO(H3): send a proper CTRL close request once the schema lands.
        if !self.finished {
            self.finished = true;
            if let Ok(flush) = lock(&self.enc).push(FrameType::Flush, b"") {
                let _ = self.out_tx.send(flush);
            }
        }
    }
}

/// Split `data` into slices of at most `max` bytes (last one may be shorter).
fn chunk_chunks(data: &[u8], max: usize) -> impl Iterator<Item = &[u8]> {
    (0..data.len()).step_by(max).map(move |i| &data[i..data.len().min(i + max)])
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
                if let Err(e) = io.write_bulk(&batch) {
                    shared.lost.store(true, Ordering::Release);
                    let _ = ev_tx.send(InEvent::Lost);
                    eprintln!("warning: USB appliance write failed: {e}");
                    break;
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
            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                match io.read_bulk(&mut buf, params.read_poll) {
                    Ok(0) => continue,
                    Ok(n) => {
                        dec.feed(&buf[..n]);
                        drain_decoded(&mut dec, &ev_tx, &credit);
                    }
                    Err(TransportError::Timeout) => continue,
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
                    let _ = ev_tx.send(InEvent::Ctrl(f.payload.to_vec()));
                }
                FrameType::Event => {
                    let _ = ev_tx.send(InEvent::Ctrl(f.payload.to_vec()));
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
                // discarded by the decoder; log and let the next read resync.
                eprintln!("warning: USB appliance input rejected: {e}");
                break;
            }
        }
    }
}

/// Async pump: routes decoded device events to the active session's sinks. Credit is
/// applied on the reader thread (it owns the authoritative STAT stream). Ends when
/// the reader thread goes away, closing any dangling sinks so streams terminate.
async fn pump(
    mut ev_rx: tokio::sync::mpsc::UnboundedReceiver<InEvent>,
    sinks: Arc<Mutex<Sinks>>,
    shared: Arc<Shared>,
) {
    while let Some(ev) = ev_rx.recv().await {
        match ev {
            InEvent::Data(b) => {
                if let Some(tx) = lock(&sinks).data.as_ref() {
                    let _ = tx.send(b); // consumer gone → drop silently
                }
            }
            InEvent::Ctrl(payload) => {
                // Skeleton: CTRL_RESP and EVENT share one routing lane; the responder
                // distinguishes them by inspecting the JSON. TODO(H3): split lanes.
                if let Some(tx) = lock(&sinks).ctrl.as_ref() {
                    let _ = tx.send(SinkMsg::Resp(payload));
                }
            }
            InEvent::Eod => {
                let mut s = lock(&sinks);
                s.data = None; // closing the sender ends the output stream
            }
            InEvent::Lost => {
                shared.lost.store(true, Ordering::Release);
                let mut s = lock(&sinks);
                s.data = None;
                s.ctrl = None;
            }
        }
    }
    let mut s = lock(&sinks);
    s.data = None;
    s.ctrl = None;
}

// ---------------------------------------------------------------------------
// Live libusb backend (feature `usb`)
// ---------------------------------------------------------------------------

/// Presence check used by the probe decision hook (step H3 prep). Cheap enough for
/// skeletons (one enumeration); TODO(H3): cache + make async for the hot path.
pub fn appliance_present(vid: u16, pid: u16) -> bool {
    #[cfg(feature = "usb")]
    {
        find_device(vid, pid).is_ok()
    }
    #[cfg(not(feature = "usb"))]
    {
        let _ = (vid, pid);
        false // built without libusb support: treat the appliance as absent
    }
}

#[cfg(feature = "usb")]
fn find_device(vid: u16, pid: u16) -> Result<rusb::Device<rusb::Context>, TransportError> {
    use rusb::UsbContext as _;
    let ctx = rusb::Context::new().map_err(io_err)?;
    let list = ctx.devices().map_err(io_err)?;
    for dev in list.iter() {
        let Ok(desc) = dev.device_descriptor() else { continue };
        if desc.vendor_id() == vid && desc.product_id() == pid {
            return Ok(dev);
        }
    }
    Err(TransportError::DeviceNotFound { vid, pid })
}

/// Connect to the appliance by VID/PID (production entry point, §5/H1).
#[cfg(feature = "usb")]
pub async fn connect(vid: u16, pid: u16, params: TransferParams) -> Result<Appliance, TransportError> {
    Appliance::connect_with(
        move || {
            let dev = find_device(vid, pid)?;
            open_appliance_io(dev)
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
    let cfg_num = device.active_config_descriptor().map(|c| c.number()).unwrap_or(1);
    handle.set_active_configuration(cfg_num).map_err(io_err)?;
    // Vendor-specific interface: detach any bound kernel driver, best effort.
    if handle.kernel_driver_active(0).unwrap_or(false) {
        let _ = handle.detach_kernel_driver(0);
    }
    handle.claim_interface(0).map_err(io_err)?;

    // Discover the bulk endpoint pair from the active configuration (§11/D1:
    // bulk OUT + bulk IN on the f_fs function). Interfaces carry alternate
    // settings; each setting carries the endpoint descriptors.
    let mut out_ep: Option<u8> = None;
    let mut in_ep: Option<u8> = None;
    let cfg_desc = device.active_config_descriptor().map_err(io_err)?;
    for iface in cfg_desc.interfaces() {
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
    }
    let (Some(out_ep), Some(in_ep)) = (out_ep, in_ep) else {
        return Err(TransportError::Protocol(
            "gadget exposes no bulk OUT+IN endpoint pair (is the f_fs function bound?)".into(),
        ));
    };
    Ok((
        Box::new(LibusbWrite { handle: Arc::clone(&handle), out_ep }),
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
            match self.handle.write_bulk(self.out_ep, rest, Duration::from_secs(5)) {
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
            let _ = self.tx.send(DeviceIdent {
                vid: desc.vendor_id(),
                pid: desc.product_id(),
                bus: device.bus_number(),
                address: device.address(),
            });
        }
    }
}

/// Register VID/PID-filtered hotplug callbacks (§5: "hotplug via rusb context
/// hotplug"). Arrivals/departures surface on the returned receiver; already-connected
/// matching devices are reported immediately (LIBUSB_HOTPLUG_ENUMERATE). H4 consumes
/// this for failover/reconnect.
#[cfg(feature = "usb")]
pub fn spawn_hotplug_monitor(
    vid: u16,
    pid: u16,
) -> Result<(HotplugMonitor, tokio::sync::mpsc::UnboundedReceiver<DeviceIdent>), TransportError> {
    use rusb::UsbContext as _;
    let ctx = rusb::Context::new().map_err(io_err)?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<DeviceIdent>();
    let mut builder = rusb::HotplugBuilder::new();
    builder.vendor_id(vid).product_id(pid).enumerate(true);
    let registration = builder
        .register(&ctx, Box::new(IdentForwarder { tx: tx.clone() }))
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