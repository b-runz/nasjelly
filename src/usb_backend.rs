//! `UsbAppliance` playback backend (step H3b): the appliance as a transcode
//! backend feeding the **same HLS machinery as the local ffmpeg path** (§5:
//! "output stream is fed into the same HLS/fMP4 machinery as local transcodes,
//! so client-side behavior is unchanged").
//!
//! # Conformance with the local path
//!
//! The local backend ([`crate::hls::Transcoder`]) turns a source file into
//! MPEG-TS segments with `ffmpeg -f segment -segment_format mpegts …%d.ts` plus
//! a csv segment list, and answers `segment(n) -> PathBuf`. This backend does
//! exactly the same, with one difference in where the transcoded bytes come
//! from: the appliance's DATA_OUT stream (fragmented Matroska today — the
//! daemon's ffmpeg engine muxes `-f matroska pipe:1`) is piped through a local
//! *remux-only* ffmpeg (`-c copy`) into the identical segment contract. Clients
//! (Roku HLS, VLC, the G4 harness) therefore see the same playlist/segment
//! structure as a local transcode; the heavy video transcode happens on the
//! appliance's V4L2 codecs instead of the NAS CPU. Segment *timing* notes: the
//! playlist is planned from the source's keyframes (shared with the local path)
//! while actual cuts land on the appliance encoder's GOP boundaries — EXTINF is
//! advisory for HLS players and both paths live with that.
//!
//! # Seek strategy (finalised H3a/H3b decision)
//!
//! v1 daemons advertise `features.seek = false` (SEEK frames accepted-and-logged
//! only), while §11.7 requires ±10-minute jump recovery during the field test.
//! Chosen strategy: **reopen-based seek for file-backed sources** —
//!
//! 1. tear the current session down with the *synchronous* CTRL `close` exchange
//!    (see [`crate::usb_dev::Session::close`] — v1 responses carry no correlation
//!    ids, so the lane must be quiesced before the successor `open`),
//! 2. compute a sane byte offset near the requested timestamp
//!    ([`estimate_byte_offset`]: linear scale by `size × t / duration` — an
//!    approximation whose error is bounded by the container's bitrate variance;
//!    Matroska Cues give exact *times*, but mapping them to absolute file
//!    offsets needs cluster scanning we deliberately skip on the NAS),
//! 3. re-open the appliance at that position: the feeder re-sends a short header
//!    **preamble** ([`SEEK_PREAMBLE_BYTES`]) first so the device-side demuxer can
//!    parse mid-stream Matroska, then resumes at the target offset
//!    ([`feed_plan`]); decoding glitches until the next keyframe are expected and
//!    self-heal,
//! 4. resume streaming from there.
//!
//! G4's "must recover" is satisfied at the PLAYER level: a jump lands within the
//! approximation error of the requested time and playback continues. What the
//! appliance cannot do (yet): sample-accurate seeks, backward seeks without a
//! full reopen, and seeking while another client watches (v1 single session).
//! If a reopen proves infeasible at runtime (appliance gone, engine refuses),
//! the caller's `fallback_local` policy takes over — local transcode or direct
//! play — and the device is marked DEGRADED (step H4 owns that enforcement; the
//! hooks are here).
//!
//! When a future daemon advertises `features.seek = true`, the SEEK send-path
//! ([`crate::usb_dev::Session::seek`], payload `{"pos":u64}`) replaces steps 1–3
//! without any player-visible change.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::config::UsbDevice;
use crate::hls;
use crate::probe::{MediaInfo, Stream};
use crate::usb_ctrl::{self, Negotiated};
use crate::usb_dev::{self, Appliance, CodecProfile, DeviceStatus, Session, TransferParams};

/// Header bytes re-sent before a resume-at-offset so the device-side demuxer can
/// parse mid-stream Matroska (EBML header + Tracks live in the first KBs of any
/// realistic file). Harmless for self-synchronising containers (MPEG-TS).
pub const SEEK_PREAMBLE_BYTES: u64 = 512 * 1024;
/// Source chunk size pushed per `Session::write` (internally split into ≤64 KiB
/// credit-gated DATA_IN frames).
const FEED_CHUNK: usize = 256 * 1024;
/// How long a segment request waits for the running job before giving up
/// (mirrors `hls::WAIT_SECS`).
const WAIT_SECS: u64 = 60;
/// A job nobody asked anything of for this long is stopped and cleaned up
/// (mirrors `hls::IDLE_SECS`).
const IDLE_SECS: u64 = 90;
/// Segments ahead of the live frontier that a request may still chase without a
/// reopen; beyond that (or *behind* the frontier — a linear stream cannot rewind)
/// the job restarts at the requested position.
const REOPEN_AHEAD: usize = 2;

// ---------------------------------------------------------------------------
// Pure helpers (unit-tested without any transport or ffmpeg)
// ---------------------------------------------------------------------------

/// Approximate source byte offset for a timestamp: linear scale by
/// `size × t / duration`, clamped to `[0, size]`.
///
/// Approximation error: real containers are variable-bitrate, so the landing
/// point can drift from the exact frame by however much the average bitrate
/// differs around `t` (tens of MB on mixed-content films). The reopen-seek
/// design accepts this: the device-side demuxer resynchronises at the next
/// keyframe, which is exactly the §11.7 "recover within the jump tolerance"
/// behaviour. Exact Cue→offset mapping is deliberately not worth a NAS-side
/// cluster scan for v1.
pub fn estimate_byte_offset(size: u64, duration_secs: f64, t_secs: f64) -> u64 {
    if size == 0 || !(duration_secs > 0.0) {
        return 0;
    }
    let frac = (t_secs / duration_secs).clamp(0.0, 1.0);
    (size as f64 * frac) as u64
}

/// Where to feed from after reopening for a byte-offset seek.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedPlan {
    /// `(from, to)` header range to re-send first, when resuming mid-file.
    pub preamble: Option<(u64, u64)>,
    /// Offset to continue feeding from after the preamble (or instead of it).
    pub resume_at: u64,
}

/// Build the feed plan for targeting `target` bytes into a `size`-byte file.
/// Targets inside the preamble window simply feed from the start (the header is
/// intact and the redundancy is tiny); larger targets get the preamble/skip plan.
pub fn feed_plan(size: u64, target: u64, preamble_bytes: u64) -> FeedPlan {
    let target = target.min(size);
    if target == 0 || target <= preamble_bytes {
        FeedPlan {
            preamble: None,
            resume_at: 0,
        }
    } else {
        FeedPlan {
            preamble: Some((0, preamble_bytes.min(size))),
            resume_at: target,
        }
    }
}

/// ffmpeg arguments turning the appliance's fragmented-Matroska DATA_OUT into
/// HLS/MPEG-TS segments — the same `-f segment -segment_format mpegts` contract
/// the local remux path uses ([`hls::job_args`]), csv segment list included, so
/// [`hls::finished_segments`] parses our list verbatim. `start_number` places a
/// reopened run back onto the source timeline's segment numbering.
pub fn repack_args(dir: &Path, start_number: usize) -> Vec<String> {
    vec![
        "-nostdin".into(),
        "-v".into(),
        "error".into(),
        "-f".into(),
        "matroska".into(),
        "-i".into(),
        "pipe:0".into(),
        "-c".into(),
        "copy".into(),
        "-map".into(),
        "0".into(),
        "-sn".into(),
        "-dn".into(),
        "-f".into(),
        "segment".into(),
        "-segment_format".into(),
        "mpegts".into(),
        "-segment_time".into(),
        format!("{:.3}", hls::TARGET_SEGMENT_SECS),
        "-segment_start_number".into(),
        start_number.to_string(),
        "-segment_list".into(),
        dir.join("list.csv").to_string_lossy().into_owned(),
        "-segment_list_type".into(),
        "csv".into(),
        dir.join("%d.ts").to_string_lossy().into_owned(),
    ]
}

