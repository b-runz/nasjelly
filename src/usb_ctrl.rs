//! Finalised control-plane schema and capability-report consumption (step H3a).
//!
//! The framing crate keeps CTRL/SEEK/EVENT payloads opaque; this module owns their
//! concrete shapes on the host side, finalising the provisional schema the skeleton
//! started with. Wire contract with `nasjelly-tcd` (device repo README,
//! `apkbuilds/device/testing/nasjelly-tcd`):
//!
//! # CTRL_REQ commands (frame type `CTRL_REQ`, JSON payload)
//!
//! | `cmd`     | payload                                                            | meaning |
//! |-----------|--------------------------------------------------------------------|---------|
//! | `open`    | `{"cmd":"open","path":str,"profile":Profile}`                      | start a transcode job (provisional shape kept frozen — additive-only changes) |
//! | `close`   | `{"cmd":"close"}`                                                  | graceful teardown of the current session (engine stop, ring drain) |
//! | `caps`    | `{"cmd":"caps"}`                                                   | pull the capability report (also pushed as a startup EVENT) |
//! | `ping`    | `{"cmd":"ping"}`                                                   | liveness probe (reconnect health checks, test harness) |
//!
//! Unknown/missing `cmd` and malformed JSON are answered by the daemon with
//! `{"ok":false,"error":"…"}` — never fatal. `open` while busy → `{"ok":false,
//! "error":"busy"}` (single session in v1).
//!
//! # Profile (the `open` parameter object)
//!
//! Describes the *source* and the desired *output* parameters. Kept exactly at the
//! provisional shape (see [`crate::usb_dev::CodecProfile`]); the output video codec
//! is chosen device-side from `caps.profiles.encode` (today: always `h264_v4l2m2m`),
//! so v1 carries no output-codec field. All fields except `video` are optional.
//!
//! # CTRL_RESP (frame type `CTRL_RESP`, JSON payload)
//!
//! `{"ok":bool,"error":string?}` — [`CtrlAck`] parses tolerantly: `ok` defaults to
//! false when absent, unknown fields (e.g. the daemon's `resp` marker) are ignored.
//!
//! # SEEK (frame type `SEEK`, JSON payload)
//!
//! `{"pos":u64}` — absolute *byte* position in the source, matching the daemon's
//! suggested shape. v1 daemons advertise `features.seek = false` (accept-and-log
//! only), so the host does not rely on it: seeking is done by reopening the session
//! at a host-computed byte offset (see `usb_backend`). [`seek_payload`] is the
//! send-path used only when a future daemon advertises `seek = true`.
//!
//! # EVENT (frame type `EVENT`, JSON payload)
//!
//! v1 events (opaque per the framing contract, interpreted here):
//! - `{"event":"capabilities", …caps…}` — the capability report (nested under a
//!   `caps` key or inlined; [`extract_caps`] accepts both). Auto-ingested into the
//!   appliance cache whenever it arrives.
//! - `{"event":"session","state":"started|finished|stalled|engine_error",…}` —
//!   session lifecycle; `stalled`/`engine_error` are failover hints (step H4).
//!
//! # Capability report (`nasjelly-tcd/caps@0.1`) — consumption rules (H3a)
//!
//! 1. **Fetch/cache**: pulled with `{"cmd":"caps"}` after connect and/or ingested
//!    from the startup EVENT; cached for the connection lifetime in
//!    [`crate::usb_dev::Appliance`]. A fetch failure marks the device DEGRADED
//!    (surfaced in logs/status/test output, step H4) but does not block sessions —
//!    they then run unclamped and any runtime refusal is caught by failover.
//! 2. **Clamp**: `fps ≤ max_fps`, `video_bitrate_kbps ≤ max_video_bitrate_kbps`
//!    (requested default [`DEFAULT_TARGET_VIDEO_BITRATE_KBPS`]); clamps are logged.
//! 3. **Refuse → fallback**: a source whose video codec is not in
//!    `profiles.decode`, whose dimensions exceed `limits.max_width/max_height`, or
//!    whose audio codec is not in `profiles.audio_decode` (cite `audio_note`, e.g.
//!    the DTS→AAC case of §11.7) is refused by [`negotiate`]; the caller falls back
//!    per `[usb_device] fallback_local`. Same for `daemon.proto_version` ≠ the
//!    framing crate's [`nasjelly_tc_proto::frame::VERSION`] and for exceeding
//!    `limits.max_sessions` (enforced in the appliance/registry).
//! 4. **Seek**: `features.seek == false` ⇒ reopen-based seek strategy; `true` ⇒
//!    [`seek_payload`] on the SEEK frame.
//! 5. **STAT cadence**: `limits.stat_tick_ms` is informational; the transport's
//!    silence watchdog uses a fixed deadline far above the ~15 ms tick.

