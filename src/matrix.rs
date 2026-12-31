//! Client capability matrix (§12.2 layer 2): a conservative built-in default
//! (`roku-default-2026Q1`) that refines the coarse live `DeviceProfile`, plus an
//! optional JSON override file (`[client] profile_file`).
//!
//! The live profile (layer 1) only matches container + codec *name* strings; the
//! matrix carries the nuance where Main10 and DTS-HD actually live: profile,
//! bit depth, resolution, fps, channel layout. Rules are **default-deny where
//! unverified** (§12.2): a codec with no rule is not directly playable and
//! routes to the ladder's conversion/transcode rungs instead. Seed rows are all
//! flagged `verify` (VERIFY-PER-MODEL) until the §12.7 playbook runs on the
//! physical Roku; results land as dated rows in the plan's evidence table.

use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::probe::Stream;

/// Image-subtitle policy (§12.2/§12.10 #1). Burn-in happens in the video
/// re-encode, so `Burn` forces tier 2; `Drop` keeps tier 0/1 possible without
/// embedded image subs (external `.srt` passthrough is unaffected either way).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PgsPolicy {
    #[default]
    Burn,
    Drop,
}

/// One video codec's direct-playability envelope.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoRule {
    pub codec: String,
    /// Accepted profiles (whitespace/case-insensitive compare, so "Main 10"
    /// matches "Main10"); empty = any profile accepted. An *unknown* stream
    /// profile passes (the matrix cannot refine what ffprobe did not report).
    #[serde(default)]
    pub profiles: Vec<String>,
    #[serde(default = "def_max_width")]
    pub max_width: u32,
    #[serde(default = "def_max_height")]
    pub max_height: u32,
    #[serde(default = "def_max_fps")]
    pub max_fps: u32,
    #[serde(default = "def_max_depth")]
    pub max_bit_depth: u32,
    /// OK as original-container direct play (the live profile still has to
    /// accept container + codec + audio — that stays layer 1's job).
    #[serde(default = "def_true")]
    pub direct: bool,
    /// OK video-copied into our HLS-TS segments (the remux rungs).
    #[serde(default = "def_true")]
    pub ts: bool,
    /// VERIFY-PER-MODEL: this row awaits the §12.7 playbook on the physical unit.
    #[serde(default = "def_true")]
    pub verify: bool,
}

/// Tier-1 conversion target for a denied audio codec (§12.10 #2: 5.1 sources
/// default to AC3 5.1; AAC is the per-client downgrade row).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Target {
    /// `"ac3"` or `"aac"`.
    pub codec: String,
    pub channels: u32,
}

/// One audio codec's direct-playability envelope + conversion target.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioRule {
    pub codec: String,
    #[serde(default = "def_max_channels")]
    pub max_channels: u32,
    #[serde(default)]
    pub max_bit_rate: Option<u64>,
    /// Directly playable (tier 0). `false` = deny → tier-1 conversion with
    /// `target`.
    pub allow: bool,
    /// Conversion target applied when this rule denies (or when the codec has
    /// no rule at all — the caller supplies a default then).
    #[serde(default)]
    pub target: Option<Target>,
    #[serde(default = "def_true")]
    pub verify: bool,
}

/// The full matrix: identity + policy + per-codec rules.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClientMatrix {
    /// Matrix id, recorded in the decision trace (§12.3).
    pub name: String,
    #[serde(default)]
    pub pgs_policy: PgsPolicy,
    #[serde(default)]
    pub video: Vec<VideoRule>,
    #[serde(default)]
    pub audio: Vec<AudioRule>,
}

fn def_max_width() -> u32 {
    1920
}
fn def_max_height() -> u32 {
    1080
}
fn def_max_fps() -> u32 {
    60
}
fn def_max_depth() -> u32 {
    8
}
fn def_max_channels() -> u32 {
    6
}
fn def_true() -> bool {
    true
}

fn vrule(codec: &str) -> VideoRule {
    VideoRule {
        codec: codec.into(),
        profiles: Vec::new(),
        max_width: def_max_width(),
        max_height: def_max_height(),
        max_fps: def_max_fps(),
        max_bit_depth: def_max_depth(),
        direct: true,
        ts: true,
        verify: true,
    }
}

fn arule(codec: &str) -> AudioRule {
    AudioRule {
        codec: codec.into(),
        max_channels: def_max_channels(),
        max_bit_rate: None,
        allow: true,
        target: None,
        verify: true,
    }
}

fn target(codec: &str, channels: u32) -> Target {
    Target {
        codec: codec.into(),
        channels,
    }
}