/// What `segment(n)` should do next — the decision core of the state machine,
/// extracted so it is testable without threads, devices or ffmpeg. Mirrors the
/// local `Transcoder::segment` semantics (serve from cache, chase nearby
/// segments on the running job, restart for far/backward ones, fail when the
/// producer died without delivering).
#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    /// Segment file `n` is ready.
    Serve(PathBuf),
    /// The running job is producing it; keep waiting.
    KeepWaiting,
    /// Tear down and restart at segment `n` (different job, backward jump, or
    /// too far ahead for the linear stream).
    Restart,
    /// The producer ended without delivering `n`; surface to the caller so the
    /// `fallback_local` policy (H4) can take over.
    Fail(String),
}

pub fn next_action(
    same_job: bool,
    first: usize,
    produced_max: Option<usize>,
    repack_alive: bool,
    n: usize,
    dir: &Path,
) -> Action {
    if !same_job {
        return Action::Restart;
    }
    let Some(produced) = produced_max else {
        // No csv yet — nothing has been recorded. A segment behind the run's
        // start cannot exist (a linear stream cannot rewind); an ahead one is
        // simply being produced (or the producer already died trying).
        if n < first {
            return Action::Restart;
        }
        return if repack_alive {
            Action::KeepWaiting
        } else {
            Action::Fail(format!(
                "repack ended without producing any segment (want {n})"
            ))
        };
    };
    if produced >= n {
        return Action::Serve(dir.join(format!("{n}.ts")));
    }
    let soon = n >= first && n <= produced.saturating_add(REOPEN_AHEAD);
    if !soon {
        return Action::Restart; // too far ahead (linear stream) — reopen at n
    }
    if !repack_alive {
        return Action::Fail(format!("repack ended without producing segment {n}"));
    }
    Action::KeepWaiting
}

// ---------------------------------------------------------------------------
// The live segmenting job
// ---------------------------------------------------------------------------

/// One running appliance→HLS conversion, keyed like [`hls::JobSpec`] keys the
/// local jobs (a different key replaces the job).
struct LiveJob {
    key: String,
    dir: PathBuf,
    /// Segment number the current run produces from.
    first: usize,
    last_request: Instant,
    /// Set to unwind the feeder cooperatively.
    cancel: Arc<AtomicBool>,
    /// False once the repack child finished (clean end or crash): drives
    /// [`next_action`]'s producer-death detection.
    producer_done: Arc<AtomicBool>,
    /// The appliance session lives here so `stop` can run the *synchronous*
    /// close exchange before any successor `open` (resp-correlation discipline).
    session: Arc<tokio::sync::Mutex<Option<Session>>>,
    feeder: tokio::task::JoinHandle<()>,
    pump: tokio::task::JoinHandle<()>,
}

impl LiveJob {
    fn produced(&self) -> Option<usize> {
        std::fs::read_to_string(self.dir.join("list.csv"))
            .ok()
            .and_then(|s| hls::finished_segments(&s).into_iter().max())
    }

    fn alive(&self) -> bool {
        !self.producer_done.load(Ordering::Acquire)
    }
}

/// The local remux child consuming the appliance output on `pipe:0`.
struct Repack {
    child: tokio::process::Child,
    stdin: Option<tokio::process::ChildStdin>,
}

impl Repack {
    fn spawn(ffmpeg: &str, dir: &Path, start_number: usize) -> Result<Repack, String> {
        let mut child = tokio::process::Command::new(ffmpeg)
            .args(repack_args(dir, start_number))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot start repack ffmpeg: {e}"))?;
        let stdin = child.stdin.take().ok_or("repack ffmpeg exposed no stdin")?;
        Ok(Repack {
            child,
            stdin: Some(stdin),
        })
    }

    async fn feed(&mut self, bytes: &[u8]) -> Result<(), String> {
        use tokio::io::AsyncWriteExt;
        match self.stdin.as_mut() {
            Some(w) => w
                .write_all(bytes)
                .await
                .map_err(|e| format!("repack stdin: {e}")),
            None => Err("repack stdin already closed".into()),
        }
    }

    /// Close stdin (EOF for ffmpeg → it finalises the segment list) and reap.
    async fn finish(mut self) {
        drop(self.stdin.take());
        match self.child.wait().await {
            Ok(s) if s.success() => {}
            Ok(s) => eprintln!("warning: usb repack ffmpeg exited with {s}"),
            Err(e) => eprintln!("warning: usb repack ffmpeg wait failed: {e}"),
        }
    }

    fn kill(&mut self) {
        let _ = self.child.start_kill();
    }
}

/// Push the source file into the appliance session per [`FeedPlan`], then
/// signal end-of-data. Runs until cancelled, EOF, or a session error.
async fn feed_source(
    path: PathBuf,
    plan: FeedPlan,
    session: Arc<tokio::sync::Mutex<Option<Session>>>,
    cancel: Arc<AtomicBool>,
) {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            eprintln!("usb feed: cannot open {}: {e}", path.display());
            return;
        }
    };
    let mut buf = vec![0u8; FEED_CHUNK];
    // Preamble phase (header re-send before a mid-file resume).
    if let Some((from, to)) = plan.preamble {
        let mut sent = from;
        let mut preamble_ok = file.seek(std::io::SeekFrom::Start(from)).await.is_ok();
        while preamble_ok && sent < to && !cancel.load(Ordering::Relaxed) {
            buf.clear();
            buf.resize(FEED_CHUNK.min((to - sent) as usize), 0);
            match file.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => {
                    buf.truncate(n);
                    if write_session(&session, &buf).await.is_err() {
                        preamble_ok = false;
                        break;
                    }
                    sent += n as u64;
                }
                Err(e) => {
                    eprintln!("usb feed: preamble read failed: {e}");
                    preamble_ok = false;
                    break;
                }
            }
        }
        if !preamble_ok || cancel.load(Ordering::Relaxed) {
            return;
        }
    }
    // Main phase from the resume offset.
    if file
        .seek(std::io::SeekFrom::Start(plan.resume_at))
        .await
        .is_err()
    {
        eprintln!("usb feed: resume seek failed");
        return;
    }
    loop {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        buf.clear();
        buf.resize(FEED_CHUNK, 0);
        let n = match file.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                eprintln!("usb feed: read failed: {e}");
                return;
            }
        };
        buf.truncate(n);
        if let Err(e) = write_session(&session, &buf).await {
            // Credit starvation (Timeout), link loss (Disconnected) or a protocol
            // refusal: the H4 failover policy consumes these via the segment()
            // error path; log the cue and stop feeding.
            eprintln!("usb feed: session write failed: {e}");
            return;
        }
    }
    // Clean EOF: tell the device we're done (EOD → engine finalises → its EOD
    // closes the output stream). The teardown CLOSE stays with `stop`/Drop.
    let mut guard = session.lock().await;
    if let Some(s) = guard.as_mut() {
        if let Err(e) = s.finish().await {
            eprintln!("usb feed: finish failed: {e}");
        }
    }
}

