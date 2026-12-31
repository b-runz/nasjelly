//! Hardware-free tests for the USB transport (step H1 requirement: everything here
//! runs with no device attached). A loopback fake stands in for the gadget: it parses
//! host frames with the same proto decoder, answers CTRL_REQ, echoes DATA_IN → DATA_OUT
//! under a credit budget, and can be made to stall or die on demand.

use super::*;
use nasjelly_tc_proto::frame::{HEADER_LEN, MAX_PAYLOAD};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

/// Deterministic pseudo-random bytes (no rand crate; fixed seed keeps tests stable).
fn test_content(n: usize) -> Vec<u8> {
    let mut s = 0x1234_5678_ABCD_9EF1u64;
    (0..n)
        .map(|_| {
            s = s
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (s >> 33) as u8
        })
        .collect()
}

fn fast_params() -> TransferParams {
    TransferParams {
        open_timeout: Duration::from_secs(2),
        credit_poll: Duration::from_millis(2),
        credit_deadline: Duration::from_secs(4),
        read_poll: Duration::from_millis(15),
        // Watchdog far above every other test timing; the watchdog test below
        // installs its own short deadline.
        stall_deadline: Duration::from_secs(30),
        write_slice: 4 * 1024,
    }
}

/// Minimal capability report the fake daemon serves (schema per the device README;
/// limits deliberately tighter than the requested profiles so clamping is visible:
/// 1000 kbps / 10 fps ceilings).
const TEST_CAPS: &str = r#"{
  "schema": "nasjelly-tcd/caps@0.1",
  "daemon": {"name":"nasjelly-tcd","version":"0.1.0","proto_version":1},
  "mode": "transcode",
  "transport": {"interface_class":255,"vid_pid_policy":"test","bulk_max_packet":{"fs":64,"hs":512,"ss":1024}},
  "profiles": {
    "decode":[{"codec":"hevc","engine":"v4l2m2m","device":"/dev/video0"},
              {"codec":"h264","engine":"v4l2m2m","device":"/dev/video0"}],
    "encode":[{"codec":"h264","engine":"v4l2m2m","device":"/dev/video1"}],
    "audio_decode":["aac"],"audio_encode":["aac"],"audio_note":"test note"
  },
  "limits": {"max_width":1920,"max_height":1080,"max_fps":10,
             "max_video_bitrate_kbps":1000,"max_sessions":1,
             "input_ring_bytes":1048576,"stat_tick_ms":15},
  "features": {"echo_mode":true,"seek":false,"flush":true,"zlp_auto_append":false}
}"#;

// ---------------------------------------------------------------------------
// Loopback fake appliance
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    capacity: AtomicUsize,
    buffered: AtomicUsize,
    overrun: AtomicBool,
    stall: AtomicBool,
    bad_stat: AtomicBool,
    echo: AtomicBool,
    exit_on_eod: AtomicBool,
    die_after_data_frames: AtomicUsize, // 0 = never
    data_frames: AtomicUsize,
    total_data_in: AtomicUsize,
    eods_seen: AtomicUsize,
    batches: AtomicUsize,
    max_batch: AtomicUsize,
    sizes: Mutex<Vec<usize>>,
    ctrl_reqs: Mutex<Vec<Vec<u8>>>,
    /// H3a fake-daemon extensions:
    closed: AtomicBool, // saw CTRL close
    busy: AtomicBool,              // refuse open with {"ok":false,"error":"busy"}
    reject_caps: AtomicBool,       // answer caps with an error instead of the report
    emit_caps_event: AtomicBool,   // push a capabilities EVENT at startup
    seeks: Mutex<Vec<u64>>,        // SEEK frame payloads seen
    ctrl_cmds: Mutex<Vec<String>>, // every CTRL_REQ `cmd` value, in order
}

impl FakeState {
    fn new(capacity: usize) -> Arc<FakeState> {
        Arc::new(FakeState {
            capacity: AtomicUsize::new(capacity),
            ..Default::default()
        })
    }
    fn max_batch(&self) -> usize {
        self.max_batch.load(AtomicOrdering::Relaxed)
    }
}

