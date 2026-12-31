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
    UsbTranscodeTest { cfg_path: PathBuf, source: PathBuf },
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
        while let Some(a) = args.next() {
            match a.as_str() {
                "--config" | "-c" => match args.next() {
                    Some(p) => cfg_path = PathBuf::from(p),
                    None => return Err("--config needs a path".into()),
                },
                other => {
                    if source.is_some() {
                        return Err(format!("unexpected argument {other:?}"));
                    }
                    source = Some(PathBuf::from(other));
                }
            }
        }
        let source = source.ok_or("usage: nasjelly usb-transcode-test [--config PATH] SOURCE")?;
        Ok(Cli::UsbTranscodeTest { cfg_path, source })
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
        Ok(Cli::UsbTranscodeTest { cfg_path, source }) => {
            run_usb_transcode_test(&cfg_path, &source).await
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
/// TODO(H3): derive codec params from ffprobe + the client profile instead of the
/// fixed placeholder below; hand the output stream to the real HLS/fMP4 machinery;
/// add seek and mid-film stall checks. TODO(H4): failover to local transcode when
/// the appliance disappears mid-stream (currently: hard error).
async fn run_usb_transcode_test(cfg_path: &Path, source: &Path) {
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
        // Placeholder profile covering the §11.7 Contact case shape (10-bit HEVC
        // source in, H.264/AAC out); H3 replaces it with probed + negotiated params.
        let profile = CodecProfile {
            video: "h264".into(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(30),
            video_bitrate_kbps: Some(4000),
            audio_codec: Some("aac".into()),
            audio_channels: Some(2),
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

        // Drain transcoded output concurrently while feeding input, otherwise the
        // device ring fills and credit gating stalls the writer.
        let mut out = session.output_stream();
        let drain = tokio::spawn(async move {
            let mut n = 0u64;
            while let Some(chunk) = out.recv().await {
                n += chunk.len() as u64;
            }
            n
        });

        const PUSH_CAP: u64 = 8 * 1024 * 1024; // bounded prefix; whole-file streaming is H3
        let mut file = match tokio::fs::File::open(source).await {
            Ok(f) => f,
            Err(e) => {
                eprintln!("cannot read {}: {e}", source.display());
                std::process::exit(1);
            }
        };
        let mut buf = vec![0u8; 256 * 1024];
        let mut sent = 0u64;
        let mut stream_err = None;
        while sent < PUSH_CAP {
            let n = match file.read(&mut buf).await {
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
        println!("OK — skeleton passed; H3 adds packaging/seek semantics, H4 failover");
        std::process::exit(0);
    }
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
            Cli::UsbTranscodeTest { cfg_path, source } => {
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
            Cli::UsbTranscodeTest { cfg_path, source } => {
                assert_eq!(cfg_path, PathBuf::from("c.toml"));
                assert_eq!(source, PathBuf::from("src.mkv"));
            }
            other => panic!("expected subcommand mode, got {other:?}"),
        }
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