/// Lock-and-write helper: `None` means `stop` already stole the session for
/// teardown — treat that as cancellation, never a panic.
async fn write_session(
    session: &Arc<tokio::sync::Mutex<Option<Session>>>,
    buf: &[u8],
) -> Result<(), usb_dev::TransportError> {
    let mut guard = session.lock().await;
    match guard.as_mut() {
        Some(s) => s.write(buf).await,
        None => Err(usb_dev::TransportError::Disconnected),
    }
}

/// Pump appliance DATA_OUT into the repack child until the stream ends (device
/// EOD, link loss or task abort), then let ffmpeg finalise the segments.
async fn pump_output(
    app: Arc<Appliance>,
    mut os: usb_dev::OutputStream,
    repack: Repack,
    producer_done: Arc<AtomicBool>,
) {
    let mut repack = repack;
    while let Some(chunk) = os.recv().await {
        if let Err(e) = repack.feed(&chunk).await {
            eprintln!("usb pump: {e}");
            break;
        }
    }
    repack.finish().await;
    producer_done.store(true, Ordering::Release);
    if app.is_disconnected() {
        // G5 cue: the output died with the link — degraded marking + H4 policy.
        app.mark_degraded("transcode stream ended with the appliance link lost".into());
    }
}

// ---------------------------------------------------------------------------
// Job-spec + backend
// ---------------------------------------------------------------------------

/// Everything `segment()` needs for one playable item (built by the API layer
/// from the prober + [`usb_ctrl::negotiate`] outcome).
pub struct UsbJob<'a> {
    /// Identifies the output; a different key replaces the running job (same
    /// convention as [`hls::JobSpec`]).
    pub key: String,
    pub path: &'a Path,
    /// Source file size (for offset estimation).
    pub size: u64,
    pub duration_secs: f64,
    /// Segment plan — the *same* list the playlist route serves.
    pub segments: &'a [(f64, f64)],
    /// Pre-negotiated (clamped, refusals already excluded) open profile.
    pub profile: CodecProfile,
}

/// The appliance-side counterpart of [`hls::Transcoder`]: one Roku watching one
/// thing, segment-by-segment, with reopen-based seeking (module docs).
pub struct UsbBackend {
    app: Arc<Appliance>,
    ffmpeg: String,
    base: PathBuf,
    job: Arc<tokio::sync::Mutex<Option<LiveJob>>>,
}

impl UsbBackend {
    pub fn new(app: Arc<Appliance>, ffmpeg: String, base: PathBuf) -> UsbBackend {
        let _ = std::fs::remove_dir_all(&base); // segments left behind by a previous run
        let b = UsbBackend {
            app,
            ffmpeg,
            base,
            job: Arc::new(tokio::sync::Mutex::new(None)),
        };
        tokio::spawn(Self::housekeeping(Arc::clone(&b.job)));
        b
    }

    pub fn appliance(&self) -> Arc<Appliance> {
        Arc::clone(&self.app)
    }