use serde::{Deserialize, Serialize};

use crate::probe::{MediaInfo, Stream};
use crate::usb_dev::CodecProfile;

/// Requested video bitrate when the caller has no better number (matches the
/// daemon's documented default; capped by `limits.max_video_bitrate_kbps`).
pub const DEFAULT_TARGET_VIDEO_BITRATE_KBPS: u64 = 4000;

/// Tolerant view of a CTRL_RESP: `ok` defaults to false, `error` optional, all
/// other fields (e.g. the daemon's `resp` marker) ignored.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CtrlAck {
    #[serde(default)]
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
}

/// SEEK frame payload: absolute byte position in the source (daemon-suggested
/// `{"pos":u64}`). Only meaningful when `features.seek` is true.
pub fn seek_payload(pos: u64) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({ "pos": pos })).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Capability report (schema `nasjelly-tcd/caps@0.1`)
// ---------------------------------------------------------------------------

/// Every caps field defaults: the daemon schema is marked provisional/TBD in places
/// (G2 pending), and a missing field must never break parsing (§9 defensiveness).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct CapsReport {
    /// Schema id, e.g. `nasjelly-tcd/caps@0.1` (checked loosely: major must be 0).
    pub schema: String,
    pub daemon: DaemonInfo,
    /// Operating mode: `transcode` or `echo` (G3 loopback).
    pub mode: String,
    pub transport: TransportCaps,
    pub profiles: Profiles,
    pub limits: Limits,
    pub features: Features,
    pub notes: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct DaemonInfo {
    pub name: String,
    pub version: String,
    /// Framing protocol version the daemon speaks; must equal the proto crate's.
    pub proto_version: u8,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct TransportCaps {
    /// USB interface class of the f_fs function (255 = vendor-specific).
    pub interface_class: u8,
    /// Human note on VID/PID policy (gadget default vs D1-pinned).
    pub vid_pid_policy: String,
    pub bulk_max_packet: BulkMaxPacket,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct BulkMaxPacket {
    pub fs: u16,
    pub hs: u16,
    pub ss: u16,
}

/// One decoder/encoder entry, e.g. `{"codec":"hevc","engine":"v4l2m2m",
/// "device":"/dev/video0","note":"Main10 TBD @G2"}`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ProfileEntry {
    pub codec: String,
    pub engine: String,
    pub device: String,
    pub note: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Profiles {
    pub decode: Vec<ProfileEntry>,
    pub encode: Vec<ProfileEntry>,
    pub audio_decode: Vec<String>,
    pub audio_encode: Vec<String>,
    /// caps@0.2 (§12.4): the appliance can remux video (`-c:v copy`) — required
    /// for tier-1 audio-offload jobs. Older daemons (r5/r6) omit it → false →
    /// the host converts audio locally instead (never a protocol error, §12.7 GL4).
    #[serde(default)]
    pub video_copy: bool,
    /// caps@0.2 (§12.4): audio encoders for tier-1 conversion, e.g. ["aac","ac3"].
    /// Falls back to `audio_encode` when absent (older daemons).
    #[serde(default)]
    pub audio_encoders: Vec<String>,
    /// Operational note shown to operators (e.g. the DTS→AAC rule of §11.7).
    pub audio_note: String,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Limits {
    pub max_width: u32,
    pub max_height: u32,
    pub max_fps: u32,
    pub max_video_bitrate_kbps: u64,
    pub max_sessions: usize,
    pub input_ring_bytes: u64,
    pub stat_tick_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Features {
    pub echo_mode: bool,
    pub seek: bool,
    pub flush: bool,
    pub zlp_auto_append: bool,
}

impl CapsReport {
    /// Extract a caps object from raw CTRL_RESP/EVENT bytes. Accepts the three
    /// shapes the daemon may use: a bare caps object, `{"caps":{…}}`, or an event
    /// object with the caps inlined (`{"event":"capabilities", …}`). The `schema`
    /// field is checked loosely (major version must be 0); everything else is
    /// defaulted rather than rejected.
    pub fn extract(bytes: &[u8]) -> Result<CapsReport, String> {
        let v: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| format!("caps payload is not JSON: {e}"))?;
        let Some(obj) = v.as_object() else {
            return Err("caps payload is not a JSON object".into());
        };
        // Candidate locations, most specific first. Each is tried as a whole
        // object; unknown fields are ignored, so ordering is what disambiguates
        // a wrapped report (`{"caps":{…}}`) from a bare one.
        let mut candidates: Vec<serde_json::Value> = Vec::new();
        if let Some(inner) = obj.get("caps") {
            candidates.push(inner.clone());
        }
        if obj.get("event").and_then(|e| e.as_str()) == Some("capabilities") {
            candidates.push(v.clone());
        }
        candidates.push(v.clone()); // bare caps object
        for cand in &candidates {
            if let Ok(report) = serde_json::from_value::<CapsReport>(cand.clone()) {
                report.check_schema()?;
                return Ok(report);
            }
        }
        Err("no readable capability object in payload".into())
    }

    /// Loose schema check: accept any `nasjelly-tcd/caps@0.x`, reject a future
    /// major version we cannot interpret.
    fn check_schema(&self) -> Result<(), String> {
        let s = self.schema.trim();
        if s.is_empty() {
            return Ok(()); // provisional daemons may omit it
        }
        let Some((name, ver)) = s.split_once('@') else {
            return Err(format!("unknown caps schema {s:?}"));
        };
        if name != "nasjelly-tcd/caps" {
            return Err(format!("foreign caps schema {name:?}"));
        }
        let major = ver.split(['.', '-']).next().unwrap_or("").parse::<u32>();
        match major {
            Ok(0) => Ok(()),
            Ok(m) => Err(format!(
                "caps schema major version {m} unsupported (host implements 0.x)"
            )),
            Err(_) => Err(format!("unparseable caps schema version {ver:?}")),
        }
    }

    /// Does the appliance hardware/software decode this (source) video codec?
    pub fn decodes_video(&self, codec: &str) -> bool {
        self.profiles
            .decode
            .iter()
            .any(|e| e.codec.eq_ignore_ascii_case(codec))
    }

    /// First advertised encoder (v1: the device picks it; we only report/log).
    pub fn default_encoder(&self) -> Option<&ProfileEntry> {
        self.profiles.encode.first()
    }

    /// Can the appliance decode this source audio codec? (`audio_note` explains
    /// gaps like DTS → always re-AAC.)
    pub fn decodes_audio(&self, codec: &str) -> bool {
        self.profiles
            .audio_decode
            .iter()
            .any(|c| c.eq_ignore_ascii_case(codec))
    }

    /// Does the appliance advertise a video encoder for this codec (tier-2 gate,
    /// §12.3: the full-transcode rung needs decodes_video(src) && encodes_video(h264))?
    pub fn encodes_video(&self, codec: &str) -> bool {
        self.profiles
            .encode
            .iter()
            .any(|e| e.codec.eq_ignore_ascii_case(codec))
    }

    /// caps@0.2 tier-1 gate (§12.4/§12.7 GL4): may the appliance take an
    /// audio-only job converting to `codec`? Requires the video-copy marker plus
    /// the target in the advertised encoder list. Older daemons (no `video_copy`)
    /// ⇒ false ⇒ callers convert locally instead — never a protocol error.
    pub fn tier1_audio_ready(&self, codec: &str) -> bool {
        self.profiles.video_copy
            && (self
                .profiles
                .audio_encoders
                .iter()
                .any(|c| c.eq_ignore_ascii_case(codec))
                || self
                    .profiles
                    .audio_encode
                    .iter()
                    .any(|c| c.eq_ignore_ascii_case(codec)))
    }

    /// Apply the limits to an outgoing profile in place. Returns notes describing
    /// every adjustment (logged by the caller). Source-described fields that cannot
    /// be clamped sanely (dimensions) are the caller's refusal territory, see
    /// [`negotiate`]; here we only shrink what *we* requested.
    pub fn clamp(&self, profile: &mut CodecProfile, notes: &mut Vec<String>) {
        let cap = |note: &mut Vec<String>, field: &str, val: &mut Option<u32>, max: u32| {
            if let Some(v) = val {
                if *v > max {
                    note.push(format!("{field} {v} > appliance max {max}, clamped"));
                    *v = max;
                }
            }
        };
        cap(notes, "width", &mut profile.width, self.limits.max_width);
        cap(notes, "height", &mut profile.height, self.limits.max_height);
        cap(notes, "fps", &mut profile.fps, self.limits.max_fps);
        if let Some(b) = &mut profile.video_bitrate_kbps {
            if *b > self.limits.max_video_bitrate_kbps {
                notes.push(format!(
                    "video_bitrate_kbps {b} > appliance max {} , clamped",
                    self.limits.max_video_bitrate_kbps
                ));
                *b = self.limits.max_video_bitrate_kbps;
            }
        }
    }

    /// One-line summary for logs and the test-harness report.
    pub fn summary(&self) -> String {
        let dec: Vec<&str> = self
            .profiles
            .decode
            .iter()
            .map(|e| e.codec.as_str())
            .collect();
        let enc: Vec<&str> = self
            .profiles
            .encode
            .iter()
            .map(|e| e.codec.as_str())
            .collect();
        format!(
            "mode={} daemon={} {} proto=v{} limits={}x{}@{} <= {}kbps sessions={} \
             decode=[{}] encode=[{}] audio_dec=[{}] audio_enc=[{}] seek={} echo={}",
            self.mode,
            self.daemon.name,
            self.daemon.version,
            self.daemon.proto_version,
            self.limits.max_width,
            self.limits.max_height,
            self.limits.max_fps,
            self.limits.max_video_bitrate_kbps,
            self.limits.max_sessions,
            dec.join(","),
            enc.join(","),
            self.profiles.audio_decode.join(","),
            self.profiles.audio_encode.join(","),
            self.features.seek,
            self.features.echo_mode,
        )
    }
}

// ---------------------------------------------------------------------------
// Profile negotiation: MediaInfo (+ chosen audio) + caps → open request profile
// ---------------------------------------------------------------------------

/// Outcome of a successful negotiation: the (possibly clamped) profile to send
/// with `open`, human-readable notes for the log, and the encoder the device will
/// pick (reported, not requested — v1 has no output-codec field).
#[derive(Debug, Clone)]
pub struct Negotiated {
    pub profile: CodecProfile,
    pub notes: Vec<String>,
    pub encoder: Option<String>,
}

/// Decide whether the appliance may take this source, and build the `open` profile.
///
/// Rules (see module docs): refuse on proto-version mismatch, undecodable video
/// codec, oversized source dimensions, or undecodable source audio (citing
/// `audio_note`); clamp fps/bitrate to the advertised limits. `caps = None` means
/// the report could not be fetched (degraded device): the profile goes out
/// unclamped with a warning note, and runtime refusals are caught by failover (H4).
pub fn negotiate(
    info: &MediaInfo,
    audio: Option<&Stream>,
    caps: Option<&CapsReport>,
) -> Result<Negotiated, Vec<String>> {
    let mut reasons = Vec::new();
    let mut notes = Vec::new();
    let Some(video) = info.video() else {
        return Err(vec!["source has no video stream".into()]);
    };
    let mut profile = CodecProfile {
        video: video.codec.to_ascii_lowercase(),
        width: video.width,
        height: video.height,
        fps: None, // framerates are not probed today; the device applies its own cap
        video_bitrate_kbps: Some(DEFAULT_TARGET_VIDEO_BITRATE_KBPS),
        audio_codec: audio.map(|a| a.codec.to_ascii_lowercase()),
        audio_channels: audio.and_then(|a| a.channels),
    };
    let Some(caps) = caps else {
        notes.push("no capability report: profile unclamped (degraded device; refusals caught by failover)".into());
        return Ok(Negotiated {
            profile,
            notes,
            encoder: None,
        });
    };

    if caps.daemon.proto_version != nasjelly_tc_proto::frame::VERSION {
        reasons.push(format!(
            "daemon proto_version {} != host protocol v{}",
            caps.daemon.proto_version,
            nasjelly_tc_proto::frame::VERSION
        ));
    }
    if !caps.decodes_video(&profile.video) {
        reasons.push(format!(
            "video codec {} not in appliance decode list",
            profile.video
        ));
    }
    // Source dimensions describe the *input*; they cannot be clamped, only refused.
    if let (Some(w), Some(h)) = (profile.width, profile.height) {
        if w > caps.limits.max_width || h > caps.limits.max_height {
            reasons.push(format!(
                "source {}x{} exceeds appliance limit {}x{}",
                w, h, caps.limits.max_width, caps.limits.max_height
            ));
        }
    }
    if let Some(a) = audio {
        if !caps.decodes_audio(&a.codec) {
            let note = if caps.profiles.audio_note.is_empty() {
                String::new()
            } else {
                format!(" (appliance note: {})", caps.profiles.audio_note)
            };
            reasons.push(format!(
                "audio codec {} not decodable by appliance{note}",
                a.codec
            ));
        }
    }
    caps.clamp(&mut profile, &mut notes);
    if !reasons.is_empty() {
        return Err(reasons);
    }
    let encoder = caps.default_encoder().map(|e| e.codec.clone());
    Ok(Negotiated {
        profile,
        notes,
        encoder,
    })
}

// ---------------------------------------------------------------------------
// EVENT interpretation
// ---------------------------------------------------------------------------

/// Parsed EVENT payload. The raw bytes are kept so callers can log/inspect details
/// the v1 schema leaves open.
#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub kind: EventKind,
    pub raw: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    /// `{"event":"capabilities", …}` — auto-ingested into the caps cache.
    Capabilities,
    /// `{"event":"session","state":"started"|"finished"|"stalled"|"engine_error"}`.
    SessionStarted,
    SessionFinished,
    SessionStalled,
    EngineError,
    /// Anything else (future/probe payloads): kind carried as the raw `event` value.
    Other(String),
}

impl SessionEvent {
    /// Tolerant parse; `None` when the payload is not a JSON object with an
    /// `event` string (logged-and-dropped territory, never fatal).
    pub fn parse(bytes: &[u8]) -> Option<SessionEvent> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let obj = v.as_object()?;
        let event = obj.get("event")?.as_str()?;
        let kind = if event == "capabilities" {
            EventKind::Capabilities
        } else if event == "session" {
            match obj.get("state").and_then(|s| s.as_str()).unwrap_or("") {
                "started" => EventKind::SessionStarted,
                "finished" => EventKind::SessionFinished,
                "stalled" => EventKind::SessionStalled,
                "engine_error" => EventKind::EngineError,
                other => EventKind::Other(format!("session/{other}")),
            }
        } else {
            EventKind::Other(event.to_string())
        };
        Some(SessionEvent {
            kind,
            raw: bytes.to_vec(),
        })
    }

    /// True for the events that should push a session towards failover (H4).
    pub fn is_failover_hint(&self) -> bool {
        matches!(
            self.kind,
            EventKind::SessionStalled | EventKind::EngineError
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{Stream, StreamKind};

    /// The canonical caps JSON from the device README, lightly trimmed.
    const CAPS_JSON: &str = r#"{
      "schema": "nasjelly-tcd/caps@0.1",
      "daemon": {"name":"nasjelly-tcd","version":"0.1.0","proto_version":1},
      "mode": "transcode",
      "transport": {"interface_class":255,"vid_pid_policy":"gadget-default",
                    "bulk_max_packet":{"fs":64,"hs":512,"ss":1024}},
      "profiles": {
        "decode":[{"codec":"h264","engine":"v4l2m2m","device":"/dev/video0"},
                  {"codec":"hevc","engine":"v4l2m2m","device":"/dev/video0","note":"Main10 TBD @G2"}],
        "encode":[{"codec":"h264","engine":"v4l2m2m","device":"/dev/video1"}],
        "audio_decode":["aac","ac3","mp3","opus","flac","vorbis"],
        "audio_encode":["aac"],
        "audio_note":"DTS/DTS-HD not decodable -> always re-encode to AAC"
      },
      "limits": {"max_width":1920,"max_height":1080,"max_fps":30,
                 "max_video_bitrate_kbps":8000,"max_sessions":1,
                 "input_ring_bytes":8388608,"stat_tick_ms":15},
      "features": {"echo_mode":true,"seek":false,"flush":true,"zlp_auto_append":false}
    }"#;

    fn caps() -> CapsReport {
        CapsReport::extract(CAPS_JSON.as_bytes()).unwrap()
    }

    fn media(vcodec: &str, acodec: &str) -> (MediaInfo, Stream) {
        let info = MediaInfo {
            duration_secs: 100.0,
            bit_rate: None,
            size: 0,
            streams: vec![
                Stream {
                    index: 0,
                    kind: StreamKind::Video,
                    codec: vcodec.into(),
                    language: None,
                    title: None,
                    channels: None,
                    width: Some(1920),
                    height: Some(800),
                    bit_rate: None,
                    is_default: true,
                    is_forced: false,
                    profile: None,
                    level: None,
                    pix_fmt: None,
                    avg_frame_rate: None,
                    sample_rate: None,
                    channel_layout: None,
                },
                Stream {
                    index: 1,
                    kind: StreamKind::Audio,
                    codec: acodec.into(),
                    language: None,
                    title: None,
                    channels: Some(6),
                    width: None,
                    height: None,
                    bit_rate: None,
                    is_default: true,
                    is_forced: false,
                    profile: None,
                    level: None,
                    pix_fmt: None,
                    avg_frame_rate: None,
                    sample_rate: None,
                    channel_layout: None,
                },
            ],
        };
        let audio = info.streams[1].clone();
        (info, audio)
    }

    #[test]
    fn extracts_the_canonical_report() {
        let c = caps();
        assert_eq!(c.daemon.proto_version, 1);
        assert_eq!(c.mode, "transcode");
        assert!(c.decodes_video("HEVC")); // case-insensitive
        assert!(c.decodes_video("h264"));
        assert!(!c.decodes_video("vp9"));
        assert!(c.decodes_audio("aac"));
        assert!(!c.decodes_audio("dts"));
        assert_eq!(c.default_encoder().unwrap().codec, "h264");
        assert!(!c.features.seek);
        assert_eq!(c.limits.max_video_bitrate_kbps, 8000);
        assert!(c.summary().contains("mode=transcode"));
    }

    #[test]
    fn extracts_wrapped_and_inlined_shapes() {
        // {"caps": {…}} (CTRL_RESP carrier)
        let wrapped = format!(r#"{{"ok":true,"caps":{}}}"#, CAPS_JSON);
        let c = CapsReport::extract(wrapped.as_bytes()).unwrap();
        assert_eq!(c.daemon.name, "nasjelly-tcd");
        // {"event":"capabilities", …inlined…} (EVENT carrier)
        let inlined = format!(
            r#"{{"event":"capabilities",{}}}"#,
            &CAPS_JSON[1..CAPS_JSON.len() - 1]
        );
        let c = CapsReport::extract(inlined.as_bytes()).unwrap();
        assert_eq!(c.limits.max_fps, 30);
        // bare object
        let c = CapsReport::extract(CAPS_JSON.as_bytes()).unwrap();
        assert_eq!(c.transport.interface_class, 255);
    }

    #[test]
    fn rejects_foreign_or_unparseable_caps() {
        assert!(CapsReport::extract(b"not json").is_err());
        assert!(CapsReport::extract(br#"{"schema":"other/thing@0.1"}"#).is_err());
        assert!(CapsReport::extract(br#"{"schema":"nasjelly-tcd/caps@1.0"}"#).is_err());
        // missing everything: still parses (all fields default), schema check passes
        let c = CapsReport::extract(b"{}").unwrap();
        assert_eq!(c.daemon.proto_version, 0);
        assert!(!c.decodes_video("h264"));
    }

    #[test]
    fn negotiates_the_contact_shape() {
        let (info, audio) = media("hevc", "aac");
        let n = negotiate(&info, Some(&audio), Some(&caps())).unwrap();
        assert_eq!(n.profile.video, "hevc");
        assert_eq!(n.profile.width, Some(1920));
        assert_eq!(n.profile.height, Some(800));
        assert_eq!(
            n.profile.video_bitrate_kbps,
            Some(DEFAULT_TARGET_VIDEO_BITRATE_KBPS)
        );
        assert_eq!(n.encoder.as_deref(), Some("h264"));
        assert!(n.notes.is_empty());
    }

    #[test]
    fn refuses_dts_citing_the_audio_note() {
        let (info, audio) = media("hevc", "dts");
        let errs = negotiate(&info, Some(&audio), Some(&caps())).unwrap_err();
        assert_eq!(errs.len(), 1);
        assert!(errs[0].contains("dts"), "{errs:?}");
        assert!(errs[0].contains("always re-encode to AAC"), "{errs:?}");
    }

    #[test]
    fn refuses_unknown_video_and_oversize_sources() {
        let (info, audio) = media("vp9", "aac");
        let errs = negotiate(&info, Some(&audio), Some(&caps())).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("vp9")));
        // 4K source over a 1080p-capped appliance
        let (mut info, audio) = media("hevc", "aac");
        info.streams[0].width = Some(3840);
        info.streams[0].height = Some(2160);
        let errs = negotiate(&info, Some(&audio), Some(&caps())).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("3840x2160")), "{errs:?}");
    }

    #[test]
    fn refuses_proto_mismatch_but_not_missing_audio() {
        let mut c = caps();
        c.daemon.proto_version = 2;
        let (info, audio) = media("hevc", "aac");
        let errs = negotiate(&info, Some(&audio), Some(&c)).unwrap_err();
        assert!(errs.iter().any(|e| e.contains("proto_version")));
        // no audio chosen: perfectly valid (video-only transcode)
        let n = negotiate(&info, None, Some(&caps())).unwrap();
        assert_eq!(n.profile.audio_codec, None);
    }

    #[test]
    fn clamps_requests_to_the_limits() {
        let mut p = CodecProfile {
            video: "hevc".into(),
            width: Some(1920),
            height: Some(1080),
            fps: Some(60),
            video_bitrate_kbps: Some(20_000),
            audio_codec: Some("aac".into()),
            audio_channels: Some(2),
        };
        let mut notes = Vec::new();
        caps().clamp(&mut p, &mut notes);
        assert_eq!(p.fps, Some(30));
        assert_eq!(p.video_bitrate_kbps, Some(8000));
        assert_eq!(notes.len(), 2);
        assert!(notes.iter().all(|n| n.contains("clamped")));
    }

    #[test]
    fn degraded_negotiation_passes_unclamped_with_a_note() {
        let (info, audio) = media("vp9", "dts"); // would normally be refused
        let n = negotiate(&info, Some(&audio), None).unwrap();
        assert_eq!(n.profile.video, "vp9");
        assert_eq!(n.encoder, None);
        assert!(n.notes.iter().any(|n| n.contains("unclamped")));
    }

    #[test]
    fn seek_payload_is_the_daemon_suggested_shape() {
        let v: serde_json::Value = serde_json::from_slice(&seek_payload(12345)).unwrap();
        assert_eq!(v["pos"], 12345);
    }

    #[test]
    fn parses_session_events() {
        let mk = |s: &str| SessionEvent::parse(s.as_bytes()).unwrap();
        assert_eq!(
            mk(r#"{"event":"capabilities"}"#).kind,
            EventKind::Capabilities
        );
        assert_eq!(
            mk(r#"{"event":"session","state":"started"}"#).kind,
            EventKind::SessionStarted
        );
        assert_eq!(
            mk(r#"{"event":"session","state":"stalled"}"#).kind,
            EventKind::SessionStalled
        );
        assert_eq!(
            mk(r#"{"event":"session","state":"engine_error"}"#).kind,
            EventKind::EngineError
        );
        assert!(mk(r#"{"event":"session","state":"stalled"}"#).is_failover_hint());
        assert!(!mk(r#"{"event":"session","state":"finished"}"#).is_failover_hint());
        assert_eq!(
            mk(r#"{"event":"thermal","level":2}"#).kind,
            EventKind::Other("thermal".into())
        );
        assert!(SessionEvent::parse(b"junk").is_none());
        assert!(SessionEvent::parse(br#"{"no_event":1}"#).is_none());
    }
}