/// The built-in conservative seed matrix (§12.2). Every row is flagged
/// `verify` until the per-model playbook runs; unlisted codecs default-deny.
pub fn roku_default() -> ClientMatrix {
    let mut h264 = vrule("h264");
    // h264 High/Main ≤1080p60 8-bit: the broad, safe case.
    h264.profiles = vec!["High".into(), "Main".into()];

    let mut hevc = vrule("hevc");
    // HEVC: original-container direct play may work (model-dependent, refined
    // by the 8-bit depth cap — Main10 dies here), but HEVC-in-TS is default-deny
    // until the per-model playbook runs (§12.10 #3).
    hevc.profiles = vec!["Main".into()];
    hevc.ts = false;

    // av1/vp9/mpeg2/mpeg4/xvid: no rules ⇒ default-deny ⇒ tier 2 (§12.2).

    ClientMatrix {
        name: "roku-default-2026Q1".into(),
        pgs_policy: PgsPolicy::Burn,
        video: vec![h264, hevc],
        audio: vec![
            // Directly playable: aac (LC, ≤5.1), ac3 (≤5.1, ≤640k), eac3
            // (partial — allow-with-verify), mp3 (legacy, stereo).
            arule("aac"),
            {
                let mut r = arule("ac3");
                r.max_bit_rate = Some(640_000);
                r
            },
            {
                let mut r = arule("eac3");
                r.max_bit_rate = Some(640_000);
                r
            },
            {
                let mut r = arule("mp3");
                r.max_channels = 2;
                r
            },
            // Denied (the entire point of tier 1): DTS family, TrueHD (+Atmos
            // core-path), FLAC, DST → AC3 5.1 target; Opus → AAC downmix.
            {
                let mut r = arule("dts");
                r.allow = false;
                r.target = Some(target("ac3", 6));
                r
            },
            {
                let mut r = arule("dts-ha");
                r.allow = false;
                r.target = Some(target("ac3", 6));
                r
            },
            {
                let mut r = arule("truehd");
                r.allow = false;
                r.target = Some(target("ac3", 6));
                r
            },
            {
                let mut r = arule("flac");
                r.allow = false;
                r.target = Some(target("ac3", 6));
                r
            },
            {
                let mut r = arule("dst");
                r.allow = false;
                r.target = Some(target("ac3", 6));
                r
            },
            {
                let mut r = arule("opus");
                r.allow = false;
                r.target = Some(target("aac", 2));
                r
            },
        ],
    }
}

impl ClientMatrix {
    /// Built-in matrix, or the override file (JSON, this same shape). A missing
    /// / unreadable / malformed / empty file degrades to the built-in with a
    /// warning instead of bricking startup (§12.2: the override is optional).
    pub fn load_or_default(profile_file: Option<&Path>) -> (ClientMatrix, Vec<String>) {
        let mut warnings = Vec::new();
        let Some(file) = profile_file else {
            return (roku_default(), warnings);
        };
        let mut warn = |msg: String| {
            warnings.push(format!("client matrix override {}: {msg}", file.display()))
        };
        let text = match std::fs::read_to_string(file) {
            Ok(t) => t,
            Err(e) => {
                warn(format!("cannot read: {e}; using built-in"));
                return (roku_default(), warnings);
            }
        };
        match serde_json::from_str::<ClientMatrix>(&text) {
            Ok(m) if !m.video.is_empty() || !m.audio.is_empty() => (m, warnings),
            Ok(_) => {
                warn("is empty; using built-in".into());
                (roku_default(), warnings)
            }
            Err(e) => {
                warn(format!("cannot parse: {e}; using built-in"));
                (roku_default(), warnings)
            }
        }
    }

    pub fn video_rule(&self, codec: &str) -> Option<&VideoRule> {
        self.video
            .iter()
            .find(|r| r.codec.eq_ignore_ascii_case(codec))
    }

    pub fn audio_rule(&self, codec: &str) -> Option<&AudioRule> {
        self.audio
            .iter()
            .find(|r| r.codec.eq_ignore_ascii_case(codec))
    }

    /// §12.2 layer-2 gate for the TS-remux path: a rule must exist
    /// (default-deny where unverified) and pass profile/depth/resolution/fps
    /// refinement.
    pub fn video_ts_ok(&self, v: &Stream) -> bool {
        self.video_rule(&v.codec)
            .map(|r| r.ts && refines_ok(r, v))
            .unwrap_or(false)
    }

    /// Layer-2 gate for original-container direct play. The live profile still
    /// has to accept container + codec + audio (layer 1).
    pub fn video_direct_ok(&self, v: &Stream) -> bool {
        self.video_rule(&v.codec)
            .map(|r| r.direct && refines_ok(r, v))
            .unwrap_or(false)
    }

