mod api;
mod config;
mod discovery;
mod hls;
mod library;
mod matrix;
mod mkv;
mod playback;
mod probe;
mod stream;
// Wired into the `usb-transcode-test` debug command and (from H3b) the playback
// pipeline behind `[usb_device] enable`; some items intentionally have no
// in-binary caller until their step lands, hence the allow.
#[allow(dead_code)] // call sites land with the H3b API wiring and H4 supervisor
mod usb_backend;
#[allow(dead_code)]
mod usb_ctrl;
#[allow(dead_code)]
mod usb_dev;
mod vtt;

use axum::extract::Request;
use axum::http::Uri;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower::ServiceExt;

/// Jellyfin clients mix path casing (`/Items`, `/items`) and sometimes add a trailing
/// slash; routes are registered lowercase, so normalise before routing.
fn normalize_path(mut req: Request) -> Request {
    let uri = req.uri();
    let mut path = uri.path().to_ascii_lowercase();
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    let pq = match uri.query() {
        Some(q) => format!("{path}?{q}"),
        None => path,
    };
    if let Ok(new) = pq.parse::<Uri>() {
        *req.uri_mut() = new;
    }
    req
}

#[derive(Debug)]
enum Cli {
    /// Run the server (default; unchanged historical behaviour: the first argument is
    /// the config path, further arguments are ignored).
    Server { cfg_path: PathBuf },
    /// Debug harness for the USB appliance (spec §11.7 step 3, H3 prep).
    /// `--audio-only` (with `--audio-codec`/`--audio-channels`/`--window`) selects
    /// the §12.4/P1 GL1 mode: an audio-only MPEG-TS slice fed with `video:"copy"`
    /// — the tier-1 offload shape, measured against the 8 MiB full-path control.
    UsbTranscodeTest {
        cfg_path: PathBuf,
        source: PathBuf,
        audio_only: bool,
        audio_codec: Option<String>,
        audio_channels: Option<u32>,
        window_secs: Option<f64>,
    },
}

fn parse_cli(args: impl Iterator<Item = String>) -> Result<Cli, String> {
    let mut args = args.peekable();
    if args
        .peek()
        .map(|s| s == "usb-transcode-test")
        .unwrap_or(false)
    {
        args.next();
        let mut cfg_path = PathBuf::from("nasjelly.toml");
        let mut source: Option<PathBuf> = None;
        let mut audio_only = false;
        let mut audio_codec: Option<String> = None;
        let mut audio_channels: Option<u32> = None;
        let mut window_secs: Option<f64> = None;
        while let Some(a) = args.next() {
            match a.as_str() {
                "--config" | "-c" => match args.next() {
                    Some(p) => cfg_path = PathBuf::from(p),
                    None => return Err("--config needs a path".into()),
                },
                "--audio-only" => audio_only = true,
                "--audio-codec" => match args.next() {
                    Some(c) => audio_codec = Some(c),
                    None => return Err("--audio-codec needs a value (aac|ac3)".into()),
                },
                "--audio-channels" => match args.next() {
                    Some(c) => {
                        audio_channels = Some(
                            c.parse()
                                .map_err(|_| "--audio-channels needs a number".to_string())?,
                        )
                    }
                    None => return Err("--audio-channels needs a value".into()),
                },
                "--window" => match args.next() {
                    Some(s) => {
                        window_secs = Some(
                            s.parse()
                                .map_err(|_| "--window needs seconds".to_string())?,
                        )
                    }
                    None => return Err("--window needs a value (seconds)".into()),
                },
                other => {
                    if source.is_some() {
                        return Err(format!("unexpected argument {other:?}"));
                    }
                    source = Some(PathBuf::from(other));
                }
            }
        }
        let source = source.ok_or("usage: nasjelly usb-transcode-test [--config PATH] [--audio-only] [--audio-codec C] [--audio-channels N] [--window S] SOURCE")?;
        Ok(Cli::UsbTranscodeTest {
            cfg_path,
            source,
            audio_only,
            audio_codec,
            audio_channels,
            window_secs,
        })
    } else {
        Ok(Cli::Server {
            cfg_path: args
                .next()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("nasjelly.toml")),
        })
    }
}

#[tokio::main]
async fn main() {
    match parse_cli(std::env::args().skip(1)) {
        Ok(Cli::Server { cfg_path }) => run_server(cfg_path).await,
        Ok(Cli::UsbTranscodeTest {
            cfg_path,
            source,
            audio_only,
            audio_codec,
            audio_channels,
            window_secs,
        }) => {
            run_usb_transcode_test(
                &cfg_path,
                &source,
                audio_only,
                audio_codec.as_deref(),
                audio_channels,
                window_secs,
            )
            .await
        }
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    }
}