/// The daemon side of the loopback: reads host batches, decodes frames, responds.
fn spawn_fake_daemon(
    rx: mpsc::Receiver<Vec<u8>>,
    tx_out: mpsc::Sender<Vec<u8>>,
    state: Arc<FakeState>,
) {
    std::thread::Builder::new()
        .name("nasjelly-fake-tcd".into())
        .spawn(move || {
            let mut dec = FrameDecoder::new();
            let mut dev_enc = Encoder::new(); // device→host sequence space
            let mut tick = 0u64;
            loop {
                // Periodic capabilities EVENT when armed (daemon reality: emitted at
                // link-up; re-pushed periodically so tests can observe re-ingestion).
                if state.emit_caps_event.load(AtomicOrdering::Relaxed) && (tick == 0 || tick % 50 == 0) {
                    let payload =
                        format!(r#"{{"event":"capabilities",{}}}"#, &TEST_CAPS[1..TEST_CAPS.len() - 1]);
                    if let Ok(frame) = dev_enc.push(FrameType::Event, payload.as_bytes()) {
                        if tx_out.send(frame).is_err() {
                            break;
                        }
                    }
                }
                // service the device→host direction every idle slice too
                if !state.stall.load(AtomicOrdering::Relaxed) {
                    let buffered = state.buffered.load(AtomicOrdering::Relaxed);
                    let consume = buffered.min(8192);
                    state.buffered.store(buffered - consume, AtomicOrdering::Relaxed);
                    let free = (state.capacity.load(AtomicOrdering::Relaxed)
                        - state.buffered.load(AtomicOrdering::Relaxed))
                        as u32;
                    if state.bad_stat.load(AtomicOrdering::Relaxed) && tick % 2 == 0 {
                        // alternating malformed STAT (wrong length) to exercise defence
                        if let Ok(bad) = dev_enc.push(FrameType::Stat, &[1, 2, 3]) {
                            if tx_out.send(bad).is_err() {
                                break;
                            }
                        }
                    }
                    if let Ok(stat) = dev_enc.push(FrameType::Stat, &StatPayload { free_input_bytes: free }.encode()) {
                        if tx_out.send(stat).is_err() {
                            break;
                        }
                    }
                }
                tick += 1;

                match rx.recv_timeout(Duration::from_millis(5)) {
                    Ok(batch) => {
                        state.batches.fetch_add(1, AtomicOrdering::Relaxed);
                        state.max_batch.fetch_max(batch.len(), AtomicOrdering::Relaxed);
                        dec.feed(&batch);
                        let mut die = false;
                        loop {
                            match dec.next_frame() {
                                Ok(None) => break,
                                Ok(Some(f)) => match f.ty {
                                    FrameType::CtrlReq => {
                                        let payload = f.payload.to_vec();
                                        state.ctrl_reqs.lock().unwrap_or_else(|e| e.into_inner()).push(payload.clone());
                                        let v: serde_json::Value =
                                            serde_json::from_slice(&payload).unwrap_or_default();
                                        let cmd = v
                                            .get("cmd")
                                            .and_then(|c| c.as_str())
                                            .unwrap_or("")
                                            .to_string();
                                        state.ctrl_cmds.lock().unwrap_or_else(|e| e.into_inner()).push(cmd.clone());
                                        let resp = match cmd.as_str() {
                                            "open" => {
                                                if state.busy.load(AtomicOrdering::Relaxed) {
                                                    r#"{"ok":false,"error":"busy"}"#.to_string()
                                                } else {
                                                    r#"{"ok":true,"resp":"opened"}"#.to_string()
                                                }
                                            }
                                            "close" => {
                                                state.closed.store(true, AtomicOrdering::Relaxed);
                                                r#"{"ok":true}"#.to_string()
                                            }
                                            "ping" => r#"{"ok":true}"#.to_string(),
                                            "caps" => {
                                                if state.reject_caps.load(AtomicOrdering::Relaxed) {
                                                    r#"{"ok":false,"error":"caps unavailable"}"#.to_string()
                                                } else {
                                                    format!(r#"{{"ok":true,"caps":{}}}"#, TEST_CAPS)
                                                }
                                            }
                                            other => {
                                                format!(r#"{{"ok":false,"error":"unsupported cmd '{other}'"}}"#)
                                            }
                                        };
                                        if let Ok(frame) = dev_enc.push(FrameType::CtrlResp, resp.as_bytes()) {
                                            if tx_out.send(frame).is_err() {
                                                return;
                                            }
                                        }
                                    }
                                    FrameType::Seek => {
                                        let v: serde_json::Value =
                                            serde_json::from_slice(&f.payload).unwrap_or_default();
                                        if let Some(pos) = v.get("pos").and_then(|p| p.as_u64()) {
                                            state.seeks.lock().unwrap_or_else(|e| e.into_inner()).push(pos);
                                        }
                                    }
                                    FrameType::DataIn => {
                                        let n = f.payload_len();
                                        state.total_data_in.fetch_add(n, AtomicOrdering::Relaxed);
                                        state.sizes.lock().unwrap_or_else(|e| e.into_inner()).push(n);
                                        let buffered =
                                            state.buffered.fetch_add(n, AtomicOrdering::Relaxed) + n;
                                        if buffered > state.capacity.load(AtomicOrdering::Relaxed) {
                                            // credit gating failed somewhere — the test must catch this
                                            state.overrun.store(true, AtomicOrdering::Relaxed);
                                        }
                                        if state.echo.load(AtomicOrdering::Relaxed) {
                                            if let Ok(frame) = dev_enc.push(FrameType::DataOut, &f.payload) {
                                                if tx_out.send(frame).is_err() {
                                                    return;
                                                }
                                            }
                                        }
                                        let seen = state.data_frames.fetch_add(1, AtomicOrdering::Relaxed) + 1;
                                        let die_after = state.die_after_data_frames.load(AtomicOrdering::Relaxed);
                                        if die_after != 0 && seen >= die_after {
                                            die = true;
                                            break;
                                        }
                                    }
                                    FrameType::Eod => {
                                        state.eods_seen.fetch_add(1, AtomicOrdering::Relaxed);
                                        if let Ok(frame) = dev_enc.push(FrameType::Eod, b"") {
                                            let _ = tx_out.send(frame);
                                        }
                                        if state.exit_on_eod.load(AtomicOrdering::Relaxed) {
                                            return;
                                        }
                                    }
                                    FrameType::Flush => {} // abandoned-session marker; ignore
                                    _ => {}
                                },
                                Err(_) => break, // hostile input: fake ignores, like a busy real daemon
                            }
                        }
                        if die {
                            return; // daemon "dies": drops its senders, pipes close
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                }
            }
        })
        .expect("spawn fake daemon");
}

/// Pipe halves wired to the fake daemon.
struct FakeWrite(mpsc::Sender<Vec<u8>>);
struct FakeRead(mpsc::Receiver<Vec<u8>>);

impl WritePipe for FakeWrite {
    fn write_bulk(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.0
            .send(data.to_vec())
            .map_err(|_| TransportError::Disconnected)
    }
}

impl ReadPipe for FakeRead {
    fn read_bulk(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, TransportError> {
        match self.0.recv_timeout(timeout) {
            Ok(chunk) => {
                assert!(
                    chunk.len() <= buf.len(),
                    "fake sent more than one buffer's worth"
                );
                buf[..chunk.len()].copy_from_slice(&chunk);
                Ok(chunk.len())
            }
            Err(mpsc::RecvTimeoutError::Timeout) => Err(TransportError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(TransportError::Disconnected),
        }
    }
}

/// Convenience: build (Appliance, FakeState) around a fresh loopback pair.
fn loopback(capacity: usize) -> (Appliance, Arc<FakeState>) {
    let state = FakeState::new(capacity);
    let (h2d_tx, h2d_rx) = mpsc::channel::<Vec<u8>>(); // host batches → daemon
    let (d2h_tx, d2h_rx) = mpsc::channel::<Vec<u8>>(); // daemon responses → host
    spawn_fake_daemon(h2d_rx, d2h_tx, Arc::clone(&state));
    let app = Appliance::connect_with_io(
        Box::new(FakeWrite(h2d_tx)),
        Box::new(FakeRead(d2h_rx)),
        fast_params(),
    );
    (app, state)
}

fn hevc_profile() -> CodecProfile {
    CodecProfile {
        video: "hevc".into(),
        width: Some(1920),
        height: Some(800),
        fps: Some(24),
        video_bitrate_kbps: Some(4000),
        audio_codec: Some("aac".into()),
        audio_channels: Some(2),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[tokio::test]
async fn open_source_sends_a_well_formed_ctrl_request() {
    let (app, state) = loopback(256 * 1024);
    let session = app
        .open_source("/share/Download/Contact.mkv", &hevc_profile())
        .await
        .unwrap();
    drop(session);
    let reqs = state.ctrl_reqs.lock().unwrap();
    assert_eq!(reqs.len(), 1);
    let v: serde_json::Value = serde_json::from_slice(&reqs[0]).unwrap();
    assert_eq!(v["cmd"], "open");
    assert_eq!(v["path"], "/share/Download/Contact.mkv");
    assert_eq!(v["profile"]["video"], "hevc");
    assert_eq!(v["profile"]["width"], 1920);
    assert!(!app.is_disconnected());
}

#[tokio::test]
async fn write_chunking_credit_and_echo_roundtrip() {
    let (app, state) = loopback(1024 * 1024);
    state.echo.store(true, AtomicOrdering::Relaxed);
    state.exit_on_eod.store(true, AtomicOrdering::Relaxed);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();

    let content = test_content(300_000);
    // R8: the default 4 KiB slice discipline ships one slice per URB; this
    // test pins the §4.2 coalescing capability, so raise the slice to the
    // batch ceiling (frames still chunk at MAX_PAYLOAD; see
    // write_slice_discipline_ships_one_slice_per_urb for the default).
    session.params.write_slice = URB_BATCH_MAX;
    // three writes; each splits into ≤64 KiB DATA_IN frames, coalesced
    // up to URB_BATCH_MAX per bulk write
    for part in content.chunks(100_000) {
        session.write(part).await.unwrap();
    }

    // collect the echo from the output stream
    let mut os = session.output_stream();
    let mut got = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while got.len() < content.len() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let chunk = tokio::time::timeout(left, os.recv())
            .await
            .expect("echo stalled")
            .expect("output stream closed early");
        got.extend_from_slice(&chunk);
    }
    assert_eq!(got, content);

    // finish: EOD flushes, device replies EOD, stream ends
    session.finish().await.unwrap();
    let rest = tokio::time::timeout(Duration::from_secs(5), os.recv())
        .await
        .unwrap();
    assert!(rest.is_none(), "stream must end after device EOD");

    // device-side accounting
    assert_eq!(
        state.total_data_in.load(AtomicOrdering::Relaxed),
        content.len()
    );
    assert_eq!(state.eods_seen.load(AtomicOrdering::Relaxed), 1);
    assert!(!state.overrun.load(AtomicOrdering::Relaxed));
    let sizes = state.sizes.lock().unwrap();
    assert!(sizes.iter().all(|&s| s > 0 && s <= MAX_PAYLOAD));
    assert_eq!(sizes.iter().sum::<usize>(), content.len());
    // at least one bulk write carried multiple frames (§4.2 "multiple frames per URB")
    assert!(
        state.max_batch() > HEADER_LEN + MAX_PAYLOAD,
        "expected coalesced multi-frame batches, largest was {}",
        state.max_batch()
    );
}

#[tokio::test]
async fn write_slice_discipline_ships_one_slice_per_urb() {
    let (app, state) = loopback(1024 * 1024);
    state.echo.store(true, AtomicOrdering::Relaxed);
    state.exit_on_eod.store(true, AtomicOrdering::Relaxed);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    // R8 (campaign 2026-12-31): the DEFAULT slice discipline mirrors the
    // daemon's ≤4 KiB bulk-OUT reads — frames chunk at 4 KiB and no bulk
    // write ever coalesces more than one slice.
    assert_eq!(session.params.write_slice, 4 * 1024);
    session.write(&test_content(100_000)).await.unwrap();
    let sizes = state.sizes.lock().unwrap();
    assert!(sizes.iter().all(|&s| s > 0 && s <= 4 * 1024));
    drop(sizes);
    assert!(
        state.max_batch() <= HEADER_LEN + 4 * 1024,
        "R8: bulk writes must stay within one slice, largest was {}",
        state.max_batch()
    );
    session.finish().await.unwrap();
}

#[tokio::test]
async fn credit_starvation_blocks_then_recovers() {
    let (app, state) = loopback(64 * 1024);
    state.echo.store(true, AtomicOrdering::Relaxed);
    state.stall.store(true, AtomicOrdering::Relaxed); // device advertises nothing
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    // shorten the starvation deadline so the test stays quick
    session.params.credit_deadline = Duration::from_millis(300);

    let err = session.write(&vec![0u8; 100_000]).await.unwrap_err();
    assert_eq!(err, TransportError::Timeout);
    // R8 note: with per-slice flush, whatever the initial STAT credits allow
    // DOES reach the device before starvation hits — the invariant is "never
    // overrun": delivered bytes stay ≤ the advertised ring (§4.2), never more.
    assert!(
        state.total_data_in.load(AtomicOrdering::Relaxed) <= 64 * 1024,
        "delivered bytes must never exceed the advertised ring (no overrun)"
    );
    assert_eq!(app.credit_available(), 0);

    // device wakes up: STATs flow, the same write now succeeds
    state.stall.store(false, AtomicOrdering::Relaxed);
    session.write(&vec![0u8; 50_000]).await.unwrap();
    assert!(app.credit_available() > 0 || state.total_data_in.load(AtomicOrdering::Relaxed) > 0);
    assert!(!state.overrun.load(AtomicOrdering::Relaxed));
}

#[tokio::test]
async fn daemon_death_surfaces_as_disconnect() {
    let (app, state) = loopback(1024 * 1024);
    state.echo.store(true, AtomicOrdering::Relaxed);
    state
        .die_after_data_frames
        .store(2, AtomicOrdering::Relaxed);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    let mut os = session.output_stream();

    // 140 KB = three DATA_IN frames; the fake dies partway through them
    let _ = session.write(&vec![0xA5u8; 140_000]).await;

    // the link must be reported lost …
    let mut lost = false;
    for _ in 0..100 {
        if app.is_disconnected() {
            lost = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(lost, "appliance death must surface via is_disconnected");

    // … and the output stream must terminate rather than hang (any echoes already
    // in flight may arrive first).
    let mut closed = false;
    for _ in 0..200 {
        match tokio::time::timeout(Duration::from_millis(50), os.recv()).await {
            Ok(None) => {
                closed = true;
                break;
            }
            Ok(Some(_)) => {}
            Err(_) => {}
        }
    }
    assert!(closed, "output stream must close after disconnect");

    // further writes fail cleanly instead of panicking
    assert!(matches!(
        session.write(b"x").await,
        Err(TransportError::Disconnected)
    ));
    let _ = session.finish().await; // tolerated error path (writer may be gone)
    assert!(state.total_data_in.load(AtomicOrdering::Relaxed) >= 1);
}

#[tokio::test]
async fn absent_device_is_a_graceful_error() {
    // hermetic: the factory simply reports "nothing matched", like find_device does
    let r = Appliance::connect_with(
        || {
            Err(TransportError::DeviceNotFound {
                vid: DEFAULT_VID,
                pid: DEFAULT_PID,
            })
        },
        fast_params(),
    )
    .await;
    let err = match r {
        Err(e) => e,
        Ok(_) => panic!("expected DeviceNotFound"),
    };
    assert!(matches!(
        err,
        TransportError::DeviceNotFound {
            vid: 0x1234,
            pid: 0x0001
        }
    ));
    // message must be human-usable in logs
    let msg = err.to_string();
    assert!(msg.contains("0x1234") && msg.contains("0x0001"));
}

#[cfg(feature = "usb")]
#[tokio::test]
async fn hotplug_monitor_registers_and_drops_cleanly() {
    // Real libusb registration; tolerates environments without a usable libusb runtime.
    let targets = [Target {
        vid: DEFAULT_VID,
        pid: DEFAULT_PID,
    }];
    match super::spawn_hotplug_monitor(&targets) {
        Ok((monitor, mut rx)) => {
            // No appliance is expected on a dev box: a quiet window is the normal case.
            let _ = tokio::time::timeout(Duration::from_millis(150), rx.recv()).await;
            drop(monitor); // deregisters the callback and joins the event thread
        }
        Err(e) => eprintln!("skipping hotplug registration (no libusb runtime): {e}"),
    }
}

#[test]
fn chunk_chunks_splits_at_the_payload_ceiling() {
    let data = vec![0u8; 150_000];
    let sizes: Vec<usize> = chunk_chunks(&data, MAX_PAYLOAD).map(|c| c.len()).collect();
    assert_eq!(sizes, vec![65_536, 65_536, 18_928]);
    assert_eq!(sizes.iter().sum::<usize>(), data.len());
    // exact multiples produce no trailing empty chunk
    let exact = vec![0u8; 2 * MAX_PAYLOAD];
    assert_eq!(chunk_chunks(&exact, MAX_PAYLOAD).count(), 2);
    // empty input yields nothing
    assert_eq!(chunk_chunks(&[], MAX_PAYLOAD).count(), 0);
}

#[tokio::test]
async fn output_stream_can_only_be_taken_once() {
    let (app, _state) = loopback(64 * 1024);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    let first = session.output_stream();
    let mut second = session.output_stream();
    assert!(second.recv().await.is_none()); // closed replacement
    // the first half stays open (its sender lives in the appliance sinks); just drop it
    drop(first);
}

#[test]
fn drain_decoded_is_defensive_about_malformed_stat_and_garbage() {
    let mut dec = FrameDecoder::new();
    let mut wire = b"garbage without magic".to_vec();
    // malformed STAT (wrong payload length) — must be ignored, not fatal
    let mut enc = Encoder::new();
    wire.extend_from_slice(&enc.push(FrameType::Stat, &[1, 2, 3]).unwrap());
    // good STAT right after — credit must still be applied
    let good = StatPayload {
        free_input_bytes: 4321,
    };
    wire.extend_from_slice(&enc.push(FrameType::Stat, &good.encode()).unwrap());
    // a DATA_OUT frame and a host→device frame smuggled onto the IN endpoint
    wire.extend_from_slice(&enc.push(FrameType::DataOut, b"payload").unwrap());
    wire.extend_from_slice(&enc.push(FrameType::DataIn, b"should be dropped").unwrap());

    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<InEvent>();
    let credit = Mutex::new(CreditLedger::new());
    dec.feed(&wire);
    drain_decoded(&mut dec, &ev_tx, &credit);

    // only the valid STAT counted toward credit
    assert_eq!(lock(&credit).available(), 4321);
    // exactly one Data event (the DATA_OUT payload); the smuggled host→device frame
    // and the malformed STAT produce nothing downstream
    let mut datas = 0;
    let mut others = 0;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            InEvent::Data(b) => {
                assert_eq!(&b[..], b"payload");
                datas += 1;
            }
            _ => others += 1,
        }
    }
    assert_eq!(datas, 1);
    assert_eq!(others, 0);
    // the garbage prefix was resynced past; nothing else was skipped
    assert!(dec.stats().resyncs >= 1);
    assert_eq!(dec.stats().unknown_types_skipped, 0);
}

#[test]
fn open_request_serialises_with_the_provisional_schema() {
    let profile = CodecProfile {
        video: "h264".into(),
        width: Some(1280),
        ..Default::default()
    };
    let s = serde_json::to_string(&OpenReq {
        cmd: "open",
        path: "/a.mkv",
        profile: &profile,
    })
    .unwrap();
    assert!(s.contains("\"cmd\":\"open\""));
    assert!(s.contains("\"path\":\"/a.mkv\""));
    assert!(s.contains("\"video\":\"h264\""));
    assert!(s.contains("\"width\":1280"));
    // optional fields are omitted, not null-filled
    assert!(!s.contains("height"));
}
// ---------------------------------------------------------------------------
// H3a: control schema, caps caching/clamping, seek send-path, hardening
// ---------------------------------------------------------------------------

/// Loopback with caller-chosen params (watchdog/writer tests need short deadlines).
fn loopback_with(params: TransferParams) -> (Appliance, Arc<FakeState>) {
    let state = FakeState::new(256 * 1024);
    let (h2d_tx, h2d_rx) = mpsc::channel::<Vec<u8>>();
    let (d2h_tx, d2h_rx) = mpsc::channel::<Vec<u8>>();
    spawn_fake_daemon(h2d_rx, d2h_tx, Arc::clone(&state));
    let app = Appliance::connect_with_io(
        Box::new(FakeWrite(h2d_tx)),
        Box::new(FakeRead(d2h_rx)),
        params,
    );
    (app, state)
}

/// Poll `cond` until true or `timeout` elapses; true = it became true.
async fn eventually(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn ctrl_commands_close_ping_caps_follow_the_finalised_schema() {
    let (app, state) = loopback_with(fast_params());
    // caps: fetched, cached, summarised
    let caps = app.refresh_caps().await.unwrap();
    assert!(caps.summary().contains("mode=transcode"));
    assert_eq!(caps.limits.max_video_bitrate_kbps, 1000);
    assert_eq!(
        app.caps_snapshot().map(|c| c.mode.clone()),
        Some("transcode".into())
    );
    // ping: liveness ok
    app.ping().await.unwrap();
    // close: session teardown reaches the device and locks out further writes
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    session.close().await.unwrap();
    assert!(
        eventually(Duration::from_secs(2), || state
            .closed
            .load(AtomicOrdering::Relaxed))
        .await
    );
    assert!(matches!(
        session.write(b"x").await,
        Err(TransportError::Protocol(_))
    ));
    drop(session);

    let cmds = state.ctrl_cmds.lock().unwrap();
    assert_eq!(
        cmds.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
        vec!["caps", "ping", "open", "close"]
    );
    // the close request on the wire is exactly the finalised shape
    let reqs = state.ctrl_reqs.lock().unwrap();
    let close: serde_json::Value = serde_json::from_slice(reqs.last().unwrap()).unwrap();
    assert_eq!(close, serde_json::json!({ "cmd": "close" }));
}

#[tokio::test]
async fn caps_event_ingestion_populates_cache_and_clears_degraded() {
    let (app, state) = loopback_with(fast_params());
    state.emit_caps_event.store(true, AtomicOrdering::Relaxed);
    assert!(eventually(Duration::from_secs(3), || app.caps_snapshot().is_some()).await);
    // a degraded marking left over from before the event is cleared by ingestion
    app.mark_degraded("stale".into());
    assert!(eventually(Duration::from_secs(3), || app.status().degraded.is_none()).await);
    assert!(app.caps_snapshot().is_some());
}

#[tokio::test]
async fn open_clamps_the_profile_to_cached_caps() {
    let (app, _state) = loopback_with(fast_params());
    app.refresh_caps().await.unwrap(); // limits: 1000 kbps / 10 fps
    let mut profile = hevc_profile(); // asks 4000 kbps @ 24 fps
    profile.video_bitrate_kbps = Some(4000);
    profile.fps = Some(24);
    // re-open through a second appliance whose fake records the requests
    let (app2, state2) = loopback_with(fast_params());
    app2.refresh_caps().await.unwrap();
    app2.open_source("/share/x.mkv", &profile).await.unwrap();
    let reqs = state2.ctrl_reqs.lock().unwrap();
    let open: serde_json::Value = serde_json::from_slice(
        reqs.iter()
            .find(|r| String::from_utf8_lossy(r).contains("\"open\""))
            .unwrap(),
    )
    .unwrap();
    assert_eq!(open["profile"]["video_bitrate_kbps"], 1000);
    assert_eq!(open["profile"]["fps"], 10);
    // untouched fields pass through
    assert_eq!(open["profile"]["width"], 1920);
    let _ = app; // first appliance only proved refresh_caps
}

#[tokio::test]
async fn session_ceiling_and_device_busy_are_refused_locally_or_via_resp() {
    let (app, _state) = loopback_with(fast_params());
    app.set_max_sessions(1);
    let _s1 = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    let err = app
        .open_source("/share/y.mkv", &CodecProfile::default())
        .await
        .unwrap_err();
    match err {
        TransportError::Protocol(m) => assert!(m.contains("ceiling"), "{m}"),
        other => panic!("expected local ceiling refusal, got {other:?}"),
    }
    drop(_s1); // frees the slot again
    let mut _s2 = app
        .open_source("/share/y.mkv", &CodecProfile::default())
        .await
        .unwrap();
    // Serialized teardown (waits for its CTRL_RESP) so the next open's ack is
    // unambiguous — v1 responses carry no correlation id.
    _s2.close().await.unwrap();
    drop(_s2);

    // device-side busy verdict maps to Protocol with the daemon's error text
    // (fresh appliance: no predecessor-session traffic to confuse the lane)
    let (app_b, state_b) = loopback_with(fast_params());
    state_b.busy.store(true, AtomicOrdering::Relaxed);
    let err = app_b
        .open_source("/share/z.mkv", &CodecProfile::default())
        .await
        .unwrap_err();
    match err {
        TransportError::Protocol(m) => assert!(m.contains("busy"), "{m}"),
        other => panic!("expected busy refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn seek_send_path_puts_pos_on_a_seek_frame() {
    let (app, state) = loopback_with(fast_params());
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    session.seek(123_456).await.unwrap();
    assert!(
        eventually(Duration::from_secs(2), || {
            state
                .seeks
                .lock()
                .map(|s| s.contains(&123_456))
                .unwrap_or(false)
        })
        .await
    );
    // after finish, seek is refused (stream lifecycle respected)
    session.finish().await.unwrap();
    assert!(matches!(
        session.seek(1).await,
        Err(TransportError::Protocol(_))
    ));
}

#[tokio::test]
async fn reader_watchdog_fires_on_total_silence_not_on_timeouts_alone() {
    let params = TransferParams {
        open_timeout: Duration::from_secs(2),
        credit_poll: Duration::from_millis(2),
        credit_deadline: Duration::from_secs(4),
        read_poll: Duration::from_millis(10),
        stall_deadline: Duration::from_millis(200),
        write_slice: 4 * 1024,
    };
    let (app, state) = loopback_with(params);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    let mut os = session.output_stream();
    // healthy phase: STATs flow, no watchdog trip even though reads time out between them
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!app.is_disconnected());
    // total silence (hung daemon): watchdog declares the link lost …
    state.stall.store(true, AtomicOrdering::Relaxed);
    assert!(eventually(Duration::from_secs(3), || app.is_disconnected()).await);
    // … and the output stream terminates instead of hanging
    let closed = matches!(
        tokio::time::timeout(Duration::from_secs(2), os.recv()).await,
        Ok(None)
    );
    assert!(closed, "output stream must close after watchdog");
    assert!(matches!(
        session.write(b"x").await,
        Err(TransportError::Disconnected)
    ));
}

/// WritePipe variant failing the first N transfers with Timeout (then delegating).
struct FailWrite {
    inner: Option<mpsc::Sender<Vec<u8>>>,
    timeouts_remaining: AtomicUsize,
    attempts: Arc<AtomicUsize>,
}

impl WritePipe for FailWrite {
    fn write_bulk(&mut self, data: &[u8]) -> Result<(), TransportError> {
        self.attempts.fetch_add(1, AtomicOrdering::Relaxed);
        let remaining = self.timeouts_remaining.load(AtomicOrdering::Relaxed);
        if remaining > 0 {
            self.timeouts_remaining
                .store(remaining - 1, AtomicOrdering::Relaxed);
            return Err(TransportError::Timeout);
        }
        match &self.inner {
            Some(tx) => tx
                .send(data.to_vec())
                .map_err(|_| TransportError::Disconnected),
            None => Ok(()),
        }
    }
}

fn fail_loopback(timeouts: usize) -> (Appliance, Arc<AtomicUsize>, Arc<FakeState>) {
    let state = FakeState::new(256 * 1024);
    state.echo.store(true, AtomicOrdering::Relaxed);
    let (h2d_tx, h2d_rx) = mpsc::channel::<Vec<u8>>();
    let (d2h_tx, d2h_rx) = mpsc::channel::<Vec<u8>>();
    spawn_fake_daemon(h2d_rx, d2h_tx, Arc::clone(&state));
    let attempts = Arc::new(AtomicUsize::new(0));
    let app = Appliance::connect_with_io(
        Box::new(FailWrite {
            inner: Some(h2d_tx),
            timeouts_remaining: AtomicUsize::new(timeouts),
            attempts: Arc::clone(&attempts),
        }),
        Box::new(FakeRead(d2h_rx)),
        fast_params(),
    );
    (app, attempts, state)
}

#[tokio::test]
async fn writer_retries_transient_out_timeouts_instead_of_dying() {
    // Two transient OUT timeouts, then delivery recovers within the attempt budget.
    let (app, attempts, _state) = fail_loopback(2);
    let mut session = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap();
    assert!(
        !app.is_disconnected(),
        "transient timeouts must not kill the link"
    );
    assert_eq!(attempts.load(AtomicOrdering::Relaxed), 3); // open needed all three attempts
    // subsequent traffic flows normally
    session.write(b"hello").await.unwrap();
    let mut os = session.output_stream();
    let mut got = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while got.len() < 5 {
        let chunk = tokio::time::timeout(
            deadline.saturating_duration_since(tokio::time::Instant::now()),
            os.recv(),
        )
        .await
        .expect("echo stalled")
        .expect("stream closed early");
        got.extend_from_slice(&chunk);
    }
    assert_eq!(&got, b"hello");
}

#[tokio::test]
async fn writer_gives_up_after_the_attempt_budget_and_marks_lost() {
    // Permanent OUT stalls: WRITE_MAX_ATTEMPTS exhausted → link lost, sessions end.
    let (app, attempts, _state) = fail_loopback(usize::MAX / 2);
    let err = app
        .open_source("/share/x.mkv", &CodecProfile::default())
        .await
        .unwrap_err();
    assert!(matches!(err, TransportError::Disconnected), "{err:?}");
    assert_eq!(
        attempts.load(AtomicOrdering::Relaxed),
        super::WRITE_MAX_ATTEMPTS as usize
    );
    assert!(app.is_disconnected());
}

#[tokio::test]
async fn degraded_marking_cycles_through_failures_and_recovery() {
    let (app, state) = loopback_with(fast_params());
    state.reject_caps.store(true, AtomicOrdering::Relaxed);
    let err = app.refresh_caps().await.unwrap_err();
    assert!(matches!(err, TransportError::Protocol(_)));
    let status = app.status();
    assert!(status.connected);
    assert!(
        status.degraded.is_some(),
        "failed caps fetch must mark degraded"
    );
    assert!(status.caps.is_none());
    // recovery: caps flow again, marking clears
    state.reject_caps.store(false, AtomicOrdering::Relaxed);
    app.refresh_caps().await.unwrap();
    assert!(app.status().degraded.is_none());
    assert!(app.status().caps.is_some());
}

#[test]
fn target_parsing_and_list_building() {
    assert_eq!(
        parse_target("0x1234:0x0001"),
        Some(Target {
            vid: 0x1234,
            pid: 0x0001
        })
    );
    assert_eq!(parse_target("4660:1"), Some(Target { vid: 4660, pid: 1 }));
    // lsusb-style bare hex (the gadget keeps device-default IDs until D1)
    assert_eq!(
        parse_target("1d6b:0104"),
        Some(Target {
            vid: 0x1d6b,
            pid: 0x0104
        })
    );
    assert_eq!(
        parse_target("1D6B:0104"),
        Some(Target {
            vid: 0x1d6b,
            pid: 0x0104
        })
    );
    assert_eq!(
        parse_target("0xABCD:0xef"),
        Some(Target {
            vid: 0xabcd,
            pid: 0xef
        })
    );
    assert_eq!(parse_target("nonsense"), None);
    assert_eq!(parse_target("1:2:3"), None);
    assert_eq!(parse_target("70000:1"), None); // u16 overflow

    let primary = Target {
        vid: 0x1234,
        pid: 0x0001,
    };
    let list = target_list(
        primary,
        &[
            "0x1234:0x0001".into(), // duplicate of primary: skipped
            "0xdead:0xbeef".into(),
            "garbage".into(), // logged + skipped, never fatal
            "1:2".into(),
        ],
    );
    assert_eq!(
        list,
        vec![
            Target {
                vid: 0x1234,
                pid: 0x0001
            },
            Target {
                vid: 0xdead,
                pid: 0xbeef
            },
            Target { vid: 1, pid: 2 },
        ]
    );
    assert_eq!(list[0].spec(), "0x1234:0x0001");
}

#[test]
fn presence_check_never_panics_with_or_without_libusb() {
    // Hardware-dependent value; the contract is only "graceful, no panic" in both
    // feature configurations (this same test runs under --no-default-features,
    // where the answer is always false/None).
    let _ = appliance_present(DEFAULT_VID, DEFAULT_PID);
    let _ = appliance_present_any(
        &[
            Target {
                vid: DEFAULT_VID,
                pid: DEFAULT_PID,
            },
            Target {
                vid: 0xdead,
                pid: 0xbeef,
            },
        ],
        true,
    );
}