    /// Audio directly playable per the matrix (tier 0). No rule = deny.
    pub fn audio_direct_ok(&self, a: &Stream) -> bool {
        match self.audio_rule(&a.codec) {
            None => false,
            Some(r) => {
                r.allow
                    && a.channels.map(|c| c <= r.max_channels).unwrap_or(true)
                    && a.bit_rate
                        .map(|b| r.max_bit_rate.map(|m| b <= m).unwrap_or(true))
                        .unwrap_or(true)
            }
        }
    }

    /// Tier-1 conversion target advertised by the rule for `a` (None when the
    /// rule allows the codec as-is or carries no target — the caller then uses
    /// its own default).
    pub fn audio_target(&self, a: &Stream) -> Option<Target> {
        self.audio_rule(&a.codec)
            .and_then(|r| r.target.clone())
            .filter(|_| !self.audio_direct_ok(a))
    }
}

/// Profile/depth/resolution/fps refinement shared by the direct and TS gates.
fn refines_ok(r: &VideoRule, v: &Stream) -> bool {
    // Profile: an unknown stream profile passes (cannot refine); a known one
    // must be listed. Whitespace/case-insensitive ("Main 10" ≡ "main10").
    if !r.profiles.is_empty() {
        if let Some(p) = v.profile.as_deref() {
            let norm = |s: &str| s.to_ascii_lowercase().replace(' ', "");
            if !r.profiles.iter().any(|x| norm(x) == norm(p)) {
                return false;
            }
        }
    }
    if v.bit_depth() > r.max_bit_depth {
        return false;
    }
    if let (Some(w), Some(h)) = (v.width, v.height) {
        if w > r.max_width || h > r.max_height {
            return false;
        }
    }
    if let Some(f) = v.fps() {
        // half-frame tolerance so 59.94/29.97 pass a 60/30 cap
        if f > r.max_fps as f64 + 0.5 {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::StreamKind;

    fn vstream(
        codec: &str,
        profile: Option<&str>,
        pix_fmt: Option<&str>,
        w: u32,
        h: u32,
        fps: Option<&str>,
    ) -> Stream {
        Stream {
            index: 0,
            kind: StreamKind::Video,
            codec: codec.into(),
            language: None,
            title: None,
            channels: None,
            width: Some(w),
            height: Some(h),
            bit_rate: None,
            is_default: true,
            is_forced: false,
            profile: profile.map(Into::into),
            level: None,
            pix_fmt: pix_fmt.map(Into::into),
            avg_frame_rate: fps.map(Into::into),
            sample_rate: None,
            channel_layout: None,
        }
    }

    fn astream(codec: &str, channels: u32, bit_rate: Option<u64>) -> Stream {
        Stream {
            index: 1,
            kind: StreamKind::Audio,
            codec: codec.into(),
            language: None,
            title: None,
            channels: Some(channels),
            width: None,
            height: None,
            bit_rate,
            is_default: true,
            is_forced: false,
            profile: None,
            level: None,
            pix_fmt: None,
            avg_frame_rate: None,
            sample_rate: None,
            channel_layout: None,
        }
    }

    #[test]
    fn h264_envelope() {
        let m = roku_default();
        let ok = vstream(
            "h264",
            Some("High"),
            Some("yuv420p"),
            1920,
            1080,
            Some("24000/1001"),
        );
        assert!(m.video_ts_ok(&ok));
        assert!(m.video_direct_ok(&ok));
        // 4K is outside the seed envelope
        let uhd = vstream(
            "h264",
            Some("High"),
            Some("yuv420p"),
            3840,
            2160,
            Some("30000/1001"),
        );
        assert!(!m.video_ts_ok(&uhd));
        // 120 fps is outside
        let hz120 = vstream(
            "h264",
            Some("High"),
            Some("yuv420p"),
            1920,
            1080,
            Some("120"),
        );
        assert!(!m.video_ts_ok(&hz120));
        // an unlisted profile (Baseline) is denied; unknown profile passes
        let baseline = vstream("h264", Some("Baseline"), Some("yuv420p"), 1280, 720, None);
        assert!(!m.video_ts_ok(&baseline));
        let unknown = vstream("h264", None, None, 1280, 720, None);
        assert!(m.video_ts_ok(&unknown));
        // case/whitespace-insensitive profile match
        let high = vstream("h264", Some("high"), None, 1280, 720, None);
        assert!(m.video_ts_ok(&high));
    }

    #[test]
    fn hevc_is_direct_only_and_8bit_only() {
        let m = roku_default();
        let main8 = vstream(
            "hevc",
            Some("Main"),
            Some("yuv420p"),
            1920,
            800,
            Some("24000/1001"),
        );
        assert!(m.video_direct_ok(&main8)); // MP4/MKV-direct may work (layer 1 refines)
        assert!(!m.video_ts_ok(&main8)); // HEVC-in-TS default-deny (§12.10 #3)
        // The Contact shape: Main10 dies on both paths via the depth cap.
        let main10 = vstream(
            "hevc",
            Some("Main 10"),
            Some("yuv420p10le"),
            1920,
            800,
            Some("24000/1001"),
        );
        assert!(!m.video_direct_ok(&main10));
        assert!(!m.video_ts_ok(&main10));
    }

    #[test]
    fn unlisted_video_codecs_default_deny() {
        let m = roku_default();
        for codec in ["av1", "vp9", "mpeg2", "mpeg4", "xvid", "theora"] {
            let v = vstream(codec, None, None, 1920, 1080, None);
            assert!(!m.video_ts_ok(&v), "{codec} must default-deny");
            assert!(!m.video_direct_ok(&v), "{codec} must default-deny");
        }
    }

    #[test]
    fn audio_envelope_and_targets() {
        let m = roku_default();
        assert!(m.audio_direct_ok(&astream("aac", 6, None)));
        assert!(m.audio_direct_ok(&astream("ac3", 6, Some(448_000))));
        assert!(
            !m.audio_direct_ok(&astream("ac3", 6, Some(768_000))),
            ">640k denied"
        );
        assert!(m.audio_direct_ok(&astream("eac3", 6, None))); // allow-with-verify
        assert!(m.audio_direct_ok(&astream("mp3", 2, None)));
        assert!(
            !m.audio_direct_ok(&astream("mp3", 6, None)),
            "mp3 is stereo-only"
        );
        // Denied family → tier-1 targets (§12.10 #2)
        for codec in ["dts", "dts-ha", "truehd", "flac", "dst"] {
            assert!(
                !m.audio_direct_ok(&astream(codec, 6, None)),
                "{codec} denied"
            );
            let t = m.audio_target(&astream(codec, 6, None)).unwrap();
            assert_eq!((t.codec.as_str(), t.channels), ("ac3", 6), "{codec} target");
        }
        let t = m.audio_target(&astream("opus", 6, None)).unwrap();
        assert_eq!((t.codec.as_str(), t.channels), ("aac", 2));
        // allowed codecs carry no target
        assert!(m.audio_target(&astream("aac", 2, None)).is_none());
        // unknown codecs deny with no matrix target (caller defaults)
        assert!(!m.audio_direct_ok(&astream("wma", 2, None)));
        assert!(m.audio_target(&astream("wma", 2, None)).is_none());
    }

    #[test]
    fn pgs_policy_serde() {
        let m: ClientMatrix =
            serde_json::from_str(r#"{"name":"x","pgs_policy":"drop","video":[],"audio":[]}"#)
                .unwrap();
        assert_eq!(m.pgs_policy, PgsPolicy::Drop);
        assert_eq!(roku_default().pgs_policy, PgsPolicy::Burn);
    }

    #[test]
    fn override_file_loads_and_degrades_gracefully() {
        let dir = std::env::temp_dir();
        let good = dir.join("nasjelly-test-matrix-good.json");
        let bad = dir.join("nasjelly-test-matrix-bad.json");
        std::fs::write(
            &good,
            r#"{"name":"test-override","pgs_policy":"drop",
                "video":[{"codec":"h264","allow":true}],"audio":[]}"#,
        )
        .unwrap();
        std::fs::write(&bad, "{not json").unwrap();

        let (m, w) = ClientMatrix::load_or_default(None);
        assert_eq!(m.name, "roku-default-2026Q1");
        assert!(w.is_empty());

        let (m, w) = ClientMatrix::load_or_default(Some(&good));
        assert_eq!(m.name, "test-override");
        assert_eq!(m.pgs_policy, PgsPolicy::Drop);
        assert!(w.is_empty());

        let (m, w) = ClientMatrix::load_or_default(Some(&bad));
        assert_eq!(m.name, "roku-default-2026Q1");
        assert!(!w.is_empty());

        let (m, w) = ClientMatrix::load_or_default(Some(&dir.join("does-not-exist.json")));
        assert_eq!(m.name, "roku-default-2026Q1");
        assert!(!w.is_empty());

        let _ = std::fs::remove_file(&good);
        let _ = std::fs::remove_file(&bad);
    }
}