async fn run_server(cfg_path: PathBuf) {
    let cfg = match config::Config::load(&cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    for f in &cfg.folders {
        if !f.path.is_dir() {
            eprintln!(
                "warning: folder {} ({}) does not exist",
                f.name,
                f.path.display()
            );
        }
    }

    for tool in [&cfg.ffmpeg, &cfg.ffprobe] {
        let ok = std::process::Command::new(tool)
            .arg("-version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!(
                "warning: cannot run {tool:?}; set its full path in the config (playback will fail)"
            );
        }
    }

    let port = cfg.port;
    let state = Arc::new(api::AppState::new(cfg));
    tokio::spawn(discovery::run(
        port,
        state.server_id.clone(),
        state.cfg.server_name.clone(),
    ));

    let app = api::router(state).map_request(normalize_path);
    let listener = match tokio::net::TcpListener::bind(("0.0.0.0", port)).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("cannot listen on port {port}: {e}");
            std::process::exit(1);
        }
    };
    println!("nasjelly listening on http://0.0.0.0:{port}");
    axum::serve(
        listener,
        axum::ServiceExt::<Request>::into_make_service(app),
    )
    .await
    .unwrap();
}

/// Debug harness for the USB hardware-transcode appliance (step H3 prep, §11.7
/// step 3): connect to the gadget, open the source, push a bounded prefix of it
/// through the session API and report what came back. Exit codes: 0 success,
/// 1 usage/config/IO, 2 appliance unreachable, 3 device refused the source,
/// 4 stream error, 5 no output received.
///
/// `audio_only` (§12.4/P1, gate GL1) switches to the tier-1 offload shape: a
/// local ffmpeg child slices an audio-only MPEG-TS window (`-map 0:a:0 -c copy
/// -f mpegts pipe:1` — the same slice command the tier-1 execution path uses),
/// the session opens with `video:"copy"` + the audio encode target, and the
/// returned Matroska is persisted for an ffprobe check plus the bytes-in
/// prediction (audio bitrate × window vs the 8 MiB full-path control).
///
/// TODO(H3): derive codec params from ffprobe + the client profile instead of the
/// fixed placeholder below; hand the output stream to the real HLS/fMP4 machinery;
/// add seek and mid-film stall checks. TODO(H4): failover to local transcode when
/// the appliance disappears mid-stream (currently: hard error).
#[allow(clippy::too_many_arguments)]
async fn run_usb_transcode_test(
    cfg_path: &Path,
    source: &Path,
    audio_only: bool,
    audio_codec: Option<&str>,
    audio_channels: Option<u32>,
    window_secs: Option<f64>,
) {
    let cfg = match config::Config::load(cfg_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let usb = &cfg.usb_device;
    if !usb.enable {
        eprintln!(
            "note: [usb_device] enable is false in {}; continuing because this is the explicit debug command",
            cfg_path.display()
        );
    }
    println!(
        "appliance target {:#06x}:{:#06x} (max_sessions {}, fallback_local {})",
        usb.vid, usb.pid, usb.max_sessions, usb.fallback_local
    );

    // The same decision hook the playback pipeline will use in H3: the appliance is
    // surfaced as a backend candidate only when enabled AND physically present.
    let candidate = crate::probe::usb_backend_candidate(usb, |vid, pid| {
        crate::usb_dev::appliance_present(vid, pid)
    });
    match candidate {
        crate::probe::BackendCandidate::UsbAppliance { .. } => {
            println!("decision hook: USB appliance candidate available")
        }
        crate::probe::BackendCandidate::LocalOnly => {
            println!(
                "decision hook: no appliance candidate (disabled or not present); the local transcode path would be used"
            )
        }
    }

    #[cfg(not(feature = "usb"))]
    {
        let _ = source;
        eprintln!(
            "this build has USB support compiled out (--no-default-features); rebuild with default features to test the appliance"
        );
        std::process::exit(1);
    }

    #[cfg(feature = "usb")]
    {
        use crate::usb_dev::{CodecProfile, TransferParams};
        use tokio::io::AsyncReadExt;

        if !source.is_file() {
            eprintln!("source not found: {}", source.display());
            std::process::exit(1);
        }
        let t0 = std::time::Instant::now();
        let app = match crate::usb_dev::connect_targets(
            &usb.targets(),
            usb.require_vendor_class,
            TransferParams::default(),
        )
        .await
        {
            Ok(a) => a,
            Err(e) => {
                eprintln!("cannot reach the appliance: {e}");
                eprintln!(
                    "checklist: phone booted into pmOS, gadget g-tc bound (§11.7 step 2), data USB port, udev/permissions"
                );
                std::process::exit(2);
            }
        };
        // GL1 mode (§12.4/P1): the tier-1 offload shape — `video:"copy"` + an
        // audio encode target; the input is an audio-only MPEG-TS slice (below),
        // so no video ever crosses the USB link.
        let profile = if audio_only {
            CodecProfile {
                video: "copy".into(),
                width: None,
                height: None,
                fps: None,
                video_bitrate_kbps: None,
                audio_codec: Some(audio_codec.unwrap_or("aac").to_string()),
                audio_channels: Some(audio_channels.unwrap_or(2)),
            }
        } else {
            // Placeholder profile covering the §11.7 Contact case shape (10-bit HEVC
            // source in, H.264/AAC out); H3 replaces it with probed + negotiated params.
            CodecProfile {
                video: "h264".into(),
                width: Some(1920),
                height: Some(1080),
                fps: Some(30),
                video_bitrate_kbps: Some(4000),
                audio_codec: Some("aac".into()),
                audio_channels: Some(2),
            }
        };
        let mut session = match app
            .open_source(&source.display().to_string(), &profile)
            .await
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("appliance refused the source: {e}");
                std::process::exit(3);
            }
        };

        // GL1 prediction inputs: source audio bitrate × window ≈ bytes_in.
        let (src_duration, audio_bps) = if audio_only {
            probe_source_audio(&cfg.ffprobe, source).await
        } else {
            (None, None)
        };
        let window = window_secs.or(src_duration);

        // Drain transcoded output concurrently while feeding input, otherwise the
        // device ring fills and credit gating stalls the writer. Audio-only mode
        // also persists the output (GL1: the returned Matroska must ffprobe as
        // the declared target).
        let mut out = session.output_stream();
        let out_path = audio_only.then(|| std::env::temp_dir().join("nasjelly-gl1-out.mkv"));
        let drain_path = out_path.clone();
        let drain = tokio::spawn(async move {
            let mut n = 0u64;
            let mut file = match &drain_path {
                Some(p) => tokio::fs::File::create(p).await.ok(),
                None => None,
            };
            while let Some(chunk) = out.recv().await {
                n += chunk.len() as u64;
                if let Some(f) = file.as_mut() {
                    use tokio::io::AsyncWriteExt;
                    let _ = f.write_all(&chunk).await;
                }
            }
            n
        });

        // bounded prefix; whole-file streaming is H3
        const PUSH_CAP: u64 = 8 * 1024 * 1024;

        // Input: the source file (default) or an audio-only MPEG-TS slice from a
        // local ffmpeg child (§12.5 feeder contract).
        enum Feed {
            File(tokio::fs::File),
            Pipe(tokio::process::ChildStdout),
        }
        impl Feed {
            async fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                match self {
                    Feed::File(f) => f.read(buf).await,
                    Feed::Pipe(p) => p.read(buf).await,
                }
            }
        }
        let mut slice_child = if audio_only {
            let mut cmd = tokio::process::Command::new(&cfg.ffmpeg);
            cmd.arg("-nostdin")
                .arg("-v")
                .arg("error")
                .stdin(std::process::Stdio::null());
            if let Some(w) = window {
                cmd.arg("-t").arg(format!("{w:.3}"));
            }
            cmd.arg("-i")
                .arg(source)
                .arg("-map")
                .arg("0:a:0")
                .arg("-c")
                .arg("copy")
                .arg("-f")
                .arg("mpegts")
                .arg("pipe:1")
                .stdout(std::process::Stdio::piped())
                .kill_on_drop(true);
            match cmd.spawn() {
                Ok(c) => Some(c),
                Err(e) => {
                    eprintln!("cannot spawn the audio slice ({:?}): {e}", cfg.ffmpeg);
                    std::process::exit(1);
                }
            }
        } else {
            None
        };
        let mut feed = if let Some(child) = slice_child.as_mut() {
            Feed::Pipe(child.stdout.take().expect("stdout was piped"))
        } else {
            match tokio::fs::File::open(source).await {
                Ok(f) => Feed::File(f),
                Err(e) => {
                    eprintln!("cannot read {}: {e}", source.display());
                    std::process::exit(1);
                }
            }
        };
        let mut buf = vec![0u8; 256 * 1024];
        let mut sent = 0u64;
        let mut stream_err = None;
        while sent < PUSH_CAP {
            let n = match feed.read(&mut buf).await {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) => {
                    stream_err = Some(format!("read: {e}"));
                    break;
                }
            };
            if let Err(e) = session.write(&buf[..n]).await {
                stream_err = Some(format!("write: {e}"));
                break;
            }
            sent += n as u64;
        }
        // Reap the slice child (it exits on stdout EOF); bounded so a stuck
        // ffmpeg cannot hang the harness (kill_on_drop cleans up on timeout).
        if let Some(mut child) = slice_child.take() {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait()).await;
        }
        // Signal end-of-input (EOD). The daemon then lets the engine finalize
        // and drains output until the session finishes naturally (its TEOD
        // closes the output stream and ends `drain`). CRITICAL: do NOT drop
        // the session before that completes — Drop fire-and-forgets a CTRL
        // close, and the daemon kills the engine immediately, so ffmpeg dies
        // mid-flush and zero output ever reaches us.
        if let Err(e) = session.finish().await {
            eprintln!("finish failed: {e}");
        }
        let received = match tokio::time::timeout(std::time::Duration::from_secs(30), drain).await {
            Ok(Ok(n)) => n,
            _ => 0,
        };
        // Graceful teardown BEFORE exit: a bare drop fire-and-forgets the CTRL
        // close and the process-exit race loses it — the daemon keeps the
        // session alive and the next open is refused "busy". close() performs
        // the same exchange but waits (bounded) for the ack.
        if let Err(e) = session.close().await {
            eprintln!("close failed (device session may leak): {e}");
        }

        println!(
            "pushed {} KiB, received {} KiB of transcoded output in {:.1}s",
            sent / 1024,
            received / 1024,
            t0.elapsed().as_secs_f64()
        );
        if let Some(e) = stream_err {
            eprintln!("stream error: {e}");
            std::process::exit(4);
        }
        if received == 0 {
            eprintln!(
                "no transcoded output received (daemon echoing? see G3 loopback expectations)"
            );
            std::process::exit(5);
        }
        if audio_only {
            // GL1 (§12.7): persist + ffprobe the returned Matroska (must match the
            // declared target) and compare bytes_in against the audio-bitrate×window
            // prediction (the full-path control pushed 8192 KiB).
            if let Some(p) = &out_path {
                let probe = tokio::process::Command::new(&cfg.ffprobe)
                    .args([
                        "-v",
                        "error",
                        "-show_entries",
                        "stream=codec_type,codec_name,channels,sample_rate",
                        "-of",
                        "compact",
                    ])
                    .arg(p)
                    .output()
                    .await;
                match probe {
                    Ok(o) if o.status.success() => println!(
                        "gl1 output ({}): {}",
                        p.display(),
                        String::from_utf8_lossy(&o.stdout).trim()
                    ),
                    Ok(o) => eprintln!(
                        "gl1: ffprobe failed: {}",
                        String::from_utf8_lossy(&o.stderr).trim()
                    ),
                    Err(e) => eprintln!("gl1: cannot run ffprobe: {e}"),
                }
            }
            if let Some(w) = window {
                // measured effective in-bitrate (source audio bitrate is often
                // N/A in the container — the measurement is the evidence)
                let eff_kbps = (sent as f64 * 8.0 / w / 1000.0) as u64;
                println!(
                    "GL1: window {w:.1}s — effective in ≈ {eff_kbps} kbps ({} KiB); out {} KiB (full-path control: 8192 KiB in)",
                    sent / 1024,
                    received / 1024
                );
            }
            if let (Some(bps), Some(w)) = (audio_bps, window) {
                let expected_kib = (bps as f64 / 8.0 * w / 1024.0) as u64;
                println!("GL1: source audio {bps} bps ⇒ expected in ≈ {expected_kib} KiB");
            }
        }
        println!("OK — skeleton passed; H3 adds packaging/seek semantics, H4 failover");
        std::process::exit(0);
    }
}