    /// Sibling of the local housekeeping: stops jobs nobody watches. (No
    /// SIGSTOP pacing needed here — credit gating already bounds how far the
    /// appliance runs ahead, and the device ring absorbs the burst.)
    async fn housekeeping(job: Arc<tokio::sync::Mutex<Option<LiveJob>>>) {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut guard = job.lock().await;
            let idle = guard
                .as_ref()
                .map(|j| j.last_request.elapsed() > Duration::from_secs(IDLE_SECS))
                .unwrap_or(false);
            if idle {
                if let Some(mut j) = guard.take() {
                    println!("usb-transcode: stopping idle job {}", j.key);
                    Self::stop_job(&mut j).await;
                }
            }
        }
    }

    /// Deterministic teardown: cancel the feeder, run the synchronous session
    /// close (control lane quiesced before any successor `open`), abort the
    /// pump (its `kill_on_drop` child dies with it), remove the working dir.
    async fn stop_job(j: &mut LiveJob) {
        j.cancel.store(true, Ordering::Release);
        // The session mutex is the hand-off point: whoever gets it first wins —
        // the feeder's in-flight write finishes (bounded by one chunk's credit
        // wait) or finds the slot empty and exits.
        if let Some(mut s) = j.session.lock().await.take() {
            let _ = s.close().await; // synchronous exchange; tolerates failure
        }
        j.feeder.abort();
        j.pump.abort();
        let _ = std::fs::remove_dir_all(&j.dir);
    }

    /// Open a fresh run producing from segment `first` and wire the tasks.
    async fn start(&self, spec: &UsbJob<'_>, first: usize) -> Result<(), String> {
        let dir = self
            .base
            .join(format!("{}-{first}", crate::library::hash_id(&spec.key)));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

        // Reopen-seek positioning: approximate byte offset for this segment's
        // start, then the preamble/resume plan (module docs "Seek strategy").
        let start_t = spec.segments.get(first).map(|(s, _)| *s).unwrap_or(0.0);
        let offset = estimate_byte_offset(spec.size, spec.duration_secs, start_t);
        let plan = feed_plan(spec.size, offset, SEEK_PREAMBLE_BYTES);

        println!(
            "usb-transcode: {} from segment {first} (offset ~{offset}, preamble {})",
            spec.path.display(),
            plan.preamble.is_some()
        );

        let path = spec.path.to_path_buf();
        let mut session = match self
            .app
            .open_source(&path.to_string_lossy(), &spec.profile)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                if matches!(e, usb_dev::TransportError::Disconnected) {
                    self.app
                        .mark_degraded(format!("open failed with link loss: {e}"));
                }
                return Err(format!("appliance open failed: {e}"));
            }
        };
        let os = session.output_stream();
        let cancel = Arc::new(AtomicBool::new(false));
        let producer_done = Arc::new(AtomicBool::new(false));
        let slot = Arc::new(tokio::sync::Mutex::new(Some(session)));
        let repack = Repack::spawn(&self.ffmpeg, &dir, first)?;
        let feeder = tokio::spawn(feed_source(
            path,
            plan,
            Arc::clone(&slot),
            Arc::clone(&cancel),
        ));
        let pump = tokio::spawn(pump_output(
            Arc::clone(&self.app),
            os,
            repack,
            Arc::clone(&producer_done),
        ));
        let job = LiveJob {
            key: spec.key.clone(),
            dir,
            first,
            last_request: Instant::now(),
            cancel,
            producer_done,
            session: slot,
            feeder,
            pump,
        };
        *self.job.lock().await = Some(job);
        Ok(())
    }

    /// Path of finished segment `n`, starting or restarting the job as needed —
    /// the appliance-side answer to [`hls::Transcoder::segment`].
    pub async fn segment(&self, spec: &UsbJob<'_>, n: usize) -> Result<PathBuf, String> {
        if n >= spec.segments.len() {
            return Err(format!("no segment {n}"));
        }
        let deadline = Instant::now() + Duration::from_secs(WAIT_SECS);
        loop {
            // Decision phase: under the job lock only — teardown/startup run
            // *outside* it (start re-locks; holding across would self-deadlock).
            let mut old_job: Option<LiveJob> = None;
            let mut restart = false;
            {
                let mut guard = self.job.lock().await;
                let mut failure: Option<String> = None;
                if let Some(j) = guard.as_mut() {
                    if j.key == spec.key {
                        j.last_request = Instant::now();
                        let produced = j.produced();
                        match next_action(true, j.first, produced, j.alive(), n, &j.dir) {
                            Action::Serve(p) if p.exists() => {
                                // drop segments the client has moved past
                                if let Some(max) = produced {
                                    for old in (j.first..max).filter(|&s| s + 3 < n) {
                                        let _ =
                                            std::fs::remove_file(j.dir.join(format!("{old}.ts")));
                                    }
                                }
                                return Ok(p);
                            }
                            // Stale csv entry (pruned file): fall through to restart.
                            Action::Serve(_) => restart = true,
                            Action::KeepWaiting => {}
                            Action::Restart => restart = true,
                            Action::Fail(msg) => {
                                // Producer died near the frontier: degrade-mark
                                // when the link is involved, then hand the
                                // reason to the caller (H4 fallback decision).
                                if self.app.is_disconnected() {
                                    self.app.mark_degraded(format!(
                                        "job {} died before segment {n}: {msg}",
                                        j.key
                                    ));
                                }
                                failure = Some(msg);
                            }
                        }
                    } else {
                        restart = true; // different key replaces the job
                    }
                } else {
                    restart = true; // no job yet
                }
                if let Some(msg) = failure {
                    return Err(msg);
                }
                if restart {
                    old_job = guard.take();
                }
            }
            if restart {
                // Teardown of a replaced job (if any) then fresh startup — both
                // outside the lock. A brand-new backend has `old_job == None`
                // but still owes the caller a *started* job.
                if let Some(mut old) = old_job {
                    if old.key == spec.key && self.app.is_disconnected() {
                        self.app
                            .mark_degraded(format!("job {} replaced after link loss", old.key));
                    }
                    Self::stop_job(&mut old).await;
                }
                self.start(spec, n).await?;
            }
            if Instant::now() > deadline {
                return Err(format!("timed out waiting for segment {n}"));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

// ---------------------------------------------------------------------------
// Tier-1 audio offload (§12.5 P2): video stays local, only audio crosses USB
// ---------------------------------------------------------------------------

/// Local video-copy slice for one segment window (the tier-1 feeder's video
/// side, §12.5). `-ss` lands on the window's keyframe (the shared plan cuts
/// there); output timestamps restart at 0, matching the proven tier-2 window
/// behaviour (per-segment timelines; EXTINF is advisory for HLS players).
pub fn video_slice_args(
    src: &Path,
    video_index: usize,
    t0: f64,
    dur: f64,
    out: &Path,
) -> Vec<String> {
    // -y: §12.6 retries (and re-runs after a half-finished job dir) must not
    // collide with leftovers from the previous attempt — ffmpeg otherwise
    // exits "File already exists" and the retry can never succeed.
    let mut a: Vec<String> = vec!["-nostdin".into(), "-v".into(), "error".into(), "-y".into()];
    if t0 > 0.0 {
        a.extend(["-ss".into(), format!("{t0:.3}")]);
    }
    a.extend([
        "-t".into(),
        format!("{dur:.3}"),
        "-i".into(),
        src.to_string_lossy().into_owned(),
        "-map".into(),
        format!("0:{video_index}"),
        "-c".into(),
        "copy".into(),
        "-an".into(),
        "-f".into(),
        "mpegts".into(),
        out.to_string_lossy().into_owned(),
    ]);
    a
}

/// Audio-only MPEG-TS slice for one window, to stdout (the §12.5 feeder
/// contract — the same slice command the GL1 harness mode uses). Audio frames
/// are standalone (no GOP coupling), so `-ss` is exact here.
pub fn audio_slice_args(src: &Path, audio_index: usize, t0: f64, dur: f64) -> Vec<String> {
    let mut a: Vec<String> = vec!["-nostdin".into(), "-v".into(), "error".into()];
    if t0 > 0.0 {
        a.extend(["-ss".into(), format!("{t0:.3}")]);
    }
    a.extend([
        "-t".into(),
        format!("{dur:.3}"),
        "-i".into(),
        src.to_string_lossy().into_owned(),
        "-map".into(),
        format!("0:{audio_index}"),
        "-c".into(),
        "copy".into(),
        "-f".into(),
        "mpegts".into(),
        "pipe:1".into(),
    ]);
    a
}

/// §12.5 repack variant: local video slice + appliance audio (fragmented
/// Matroska) → one MPEG-TS segment file with the client-facing contract the
/// local path already serves. Design deviation from the plan sketch: per-window
/// synchronous production (one file per segment, cache = file existence)
/// instead of a continuous segmenting repack — exact window boundaries, no csv
/// state machine; the conformance guarantee (shared playlist + `%d.ts` +
/// `segment(n) -> PathBuf`) holds verbatim.
pub fn repack_audio_args(video_ts: &Path, audio_mkv: &Path, out_ts: &Path) -> Vec<String> {
    vec![
        "-nostdin".into(),
        "-v".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        video_ts.to_string_lossy().into_owned(),
        "-i".into(),
        audio_mkv.to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a:0".into(),
        "-sn".into(),
        "-dn".into(),
        "-f".into(),
        "mpegts".into(),
        out_ts.to_string_lossy().into_owned(),
    ]
}

/// Everything `AudioOffload::segment` needs for one playable item (built by
/// the API layer from the playback decision: the tier-1 audio target).
pub struct OffloadJobSpec<'a> {
    /// Identifies the output; a different key replaces the job (same
    /// convention as [`hls::JobSpec`] / [`UsbJob`]).
    pub key: String,
    pub path: &'a Path,
    /// Segment plan — the *same* list the playlist route serves.
    pub segments: &'a [(f64, f64)],
    pub video_index: usize,
    pub audio_index: usize,
    /// Tier-1 audio encode target (§12.4); the daemon validates it before
    /// engine spawn (clean error, session stays IDLE).
    pub audio_codec: String,
    pub audio_channels: u32,
}

struct OffloadJob {
    key: String,
    dir: PathBuf,
    last_request: Instant,
    /// §12.5 per-session metrics (one structured line at retire + rollup).
    windows: usize,
    bytes_in: u64,
    bytes_out: u64,
    started: Instant,
}

/// §12.5 tier-1 execution: per segment window, cut the video slice locally
/// (copy — video bytes never cross USB), transcode ONLY the audio window
/// through the appliance (`video:"copy"` + target), then repack both into the
/// segment file the client already consumes. Windows are produced on demand
/// and cached on disk; a different key replaces the job, and an idle job is
/// retired (summary logged) like the local transcoder's.
pub struct AudioOffload {
    app: Arc<Appliance>,
    ffmpeg: String,
    base: PathBuf,
    /// Serialises window production (the Roku fetches segments ~sequentially;
    /// one job at a time mirrors both existing backends).
    job: tokio::sync::Mutex<Option<OffloadJob>>,
    /// §12.6: after the retry policy exhausts, the job degrades to the local
    /// converter for its remaining ranges (the caller sets this and serves
    /// subsequent segments locally).
    local_only: AtomicBool,
    local_reason: std::sync::Mutex<Option<String>>,
}

impl AudioOffload {
    pub fn new(app: Arc<Appliance>, ffmpeg: String, base: PathBuf) -> AudioOffload {
        let _ = std::fs::remove_dir_all(&base); // stale segments from a previous run
        let _ = std::fs::create_dir_all(&base);
        AudioOffload {
            app,
            ffmpeg,
            base,
            job: tokio::sync::Mutex::new(None),
            local_only: AtomicBool::new(false),
            local_reason: std::sync::Mutex::new(None),
        }
    }

    pub fn appliance(&self) -> Arc<Appliance> {
        Arc::clone(&self.app)
    }

    /// §12.6 degraded marking: set once window failures exhaust the retry.
    pub fn mark_local_only(&self, reason: String) {
        if !self.local_only.swap(true, Ordering::AcqRel) {
            println!("tier1: degrading to local audio transcode ({reason})");
            *self.local_reason.lock().unwrap() = Some(reason);
        }
    }

    pub fn degraded(&self) -> bool {
        self.local_only.load(Ordering::Acquire)
    }

    pub fn degraded_reason(&self) -> Option<String> {
        self.local_reason.lock().unwrap().clone()
    }

    /// Retire a job: §12.5 rollup line + drop the segment cache.
    fn retire(job: &OffloadJob) {
        println!(
            "tier1 metrics: key={} windows={} in={}KiB out={}KiB wall={:.1}s",
            job.key,
            job.windows,
            job.bytes_in / 1024,
            job.bytes_out / 1024,
            job.started.elapsed().as_secs_f64()
        );
        let _ = std::fs::remove_dir_all(&job.dir);
    }

    /// Path of finished segment `n`, producing it on demand (cache hit →
    /// serve). Production is serialised under the job mutex.
    pub async fn segment(&self, spec: &OffloadJobSpec<'_>, n: usize) -> Result<PathBuf, String> {
        if self.degraded() {
            return Err(format!(
                "tier-1 degraded to local ({})",
                self.degraded_reason().unwrap_or_default()
            ));
        }
        let (t0, t1) = *spec
            .segments
            .get(n)
            .ok_or_else(|| format!("no segment {n}"))?;
        let dur = t1 - t0;

        let mut guard = self.job.lock().await;
        // replace-on-key-change / idle reap (mirrors the local transcoder)
        let stale = matches!(
            guard.as_ref(),
            Some(j) if j.key != spec.key || j.last_request.elapsed() > Duration::from_secs(IDLE_SECS)
        );
        if stale {
            let old = guard.take().unwrap();
            Self::retire(&old);
        }
        let job = guard.get_or_insert_with(|| OffloadJob {
            key: spec.key.clone(),
            dir: self.base.join(crate::library::hash_id(&spec.key)),
            last_request: Instant::now(),
            windows: 0,
            bytes_in: 0,
            bytes_out: 0,
            started: Instant::now(),
        });
        job.last_request = Instant::now();
        std::fs::create_dir_all(&job.dir)
            .map_err(|e| format!("cannot create {}: {e}", job.dir.display()))?;

        let out = job.dir.join(format!("{n}.ts"));
        if out.exists() {
            return Ok(out);
        }

        // 1. local video slice (copy — never crosses USB)
        let v = job.dir.join(format!("{n}.v.ts"));
        Self::run_ffmpeg(
            &self.ffmpeg,
            &video_slice_args(spec.path, spec.video_index, t0, dur, &v),
        )
        .await?;

        // 2. appliance audio window (the only USB traffic in tier 1)
        let a = job.dir.join(format!("{n}.a.mkv"));
        let (bytes_in, bytes_out) = self.audio_window(spec, t0, dur, &a).await?;

        // 3. repack video + appliance audio into the segment file — through a
        //    .part name + atomic rename so the exists() cache guard above can
        //    never serve a half-written segment (killed-mid-repack safety).
        let part = job.dir.join(format!("{n}.ts.part"));
        Self::run_ffmpeg(&self.ffmpeg, &repack_audio_args(&v, &a, &part)).await?;
        std::fs::rename(&part, &out)
            .map_err(|e| format!("rename segment {}: {e}", out.display()))?;
        let _ = std::fs::remove_file(&v);
        let _ = std::fs::remove_file(&a);

        job.windows += 1;
        job.bytes_in += bytes_in;
        job.bytes_out += bytes_out;
        println!(
            "tier1: {} window {n} in {} KiB out {} KiB ({:.1}s since start)",
            job.key,
            bytes_in / 1024,
            bytes_out / 1024,
            job.started.elapsed().as_secs_f64()
        );
        Ok(out)
    }

    /// One appliance audio window: open (`video:"copy"` + target), feed the
    /// local audio slice, EOD, drain the Matroska to `out_mkv`, graceful
    /// close. The feed/drain concurrency and close-before-exit discipline
    /// mirror the harness (EOD races and session leaks burned us once).
    async fn audio_window(
        &self,
        spec: &OffloadJobSpec<'_>,
        t0: f64,
        dur: f64,
        out_mkv: &Path,
    ) -> Result<(u64, u64), String> {
        // caps gate at execution time (§12.4): older daemons refuse cleanly
        // here and the caller falls back locally (GL4).
        if let Some(caps) = self.app.caps_snapshot() {
            if !caps.tier1_audio_ready(&spec.audio_codec) {
                return Err(format!(
                    "appliance caps do not advertise tier-1 audio '{}'",
                    spec.audio_codec
                ));
            }
        }
        let profile = CodecProfile {
            video: "copy".into(),
            width: None,
            height: None,
            fps: None,
            video_bitrate_kbps: None,
            audio_codec: Some(spec.audio_codec.clone()),
            audio_channels: Some(spec.audio_channels),
        };
        let mut session = self
            .app
            .open_source(&spec.path.to_string_lossy(), &profile)
            .await
            .map_err(|e| format!("appliance open failed: {e}"))?;

        let mut out = session.output_stream();
        let drain_path = out_mkv.to_path_buf();
        let drain = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let mut file = match tokio::fs::File::create(&drain_path).await {
                Ok(f) => f,
                Err(e) => return Err(format!("create {}: {e}", drain_path.display())),
            };
            let mut n = 0u64;
            while let Some(chunk) = out.recv().await {
                n += chunk.len() as u64;
                if let Err(e) = file.write_all(&chunk).await {
                    return Err(format!("write {}: {e}", drain_path.display()));
                }
            }
            Ok(n)
        });

        let mut child = tokio::process::Command::new(&self.ffmpeg)
            .args(audio_slice_args(spec.path, spec.audio_index, t0, dur))
            .stdout(std::process::Stdio::piped())
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("cannot spawn audio slice ({}): {e}", self.ffmpeg))?;
        let mut pipe = child.stdout.take().expect("stdout was piped");

        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; 256 * 1024];
        let mut sent = 0u64;
        let mut feed_err = None;
        loop {
            match pipe.read(&mut buf).await {
                Ok(0) => break,
                Ok(k) => {
                    if let Err(e) = session.write(&buf[..k]).await {
                        feed_err = Some(format!("write: {e}"));
                        break;
                    }
                    sent += k as u64;
                }
                Err(e) => {
                    feed_err = Some(format!("slice read: {e}"));
                    break;
                }
            }
        }

        let result = if let Some(e) = feed_err {
            Err(e)
        } else {
            if let Err(e) = session.finish().await {
                eprintln!("tier1: finish failed: {e}");
            }
            match tokio::time::timeout(Duration::from_secs(30), drain).await {
                Ok(Ok(Ok(n))) => Ok(n),
                Ok(Ok(Err(e))) => Err(e),
                _ => Err("audio drain timed out".into()),
            }
        };

        // graceful close BEFORE returning (session-leak discipline; tolerates
        // failure — the daemon reaps on link loss anyway)
        if let Err(e) = session.close().await {
            eprintln!("tier1: close failed (device session may leak): {e}");
        }
        let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        result.map(|received| (sent, received))
    }

    async fn run_ffmpeg(bin: &str, args: &[String]) -> Result<(), String> {
        let out = tokio::process::Command::new(bin)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| format!("cannot run {bin}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{bin} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }
}

// ---------------------------------------------------------------------------
// Manager: lazy connection, negotiation entry point, status surface
// ---------------------------------------------------------------------------

/// Owns the appliance connection lifecycle and exposes the operations the
/// playback pipeline needs: candidate checks, profile negotiation for an item,
/// and segment production. Built only when `[usb_device] enable = true`; every
/// method degrades gracefully when the appliance is absent (callers then use
/// the unchanged local paths).
pub struct UsbManager {
    cfg: UsbDevice,
    ffmpeg: String,
    base: PathBuf,
    state: tokio::sync::Mutex<State>,
}

struct State {
    backend: Option<Arc<UsbBackend>>,
    /// Tier-1 audio-offload backend (§12.5 P2), built lazily from the same
    /// appliance connection.
    offload: Option<Arc<AudioOffload>>,
    /// Degraded marking mirrored for surfaces that exist before/without a
    /// connection (H4's reconnect policy writes this).
    degraded: Option<String>,
}

impl UsbManager {
    pub fn new(cfg: UsbDevice, ffmpeg: String, transcode_base: PathBuf) -> UsbManager {
        UsbManager {
            cfg,
            ffmpeg,
            base: transcode_base,
            state: tokio::sync::Mutex::new(State {
                backend: None,
                offload: None,
                degraded: None,
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enable
    }

    /// Decision-hook candidate: enabled AND physically present (multi-target
    /// scan, vendor-class aware). No connection is established here.
    pub fn candidate(&self) -> Option<usb_dev::Target> {
        if !self.cfg.enable {
            return None;
        }
        usb_dev::appliance_present_any(&self.cfg.targets(), self.cfg.require_vendor_class)
    }

    /// Lazily connect (once) and fetch caps; `None` when the appliance is
    /// absent/unreachable — callers fall back to local paths.
    pub async fn backend(&self) -> Option<Arc<UsbBackend>> {
        if !self.cfg.enable {
            return None;
        }
        let mut state = self.state.lock().await;
        if let Some(b) = &state.backend {
            return Some(Arc::clone(b));
        }
        // Presence gate first: avoids libusb open attempts on every request when
        // no gadget is attached (the common QNAP case).
        if self.candidate().is_none() {
            return None;
        }
        let targets = self.cfg.targets();
        match usb_dev::connect_targets(
            &targets,
            self.cfg.require_vendor_class,
            TransferParams::default(),
        )
        .await
        {
            Ok(app) => {
                let app = Arc::new(app);
                // Caps fetch at connect time (H3a rule 1); failure marks the
                // device degraded inside refresh_caps but does not block use.
                let _ = app.refresh_caps().await;
                let cap = app
                    .caps_snapshot()
                    .map(|c| c.limits.max_sessions)
                    .unwrap_or(usize::MAX);
                app.set_max_sessions(self.cfg.max_sessions.min(cap));
                let backend = Arc::new(UsbBackend::new(
                    Arc::clone(&app),
                    self.ffmpeg.clone(),
                    self.base.join("nasjelly-usb-hls"),
                ));
                state.backend = Some(Arc::clone(&backend));
                Some(backend)
            }
            Err(e) => {
                println!("usb appliance: cannot connect: {e}");
                None
            }
        }
    }

    /// The connected appliance, if any (test harnesses, H4 supervisor).
    pub async fn appliance(&self) -> Option<Arc<Appliance>> {
        self.backend().await.map(|b| b.appliance())
    }

    /// Tier-1 audio-offload backend (§12.5 P2), built lazily from the same
    /// appliance connection. `None` when disabled/absent — callers then serve
    /// tier 1 through the local converter (the GL4 path).
    pub async fn offload(&self) -> Option<Arc<AudioOffload>> {
        if !self.cfg.enable {
            return None;
        }
        {
            let state = self.state.lock().await;
            if let Some(o) = &state.offload {
                return Some(Arc::clone(o));
            }
        }
        let backend = self.backend().await?;
        let mut state = self.state.lock().await;
        if let Some(o) = &state.offload {
            // another caller won the race
            return Some(Arc::clone(o));
        }
        let o = Arc::new(AudioOffload::new(
            backend.appliance(),
            self.ffmpeg.clone(),
            self.base.join("nasjelly-tier1"),
        ));
        state.offload = Some(Arc::clone(&o));
        Some(o)
    }

    /// Negotiate an item against the appliance caps (retrying the caps fetch
    /// once if the cache is empty). `Err(reasons)` ⇒ the appliance must not
    /// take this item; callers use the local path and log the reasons.
    pub async fn negotiate(
        &self,
        info: &MediaInfo,
        audio: Option<&Stream>,
    ) -> Result<Negotiated, Vec<String>> {
        let Some(app) = self.appliance().await else {
            return Err(vec!["appliance not connected".into()]);
        };
        let caps = match app.caps_snapshot() {
            Some(c) => Some(c),
            None => app.refresh_caps().await.ok(), // one retry; degraded marking inside
        };
        usb_ctrl::negotiate(info, audio, caps.as_deref())
    }

    /// Produce segment `n` through the appliance pipeline.
    pub async fn segment(&self, spec: &UsbJob<'_>, n: usize) -> Result<PathBuf, String> {
        let backend = self.backend().await.ok_or("appliance not connected")?;
        backend.segment(spec, n).await
    }

    /// Status line for `/system/info/public`, logs and the test harness.
    pub async fn status_line(&self) -> String {
        if let Some(app) = self.appliance().await {
            let s: DeviceStatus = app.status();
            let mut line = format!("connected={}", s.connected);
            if let Some(d) = &s.degraded {
                line.push_str(&format!(" DEGRADED({d})"));
            }
            if let Some(c) = &s.caps {
                line.push_str(&format!(" {}", c.summary()));
            }
            line
        } else {
            let degraded = self.state.lock().await.degraded.clone();
            match degraded {
                Some(d) => format!("absent DEGRADED({d})"),
                None => "absent".to_string(),
            }
        }
    }

    /// H4 hook: record/clear a manager-level degraded marking (surfaced by
    /// [`UsbManager::status_line`] even when no connection exists).
    pub async fn set_degraded(&self, reason: Option<String>) {
        self.state.lock().await.degraded = reason;
    }
}
// ---------------------------------------------------------------------------
// Tests (hardware-free; the full-pipeline test additionally needs ffmpeg and
// skips gracefully without it — same pattern as mkv.rs)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use nasjelly_tc_proto::frame::FrameType;

    #[test]
    fn estimates_offsets_linearly_and_clamps() {
        assert_eq!(estimate_byte_offset(1000, 100.0, 0.0), 0);
        assert_eq!(estimate_byte_offset(1000, 100.0, 50.0), 500);
        assert_eq!(estimate_byte_offset(1000, 100.0, -5.0), 0); // clamped low
        assert_eq!(estimate_byte_offset(1000, 100.0, 500.0), 1000); // clamped high
        assert_eq!(estimate_byte_offset(0, 100.0, 50.0), 0);
        assert_eq!(estimate_byte_offset(1000, 0.0, 50.0), 0); // no duration ⇒ no guess
    }

    #[test]
    fn feed_plans_cover_preamble_and_small_targets() {
        // target inside the preamble window: just feed from the start
        assert_eq!(
            feed_plan(10_000, 0, 512),
            FeedPlan {
                preamble: None,
                resume_at: 0
            }
        );
        assert_eq!(
            feed_plan(10_000, 300, 512),
            FeedPlan {
                preamble: None,
                resume_at: 0
            }
        );
        // mid-file target: header first, then resume at the target
        assert_eq!(
            feed_plan(10_000, 6_000, 512),
            FeedPlan {
                preamble: Some((0, 512)),
                resume_at: 6_000
            }
        );
        // target past EOF clamps to the file end; a clamped target inside the
        // preamble window just feeds from the start (whole tiny file)
        assert_eq!(
            feed_plan(100, 5_000, 512),
            FeedPlan {
                preamble: None,
                resume_at: 0
            }
        );
        assert_eq!(
            feed_plan(300, 250, 512),
            FeedPlan {
                preamble: None,
                resume_at: 0
            }
        );
    }

    #[test]
    fn repack_args_mirror_the_local_segment_contract() {
        let a = repack_args(Path::new("/t/dir"), 3);
        let s = a.join(" ");
        assert!(s.contains("-f matroska -i pipe:0"), "{s}");
        assert!(s.contains("-c copy"), "{s}");
        assert!(s.contains("-f segment -segment_format mpegts"), "{s}");
        assert!(
            s.contains(&format!("-segment_time {:.3}", hls::TARGET_SEGMENT_SECS)),
            "{s}"
        );
        assert!(s.contains("-segment_start_number 3"), "{s}");
        assert!(s.ends_with("-segment_list_type csv /t/dir/%d.ts"), "{s}");
        assert!(s.contains("-segment_list /t/dir/list.csv"), "{s}");
        // the csv format is the one hls::finished_segments parses
        assert!(hls::finished_segments("3.ts,0.0,6.0\n").is_empty() == false);
    }

    #[test]
    fn tier1_slice_and_repack_args() {
        // video slice: copy + no audio, window-bounded, seek only when t0 > 0
        let a = video_slice_args(Path::new("/s.mkv"), 0, 0.0, 6.0, Path::new("/d/0.v.ts"));
        let s = a.join(" ");
        assert!(s.contains("-c copy"), "{s}");
        assert!(s.contains("-an"), "{s}");
        assert!(s.contains(" -y "), "retry-safe overwrite missing: {s}");
        assert!(!s.contains("-ss"), "{s}"); // t0 = 0: no seek
        assert!(s.contains("-t 6.000"), "{s}");
        assert!(s.ends_with("/d/0.v.ts"), "{s}");
        let a2 = video_slice_args(Path::new("/s.mkv"), 0, 60.0, 6.0, Path::new("/d/10.v.ts"));
        assert!(a2.join(" ").contains("-ss 60.000"));

        // audio slice: to the pipe, maps the audio stream, no -an
        let b = audio_slice_args(Path::new("/s.mkv"), 1, 60.0, 6.0);
        let bs = b.join(" ");
        assert!(bs.contains("pipe:1"), "{bs}");
        assert!(bs.contains("-map 0:1"), "{bs}");
        assert!(!bs.contains("-an"), "{bs}");
        assert!(bs.contains("-ss 60.000 -t 6.000"), "{bs}");

        // repack: two inputs, video from 0, audio from 1, no subs/data
        let r = repack_audio_args(
            Path::new("/d/v.ts"),
            Path::new("/d/a.mkv"),
            Path::new("/d/o.ts"),
        );
        let rs = r.join(" ");
        assert!(rs.contains("-i /d/v.ts -i /d/a.mkv"), "{rs}");
        assert!(rs.contains(" -y "), "retry-safe overwrite missing: {rs}");
        assert!(rs.contains("-map 0:v:0 -map 1:a:0"), "{rs}");
        assert!(rs.contains("-sn -dn"), "{rs}");
        assert!(rs.ends_with("-f mpegts /d/o.ts"), "{rs}");
    }

    #[test]
    fn next_action_covers_the_state_machine() {
        let dir = Path::new("/t");
        // no job / different job → restart
        assert_eq!(next_action(false, 0, None, true, 0, dir), Action::Restart);
        // produced covers n → serve
        assert_eq!(
            next_action(true, 0, Some(4), true, 3, dir),
            Action::Serve(dir.join("3.ts"))
        );
        // chasing a nearby missing segment on a live job → keep waiting
        assert_eq!(
            next_action(true, 0, Some(2), true, 3, dir),
            Action::KeepWaiting
        );
        assert_eq!(
            next_action(true, 0, Some(2), true, 4, dir),
            Action::KeepWaiting
        ); // produced+REOPEN_AHEAD
        // too far ahead → restart (reopen at n)
        assert_eq!(next_action(true, 0, Some(2), true, 5, dir), Action::Restart);
        // backward jump below the run's start → restart (a linear stream cannot rewind)
        assert_eq!(next_action(true, 4, None, true, 1, dir), Action::Restart);
        // …but a segment the csv already lists is served even below the frontier
        // (stale-csv misses are caught by the existence check in segment())
        assert_eq!(
            next_action(true, 4, Some(6), true, 1, dir),
            Action::Serve(dir.join("1.ts"))
        );
        // producer died without delivering → fail (never an endless wait)
        assert!(matches!(
            next_action(true, 0, Some(2), false, 3, dir),
            Action::Fail(_)
        ));
        // nothing produced yet, live job → keep waiting
        assert_eq!(
            next_action(true, 2, None, true, 2, dir),
            Action::KeepWaiting
        );
    }

    // ----- full pipeline against a loopback fake appliance (needs ffmpeg) -----

    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    /// Echoes DATA_IN → DATA_OUT under a generous ring, answers ctrl commands,
    /// counts opens/closes. Enough of nasjelly-tcd's contract for H3b plumbing.
    struct EchoState {
        opens: AtomicUsize,
        closes: AtomicUsize,
    }

    fn spawn_echo(
        rx: std::sync::mpsc::Receiver<Vec<u8>>,
        tx: std::sync::mpsc::Sender<Vec<u8>>,
        state: Arc<EchoState>,
    ) {
        std::thread::Builder::new()
            .name("nasjelly-echo-daemon".into())
            .spawn(move || {
                use nasjelly_tc_proto::{Encoder, FrameDecoder};
                let mut dec = FrameDecoder::new();
                let mut enc = Encoder::new();
                loop {
                    // STAT ticker keeps the credit ledger alive
                    if let Ok(stat) = enc.push(
                        FrameType::Stat,
                        &nasjelly_tc_proto::flow::StatPayload {
                            free_input_bytes: 4 * 1024 * 1024,
                        }
                        .encode(),
                    ) {
                        if tx.send(stat).is_err() {
                            return;
                        }
                    }
                    match rx.recv_timeout(Duration::from_millis(5)) {
                        Ok(batch) => {
                            dec.feed(&batch);
                            loop {
                                match dec.next_frame() {
                                    Ok(None) => break,
                                    Ok(Some(f)) => match f.ty {
                                        FrameType::CtrlReq => {
                                            let v: serde_json::Value =
                                                serde_json::from_slice(&f.payload)
                                                    .unwrap_or_default();
                                            let resp = match v.get("cmd").and_then(|c| c.as_str()) {
                                                Some("close") => {
                                                    state
                                                        .closes
                                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                                    r#"{"ok":true}"#
                                                }
                                                Some("open") => {
                                                    state
                                                        .opens
                                                        .fetch_add(1, AtomicOrdering::Relaxed);
                                                    r#"{"ok":true,"resp":"opened"}"#
                                                }
                                                _ => r#"{"ok":true}"#,
                                            };
                                            if let Ok(frame) =
                                                enc.push(FrameType::CtrlResp, resp.as_bytes())
                                            {
                                                if tx.send(frame).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        FrameType::DataIn => {
                                            if let Ok(frame) =
                                                enc.push(FrameType::DataOut, &f.payload)
                                            {
                                                if tx.send(frame).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        FrameType::Eod => {
                                            if let Ok(frame) = enc.push(FrameType::Eod, b"") {
                                                let _ = tx.send(frame);
                                            }
                                        }
                                        _ => {}
                                    },
                                    Err(_) => break,
                                }
                            }
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                    }
                }
            })
            .expect("spawn echo daemon");
    }

    struct EchoWrite(std::sync::mpsc::Sender<Vec<u8>>);
    struct EchoRead(std::sync::mpsc::Receiver<Vec<u8>>);

    impl usb_dev::WritePipe for EchoWrite {
        fn write_bulk(&mut self, data: &[u8]) -> Result<(), usb_dev::TransportError> {
            self.0
                .send(data.to_vec())
                .map_err(|_| usb_dev::TransportError::Disconnected)
        }
    }

    impl usb_dev::ReadPipe for EchoRead {
        fn read_bulk(
            &mut self,
            buf: &mut [u8],
            timeout: Duration,
        ) -> Result<usize, usb_dev::TransportError> {
            match self.0.recv_timeout(timeout) {
                Ok(chunk) => {
                    assert!(chunk.len() <= buf.len());
                    buf[..chunk.len()].copy_from_slice(&chunk);
                    Ok(chunk.len())
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    Err(usb_dev::TransportError::Timeout)
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    Err(usb_dev::TransportError::Disconnected)
                }
            }
        }
    }

    fn have_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    fn echo_backend(dir_root: &Path) -> (UsbBackend, Arc<EchoState>) {
        let state = Arc::new(EchoState {
            opens: AtomicUsize::new(0),
            closes: AtomicUsize::new(0),
        });
        let (h2d_tx, h2d_rx) = std::sync::mpsc::channel();
        let (d2h_tx, d2h_rx) = std::sync::mpsc::channel();
        spawn_echo(h2d_rx, d2h_tx, Arc::clone(&state));
        let app = Appliance::connect_with_io(
            Box::new(EchoWrite(h2d_tx)),
            Box::new(EchoRead(d2h_rx)),
            TransferParams {
                open_timeout: Duration::from_secs(5),
                credit_poll: Duration::from_millis(1),
                credit_deadline: Duration::from_secs(30),
                read_poll: Duration::from_millis(10),
                stall_deadline: Duration::from_secs(30),
                write_slice: 4 * 1024,
            },
        );
        let backend = UsbBackend::new(Arc::new(app), "ffmpeg".into(), dir_root.join("seg"));
        (backend, state)
    }

    #[tokio::test]
    async fn appliance_output_feeds_the_hls_segment_contract() {
        if !have_ffmpeg() {
            eprintln!("skipping: no ffmpeg on PATH");
            return;
        }
        let root =
            std::env::temp_dir().join(format!("nasjelly-usb-backend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let src = root.join("sample.mkv");
        // 8 s @ 25 fps, keyframe every second ⇒ segment plan [(0,6),(6,8)]
        let generated = std::process::Command::new("ffmpeg")
            .args([
                "-y",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=25:duration=8",
                "-f",
                "lavfi",
                "-i",
                "sine=duration=8",
                "-c:v",
                "libx264",
                "-g",
                "25",
                "-keyint_min",
                "25",
                "-sc_threshold",
                "0",
                "-c:a",
                "aac",
            ])
            .arg(&src)
            .status();
        match generated {
            Ok(s) if s.success() => {}
            _ => {
                let _ = std::fs::remove_dir_all(&root);
                eprintln!("skipping: ffmpeg cannot generate the sample");
                return;
            }
        }
        let size = std::fs::metadata(&src).unwrap().len();
        let keyframes: Vec<f64> = (0..8).map(|i| i as f64).collect();
        let segs = hls::plan_segments(&keyframes, 8.0, hls::TARGET_SEGMENT_SECS);
        assert_eq!(segs.len(), 2);

        let (backend, echo) = echo_backend(&root);
        let job = UsbJob {
            key: "test:movie".into(),
            path: &src,
            size,
            duration_secs: 8.0,
            segments: &segs,
            profile: CodecProfile {
                video: "h264".into(),
                ..Default::default()
            },
        };
        // Segment 0: start the job, wait for the segmented remux to deliver it.
        let f0 = tokio::time::timeout(Duration::from_secs(90), backend.segment(&job, 0))
            .await
            .expect("segment 0 timed out")
            .expect("segment 0 failed");
        assert!(f0.exists() && std::fs::metadata(&f0).unwrap().len() > 0);
        assert_eq!(f0.file_name().unwrap(), "0.ts");
        // Segment 1 follows on the same job (frontier chase, no restart).
        let opens_before = echo.opens.load(AtomicOrdering::Relaxed);
        let f1 = tokio::time::timeout(Duration::from_secs(90), backend.segment(&job, 1))
            .await
            .expect("segment 1 timed out")
            .expect("segment 1 failed");
        assert!(f1.exists() && std::fs::metadata(&f1).unwrap().len() > 0);
        assert_eq!(
            echo.opens.load(AtomicOrdering::Relaxed),
            opens_before,
            "linear continuation must not reopen"
        );

        // A different job key replaces the running one (fresh appliance session).
        let job2 = UsbJob {
            key: "test:other".into(),
            path: &src,
            size,
            duration_secs: 8.0,
            segments: &segs,
            profile: CodecProfile {
                video: "h264".into(),
                ..Default::default()
            },
        };
        let _ = tokio::time::timeout(Duration::from_secs(90), backend.segment(&job2, 0)).await;
        assert!(
            echo.opens.load(AtomicOrdering::Relaxed) >= opens_before + 1,
            "job replacement must open a fresh appliance session"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn manager_stays_dark_when_disabled_or_absent() {
        // Disabled: zero interaction, exactly like the pre-H3 behaviour.
        let mut cfg = UsbDevice::default();
        cfg.enable = false;
        let m = UsbManager::new(cfg, "ffmpeg".into(), std::env::temp_dir());
        assert!(!m.enabled());
        assert!(m.candidate().is_none());
        assert!(m.backend().await.is_none());
        assert!(m.negotiate(&empty_info(), None).await.is_err());

        // Enabled but no hardware (dev box / --no-default-features builds):
        // still a clean "not connected", never a panic or a hang.
        let mut cfg = UsbDevice::default();
        cfg.enable = true;
        let m = UsbManager::new(cfg, "ffmpeg".into(), std::env::temp_dir());
        // candidate() may legitimately find something on a machine with the
        // gadget attached; what must hold is that negotiation degrades safely.
        let r = m.negotiate(&empty_info(), None).await;
        if m.candidate().is_none() {
            assert!(r.is_err());
        }
    }

    fn empty_info() -> MediaInfo {
        MediaInfo {
            duration_secs: 0.0,
            bit_rate: None,
            size: 0,
            streams: vec![],
        }
    }
}