/// Probe the source's first audio stream: `(format duration, stream bit_rate)`,
/// both Optional — a probe failure only removes the GL1 prediction, never
/// blocks the run.
async fn probe_source_audio(ffprobe: &str, source: &Path) -> (Option<f64>, Option<u64>) {
    let out = tokio::process::Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "a:0",
            "-show_entries",
            "stream=bit_rate",
            "-show_entries",
            "format=duration",
            "-of",
            "compact",
        ])
        .arg(source)
        .output()
        .await;
    let Ok(o) = out else { return (None, None) };
    if !o.status.success() {
        return (None, None);
    }
    let mut dur = None;
    let mut bps = None;
    for line in String::from_utf8_lossy(&o.stdout).lines() {
        if let Some((_, v)) = line.split_once('=') {
            let v = v.trim();
            if line.contains("stream|") {
                bps = v.parse().ok();
            } else if line.contains("format|") {
                dur = v.parse().ok();
            }
        }
    }
    (dur, bps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_defaults_to_server_with_optional_config() {
        match parse_cli(Vec::<String>::new().into_iter()).unwrap() {
            Cli::Server { cfg_path } => assert_eq!(cfg_path, PathBuf::from("nasjelly.toml")),
            other => panic!("expected server mode, got {other:?}"),
        }
        match parse_cli(["custom.toml".to_string()].into_iter()).unwrap() {
            Cli::Server { cfg_path } => assert_eq!(cfg_path, PathBuf::from("custom.toml")),
            other => panic!("expected server mode, got {other:?}"),
        }
        // historical tolerance: extra arguments after the config path are ignored
        assert!(matches!(
            parse_cli(["a.toml".to_string(), "b".to_string()].into_iter()),
            Ok(Cli::Server { .. })
        ));
    }

    #[test]
    fn cli_subcommand_parses_source_and_optional_config() {
        match parse_cli(["usb-transcode-test".to_string(), "/share/x.mkv".to_string()].into_iter())
            .unwrap()
        {
            Cli::UsbTranscodeTest {
                cfg_path, source, ..
            } => {
                assert_eq!(cfg_path, PathBuf::from("nasjelly.toml"));
                assert_eq!(source, PathBuf::from("/share/x.mkv"));
            }
            other => panic!("expected subcommand mode, got {other:?}"),
        }
        match parse_cli(
            ["usb-transcode-test", "--config", "c.toml", "src.mkv"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap()
        {
            Cli::UsbTranscodeTest {
                cfg_path, source, ..
            } => {
                assert_eq!(cfg_path, PathBuf::from("c.toml"));
                assert_eq!(source, PathBuf::from("src.mkv"));
            }
            other => panic!("expected subcommand mode, got {other:?}"),
        }
    }

    #[test]
    fn cli_subcommand_parses_audio_only_flags() {
        // §12.4/P1 GL1 mode flags
        match parse_cli(
            [
                "usb-transcode-test",
                "--audio-only",
                "--audio-codec",
                "ac3",
                "--audio-channels",
                "6",
                "--window",
                "20",
                "src.ts",
            ]
            .into_iter()
            .map(str::to_string),
        )
        .unwrap()
        {
            Cli::UsbTranscodeTest {
                source,
                audio_only,
                audio_codec,
                audio_channels,
                window_secs,
                ..
            } => {
                assert!(audio_only);
                assert_eq!(source, PathBuf::from("src.ts"));
                assert_eq!(audio_codec.as_deref(), Some("ac3"));
                assert_eq!(audio_channels, Some(6));
                assert_eq!(window_secs, Some(20.0));
            }
            other => panic!("expected subcommand mode, got {other:?}"),
        }
        // defaults: not audio-only, no overrides
        match parse_cli(
            ["usb-transcode-test", "s.mkv"]
                .into_iter()
                .map(str::to_string),
        )
        .unwrap()
        {
            Cli::UsbTranscodeTest {
                audio_only,
                audio_codec,
                audio_channels,
                window_secs,
                ..
            } => {
                assert!(!audio_only);
                assert_eq!(audio_codec, None);
                assert_eq!(audio_channels, None);
                assert_eq!(window_secs, None);
            }
            other => panic!("expected subcommand mode, got {other:?}"),
        }
        // malformed values are usage errors, never panics
        assert!(
            parse_cli(
                ["usb-transcode-test", "--audio-channels", "x", "s.mkv"]
                    .into_iter()
                    .map(str::to_string)
            )
            .is_err()
        );
        assert!(
            parse_cli(
                ["usb-transcode-test", "--window", "abc", "s.mkv"]
                    .into_iter()
                    .map(str::to_string)
            )
            .is_err()
        );
        assert!(
            parse_cli(
                ["usb-transcode-test", "--audio-codec"]
                    .into_iter()
                    .map(str::to_string)
            )
            .is_err()
        );
    }

    #[test]
    fn cli_subcommand_rejects_bad_usage() {
        assert!(parse_cli(["usb-transcode-test".to_string()].into_iter()).is_err()); // no source
        assert!(
            parse_cli(
                ["usb-transcode-test", "a.mkv", "b.mkv"]
                    .into_iter()
                    .map(str::to_string)
            )
            .is_err()
        ); // two sources
        assert!(
            parse_cli(
                ["usb-transcode-test", "--config"]
                    .into_iter()
                    .map(str::to_string)
            )
            .is_err()
        ); // dangling flag
    }
}
