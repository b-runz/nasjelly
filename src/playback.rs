//! Decides how a playback request is served: direct play, HLS remux (video copy,
//! optionally converting audio), or — with the §12 playback ladder enabled —
//! a full video transcode through the USB appliance. The ladder makes the
//! cheapest correct mode the default per request (§12.3): tier 0 direct,
//! tier 1 audio-offload, tier 2 full transcode; `Unplayable` only when no
//! backend can serve the item.

use serde::Deserialize;
use std::path::Path;

use crate::matrix::{ClientMatrix, PgsPolicy, Target};
use crate::probe::{MediaInfo, Stream, StreamKind};
use crate::usb_ctrl::CapsReport;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DeviceProfile {
    pub direct_play_profiles: Vec<DirectPlayProfile>,
    pub transcoding_profiles: Vec<TranscodingProfile>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct DirectPlayProfile {
    pub container: Option<String>,
    #[serde(rename = "Type")]
    pub kind: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "PascalCase", default)]
pub struct TranscodingProfile {
    pub container: Option<String>,
    #[serde(rename = "Type")]
    pub kind: Option<String>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub protocol: Option<String>,
    pub max_audio_channels: Option<String>,
}

/// Matches a comma separated codec/container list. An empty or missing list allows anything.
fn list_allows(list: &Option<String>, value: &str) -> bool {
    match list.as_deref().map(str::trim) {
        None | Some("") => true,
        Some(l) => l.split(',').any(|v| v.trim().eq_ignore_ascii_case(value)),
    }
}

fn list_contains(list: &Option<String>, value: &str) -> bool {
    match list.as_deref() {
        None => false,
        Some(l) => l.split(',').any(|v| v.trim().eq_ignore_ascii_case(value)),
    }
}

/// Container names (as Jellyfin uses them) a file extension may be matched as.
pub fn container_names(path: &Path) -> Vec<&'static str> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "mkv" => vec!["mkv", "matroska"],
        "webm" => vec!["webm"],
        "mp4" => vec!["mp4"],
        "m4v" => vec!["m4v", "mp4"],
        "mov" => vec!["mov"],
        "ts" => vec!["ts", "mpegts"],
        "m2ts" => vec!["m2ts", "ts"],
        "avi" => vec!["avi"],
        "mpg" | "mpeg" => vec!["mpeg", "mpg"],
        "wmv" => vec!["wmv", "asf"],
        "flv" => vec!["flv"],
        _ => vec![],
    }
}

/// The container value reported to the Roku (it echoes it back on the stream URL).
pub fn primary_container(path: &Path) -> String {
    container_names(path)
        .first()
        .copied()
        .unwrap_or("mkv")
        .to_string()
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioOut {
    Copy,
    Ac3 { channels: u32 },
    Aac { channels: u32 },
}

/// Who converts the audio in a tier-1 audio-offload job (§12.3/§12.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioBackend {
    /// Local ffmpeg (always available; the legacy path).
    Local,
    /// The USB appliance — only when caps@0.2 advertises `video_copy` plus the
    /// target encoder; older daemons degrade to [`AudioBackend::Local`].
    Appliance,
}

/// Who performs the video re-encode of a tier-2 job (§12.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoBackend {
    /// Appliance `h264_v4l2m2m` path (the proven G4 route).
    Appliance,
    /// Local path per `fallback_local` — today the remux machinery (video copy);
    /// a real local video transcode lands with §12.9 P2.
    Local,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    DirectPlay,
    /// Remux into HLS/TS, copying video. `audio` says what happens to the chosen
    /// audio track; `audio_backend` says who converts it (`None` = nothing to
    /// convert). `reasons` carries the decision trace (§12.3).
    Remux {
        audio: Option<AudioOut>,
        audio_backend: Option<AudioBackend>,
        reasons: Vec<String>,
    },
    /// Tier 2 (§12.3): video re-encode required — the appliance path, or (per
    /// `fallback_local`) the local one.
    Transcode {
        audio: Option<AudioOut>,
        video_backend: VideoBackend,
        reasons: Vec<String>,
    },
    /// Would need video re-encoding but no backend is available (ladder off,
    /// or no appliance and local disabled).
    Unplayable {
        reasons: Vec<String>,
    },
}

/// Layer-1 helper: the HLS/TS transcoding profile the client sent, if any.
fn ts_profile(profile: &DeviceProfile) -> Option<&TranscodingProfile> {
    profile.transcoding_profiles.iter().find(|p| {
        p.kind
            .as_deref()
            .map(|k| k.eq_ignore_ascii_case("video"))
            .unwrap_or(true)
            && p.protocol
                .as_deref()
                .map(|x| x.eq_ignore_ascii_case("hls"))
                .unwrap_or(false)
            && p.container
                .as_deref()
                .map(|c| c.eq_ignore_ascii_case("ts"))
                .unwrap_or(false)
    })
}

/// Layer-1 helper: does the live profile accept this video codec for the TS path?
fn ts_video_ok(profile: &DeviceProfile, video: &Stream) -> bool {
    match ts_profile(profile) {
        Some(p) => list_contains(&p.video_codec, &video.codec),
        // no profile: Roku plays h264/hevc in HLS
        None => matches!(video.codec.as_str(), "h264" | "hevc"),
    }
}

/// Layer-1 helper: coarse direct-play match (container + video + audio codec
/// lists). Returns `(ok, reasons)` — `ok` iff no reason was recorded.
fn direct_play_match(
    containers: &[&str],
    video: &Stream,
    audio: Option<&Stream>,
    profile: &DeviceProfile,
) -> (bool, Vec<String>) {
    let mut reasons = Vec::new();
    let video_profiles: Vec<&DirectPlayProfile> = profile
        .direct_play_profiles
        .iter()
        .filter(|p| {
            p.kind
                .as_deref()
                .map(|k| k.eq_ignore_ascii_case("video"))
                .unwrap_or(true)
        })
        .collect();
    let container_ok: Vec<&&DirectPlayProfile> = video_profiles
        .iter()
        .filter(|p| containers.iter().any(|c| list_contains(&p.container, c)))
        .collect();
    if container_ok.is_empty() {
        reasons.push("ContainerNotSupported".into());
    }
    let video_ok: Vec<&&&DirectPlayProfile> = container_ok
        .iter()
        .filter(|p| list_allows(&p.video_codec, &video.codec))
        .collect();
    if !container_ok.is_empty() && video_ok.is_empty() {
        reasons.push("VideoCodecNotSupported".into());
    }
    let audio_ok = video_ok.iter().any(|p| {
        audio
            .map(|a| list_allows(&p.audio_codec, &a.codec))
            .unwrap_or(true)
    });
    if !video_ok.is_empty() && !audio_ok {
        reasons.push("AudioCodecNotSupported".into());
    }
    (reasons.is_empty(), reasons)
}

/// Legacy decision (ladder off): profile-string matching only — the historical
/// behaviour, kept byte-identical in semantics behind `[client] ladder = false`.
pub fn decide(
    path: &Path,
    info: &MediaInfo,
    audio: Option<&Stream>,
    profile: &DeviceProfile,
) -> Decision {
    let containers = container_names(path);
    let Some(video) = info.video() else {
        return Decision::Unplayable {
            reasons: vec!["VideoCodecNotSupported".into()],
        };
    };

    let (ok, mut reasons) = direct_play_match(&containers, video, audio, profile);
    if ok {
        return Decision::DirectPlay;
    }

    // Remux: the HLS/TS profile must accept the video codec as-is.
    if !ts_video_ok(profile, video) {
        if !reasons.contains(&"VideoCodecNotSupported".to_string()) {
            reasons.push("VideoCodecNotSupported".into());
        }
        return Decision::Unplayable { reasons };
    }

    let ts = ts_profile(profile);
    let audio_out = audio.map(|a| {
        let max_channels = ts
            .and_then(|p| p.max_audio_channels.as_deref())
            .and_then(|c| c.parse::<u32>().ok())
            .unwrap_or(2);
        let src_channels = a.channels.unwrap_or(2);
        let accepted = ts.map(|p| p.audio_codec.clone()).unwrap_or(None);
        if list_contains(&accepted, &a.codec) && src_channels <= max_channels.max(2) {
            AudioOut::Copy
        } else if list_contains(&accepted, "ac3") && max_channels > 2 && src_channels > 2 {
            // ac3_fixed is integer-only, which matters on CPUs without an FPU
            AudioOut::Ac3 {
                channels: src_channels.min(max_channels).min(6),
            }
        } else {
            AudioOut::Aac { channels: 2 }
        }
    });
    let audio_backend = match audio_out {
        Some(AudioOut::Ac3 { .. }) | Some(AudioOut::Aac { .. }) => Some(AudioBackend::Local),
        _ => None, // no track, or copy: nothing to convert
    };
    Decision::Remux {
        audio: audio_out,
        audio_backend,
        reasons,
    }
}

// ---------------------------------------------------------------------------
// The §12 playback ladder (P0): tier 0 direct / tier 1 audio-offload /
// tier 2 full transcode, with the client matrix refining the coarse live
// profile. Enabled by `[client] ladder = true`; the legacy [`decide`] above
// stays the default until GL3 validates the ladder on the physical Roku.
// ---------------------------------------------------------------------------

/// Everything [`decide_ladder`] needs beyond the media itself (§12.3).
pub struct LadderCtx<'a> {
    /// Layer 1: the live `DeviceProfile` from the playbackinfo request.
    pub profile: &'a DeviceProfile,
    /// Layer 2: the client matrix (built-in or override file).
    pub matrix: &'a ClientMatrix,
    /// Effective PGS policy (config override wins over the matrix default).
    pub pgs_policy: PgsPolicy,
    /// Connected appliance caps; `None` = absent/disabled, or a daemon too old
    /// for caps@0.2 tier-1 gating (§12.4 — degrades to local, never an error).
    pub appliance: Option<&'a CapsReport>,
    /// `[usb_device] fallback_local`: the local path is tier 2's last resort.
    pub fallback_local: bool,
}

/// §12.3 track selection: explicit `audiostreamindex` wins (it gets converted
/// when not directly playable); else the first directly-playable track — same
/// language as the default preferred; else the default/primary track is
/// converted. `exposed` pairs (Roku index, ffprobe index), as `stream_list`
/// builds them.
pub fn select_audio<'a>(
    info: &'a MediaInfo,
    exposed: &[(usize, usize)],
    requested: Option<usize>,
    matrix: &ClientMatrix,
) -> Option<(usize, &'a Stream)> {
    let ffprobe_of = |e: usize| exposed.iter().find(|(x, _)| *x == e).map(|(_, f)| *f);
    let stream_at = |f: usize| {
        info.streams
            .iter()
            .find(|s| s.index == f && s.kind == StreamKind::Audio)
    };

    // explicit request wins
    if let Some(r) = requested.filter(|r| exposed.iter().any(|(e, _)| *e == *r))
        && let Some(s) = ffprobe_of(r).and_then(stream_at)
    {
        return Some((r, s));
    }

    let default_expanded = exposed
        .iter()
        .find(|(_, f)| stream_at(*f).map(|s| s.is_default).unwrap_or(false))
        .map(|(e, _)| *e);
    let default_lang = default_expanded
        .and_then(ffprobe_of)
        .and_then(stream_at)
        .and_then(|s| s.language.clone());

    // first directly-playable track; same language as the default first
    let mut other_lang: Option<(usize, &Stream)> = None;
    for (e, f) in exposed {
        if let Some(s) = stream_at(*f)
            && matrix.audio_direct_ok(s)
        {
            if default_lang.is_none() || s.language == default_lang {
                return Some((*e, s));
            }
            if other_lang.is_none() {
                other_lang = Some((*e, s));
            }
        }
    }

    // else default/primary (it gets converted down the ladder)
    other_lang.or_else(|| {
        default_expanded
            .or_else(|| exposed.first().map(|(e, _)| *e))
            .and_then(|e| ffprobe_of(e).and_then(stream_at).map(|s| (e, s)))
    })
}

/// Tier-1 conversion default for codecs the matrix carries no rule for
/// (default-deny): 5.1-class sources → AC3 5.1 (§12.10 #2), else AAC stereo.
fn default_target(a: &Stream) -> Target {
    let ch = a.channels.unwrap_or(2);
    if ch > 2 {
        Target {
            codec: "ac3".into(),
            channels: ch.min(6),
        }
    } else {
        Target {
            codec: "aac".into(),
            channels: 2,
        }
    }
}

/// Map a conversion target to the output spec. Stereo sources always land on
/// AAC 2.0 (the legacy rule — ac3_fixed integer concerns and weak-client
/// downmix safety); wider sources keep their channel count up to 5.1.
fn target_to_audio_out(t: &Target, src_channels: u32) -> AudioOut {
    let ch = src_channels.min(t.channels).min(6);
    if t.codec.eq_ignore_ascii_case("ac3") && ch > 2 {
        AudioOut::Ac3 { channels: ch }
    } else {
        AudioOut::Aac {
            channels: ch.min(2),
        }
    }
}

/// Layer-1 copy check for a remuxed audio track: the TS profile must accept the
/// codec within its channel cap (mirrors the legacy logic).
fn layer1_audio_copy_ok(profile: &DeviceProfile, a: &Stream) -> bool {
    let Some(ts) = ts_profile(profile) else {
        return false;
    };
    let max_channels = ts
        .max_audio_channels
        .as_deref()
        .and_then(|c| c.parse::<u32>().ok())
        .unwrap_or(2);
    list_contains(&ts.audio_codec, &a.codec) && a.channels.unwrap_or(2) <= max_channels.max(2)
}

/// What happens to the chosen audio track in a remux/transcode job: `Copy`
/// when both layers accept it, otherwise the tier-1 conversion target (§12.10
/// #2) with backend gating (§12.4: appliance only when caps@0.2 advertises
/// `video_copy` + the target encoder; older daemons → local, silently).
/// Returns `(audio_out, audio_backend, trace_reasons)`.
fn audio_plan(
    audio: Option<&Stream>,
    ctx: &LadderCtx,
) -> (Option<AudioOut>, Option<AudioBackend>, Vec<String>) {
    let Some(a) = audio else {
        return (None, None, Vec::new());
    };
    if ctx.matrix.audio_direct_ok(a) && layer1_audio_copy_ok(ctx.profile, a) {
        return (Some(AudioOut::Copy), None, vec!["audio:copy".into()]);
    }
    let target = ctx
        .matrix
        .audio_target(a)
        .unwrap_or_else(|| default_target(a));
    let out = target_to_audio_out(&target, a.channels.unwrap_or(2));
    let target_codec = match &out {
        AudioOut::Ac3 { .. } => "ac3",
        AudioOut::Aac { .. } => "aac",
        AudioOut::Copy => "copy",
    };
    let channels = match &out {
        AudioOut::Ac3 { channels } | AudioOut::Aac { channels } => *channels,
        AudioOut::Copy => 0,
    };
    let backend = match ctx.appliance {
        Some(caps) if caps.tier1_audio_ready(target_codec) => AudioBackend::Appliance,
        _ => AudioBackend::Local,
    };
    (
        Some(out),
        Some(backend),
        vec![
            format!("AudioCodecNotSupported:{}", a.codec),
            format!("target:{target_codec}-{channels}"),
        ],
    )
}

/// Tier 2 (§12.3): full video transcode. Backend order: appliance (must decode
/// the source video and encode h264) → local per `fallback_local` → `Unplayable`
/// when neither is available.
fn tier2(
    video: &Stream,
    audio: Option<&Stream>,
    ctx: &LadderCtx,
    mut reasons: Vec<String>,
) -> Decision {
    let (audio_out, _audio_backend, at) = audio_plan(audio, ctx);
    reasons.extend(at);
    let video_backend = match ctx.appliance {
        Some(caps) if caps.decodes_video(&video.codec) && caps.encodes_video("h264") => {
            VideoBackend::Appliance
        }
        _ if ctx.fallback_local => VideoBackend::Local,
        _ => {
            reasons.push("NoTranscodeBackend".into());
            return Decision::Unplayable { reasons };
        }
    };
    Decision::Transcode {
        audio: audio_out,
        video_backend,
        reasons,
    }
}

/// The §12.3 ladder: per playback request, pick the cheapest correct mode.
///
/// ```text
/// video ok && audio ok            → tier 0 DIRECT (DirectPlay, else Remux-copy)
/// video ok, audio not ok          → tier 1 AUDIO-OFFLOAD (Remux + conversion)
/// otherwise                       → tier 2 FULL TRANSCODE (appliance ± audio;
///                                   local per fallback_local; Unplayable only
///                                   when no appliance AND local disabled)
/// ```
///
/// Subtitle burn-in requirement (embedded image subs with `pgs_policy = burn`)
/// forces tier 2 — the burn filter lives in the video re-encode (§12.3).
pub fn decide_ladder(
    path: &Path,
    info: &MediaInfo,
    audio: Option<&Stream>,
    ctx: &LadderCtx,
) -> Decision {
    let containers = container_names(path);
    let Some(video) = info.video() else {
        return Decision::Unplayable {
            reasons: vec!["VideoCodecNotSupported".into()],
        };
    };

    // decision trace (§12.3): which matrix governed this request
    let mut reasons = vec![format!("matrix:{}", ctx.matrix.name)];

    // layer 1: coarse live-profile checks
    let (direct_ok, direct_reasons) = direct_play_match(&containers, video, audio, ctx.profile);

    // layer 2: matrix refinement (profile/depth/resolution/fps nuance)
    let video_direct = ctx.matrix.video_direct_ok(video);
    let video_ts = ctx.matrix.video_ts_ok(video);
    let audio_direct = audio.map(|a| ctx.matrix.audio_direct_ok(a)).unwrap_or(true);

    // PGS policy: burn-in forces tier 2 (§12.3); drop keeps tier 0/1 possible.
    if ctx.pgs_policy == PgsPolicy::Burn && info.streams.iter().any(|s| s.is_image_subtitle()) {
        reasons.push("PgsBurnRequired".into());
        return tier2(video, audio, ctx, reasons);
    }

    // tier 0: direct play (cheapest correct mode)
    if direct_ok && video_direct && audio_direct {
        return Decision::DirectPlay;
    }
    reasons.extend(direct_reasons);

    // tier 0/1: remux (video copied into TS)
    if video_ts && ts_video_ok(ctx.profile, video) {
        let (audio_out, audio_backend, at) = audio_plan(audio, ctx);
        reasons.extend(at);
        return Decision::Remux {
            audio: audio_out,
            audio_backend,
            reasons,
        };
    }
    if !video_ts {
        reasons.push(format!("VideoNotDirectPlayable:{}", video.codec));
    }

    // tier 2: full transcode
    tier2(video, audio, ctx, reasons)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::matrix::roku_default;
    use crate::probe::StreamKind;
    use crate::usb_ctrl::{CapsReport, ProfileEntry, Profiles};

    fn stream(index: usize, kind: StreamKind, codec: &str, channels: Option<u32>) -> Stream {
        Stream {
            index,
            kind,
            codec: codec.into(),
            language: None,
            title: None,
            channels,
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
        }
    }

    fn info(vcodec: &str, acodec: &str, channels: u32) -> MediaInfo {
        MediaInfo {
            duration_secs: 100.0,
            bit_rate: None,
            size: 0,
            streams: vec![
                stream(0, StreamKind::Video, vcodec, None),
                stream(1, StreamKind::Audio, acodec, Some(channels)),
            ],
        }
    }

    fn roku_profile() -> DeviceProfile {
        serde_json::from_str(
            r#"{
            "DirectPlayProfiles": [
              {"Container":"mkv,webm","Type":"Video","VideoCodec":"h264,hevc,vp9","AudioCodec":"aac,mp3,ac3,eac3,flac,opus"},
              {"Container":"mp4,mov,m4v","Type":"Video","VideoCodec":"h264,hevc","AudioCodec":"aac,mp3,ac3,eac3"}
            ],
            "TranscodingProfiles": [
              {"Container":"ts","Type":"Video","Protocol":"hls","VideoCodec":"h264,hevc","AudioCodec":"ac3,aac,mp3,eac3","MaxAudioChannels":"6"}
            ]}"#,
        )
        .unwrap()
    }

    #[test]
    fn mkv_h264_ac3_direct_plays() {
        let i = info("h264", "ac3", 6);
        let d = decide(Path::new("a.mkv"), &i, i.audio().next(), &roku_profile());
        assert_eq!(d, Decision::DirectPlay);
    }

    #[test]
    fn mkv_hevc_dts_remuxes_with_ac3() {
        let i = info("hevc", "dts", 6);
        let d = decide(Path::new("a.mkv"), &i, i.audio().next(), &roku_profile());
        assert_eq!(
            d,
            Decision::Remux {
                audio: Some(AudioOut::Ac3 { channels: 6 }),
                audio_backend: Some(AudioBackend::Local),
                reasons: vec!["AudioCodecNotSupported".into()],
            }
        );
    }

    #[test]
    fn stereo_dts_goes_to_aac() {
        let i = info("h264", "dts", 2);
        let d = decide(Path::new("a.mkv"), &i, i.audio().next(), &roku_profile());
        assert!(matches!(
            d,
            Decision::Remux {
                audio: Some(AudioOut::Aac { channels: 2 }),
                ..
            }
        ));
    }

    #[test]
    fn avi_h264_mp3_remuxes_copying_audio() {
        let i = info("h264", "mp3", 2);
        let d = decide(Path::new("a.avi"), &i, i.audio().next(), &roku_profile());
        assert_eq!(
            d,
            Decision::Remux {
                audio: Some(AudioOut::Copy),
                audio_backend: None,
                reasons: vec!["ContainerNotSupported".into()],
            }
        );
    }

    #[test]
    fn xvid_is_unplayable() {
        let i = info("mpeg4", "mp3", 2);
        let d = decide(Path::new("a.avi"), &i, i.audio().next(), &roku_profile());
        assert!(matches!(d, Decision::Unplayable { .. }));
    }

    #[test]
    fn empty_direct_profiles_force_remux() {
        let mut p = roku_profile();
        p.direct_play_profiles.clear();
        let i = info("h264", "aac", 2);
        let d = decide(Path::new("a.mkv"), &i, i.audio().next(), &p);
        assert!(matches!(
            d,
            Decision::Remux {
                audio: Some(AudioOut::Copy),
                ..
            }
        ));
    }

    // -------------------------------------------------------------------------
    // §12.7 GL2: decide() matrix tests (the §12.9 P0 deliverable)
    // -------------------------------------------------------------------------

    fn ladder_video(
        codec: &str,
        profile: Option<&str>,
        pix_fmt: Option<&str>,
        fps: Option<&str>,
    ) -> Stream {
        Stream {
            index: 0,
            kind: StreamKind::Video,
            codec: codec.into(),
            language: None,
            title: None,
            channels: None,
            width: Some(1920),
            height: Some(800),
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

    fn ladder_audio(
        index: usize,
        codec: &str,
        channels: u32,
        is_default: bool,
        language: Option<&str>,
    ) -> Stream {
        Stream {
            index,
            kind: StreamKind::Audio,
            codec: codec.into(),
            language: language.map(Into::into),
            title: None,
            channels: Some(channels),
            width: None,
            height: None,
            bit_rate: None,
            is_default,
            is_forced: false,
            profile: None,
            level: None,
            pix_fmt: None,
            avg_frame_rate: None,
            sample_rate: None,
            channel_layout: None,
        }
    }

    /// caps@0.2 tier-1 view: video-copy marker + advertised audio encoders.
    fn caps_tier1(video_copy: bool, audio_encoders: &[&str]) -> CapsReport {
        CapsReport {
            profiles: Profiles {
                video_copy,
                audio_encoders: audio_encoders.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// Appliance that can decode HEVC and encode H.264 (the tier-2 gate).
    fn caps_transcoding() -> CapsReport {
        CapsReport {
            profiles: Profiles {
                decode: vec![ProfileEntry {
                    codec: "hevc".into(),
                    ..Default::default()
                }],
                encode: vec![ProfileEntry {
                    codec: "h264".into(),
                    ..Default::default()
                }],
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn ladder_ctx<'a>(
        profile: &'a DeviceProfile,
        matrix: &'a ClientMatrix,
        appliance: Option<&'a CapsReport>,
        fallback_local: bool,
    ) -> LadderCtx<'a> {
        LadderCtx {
            profile,
            matrix,
            pgs_policy: PgsPolicy::Burn,
            appliance,
            fallback_local,
        }
    }

    /// The Contact flagship shape: 1080p-class video, DTS 5.1 primary plus an
    /// AC3 track. GL2: DTS-primary → tier 1; AC3-selected → tier 0-eligible.
    fn contact_like() -> MediaInfo {
        MediaInfo {
            duration_secs: 8981.0,
            bit_rate: None,
            size: 0,
            streams: vec![
                ladder_video("h264", Some("High"), Some("yuv420p"), Some("24000/1001")),
                ladder_audio(1, "dts", 6, true, Some("eng")),
                ladder_audio(2, "ac3", 6, false, Some("eng")),
            ],
        }
    }

    #[test]
    fn gl2_dts_primary_is_tier1_audio_offload() {
        let info = contact_like();
        let m = roku_default();
        let p = roku_profile();
        let dts = info.streams.iter().find(|s| s.index == 1).unwrap();

        // no appliance attached → the conversion runs locally
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, None, true),
        );
        match d {
            Decision::Remux {
                audio,
                audio_backend,
                reasons,
            } => {
                assert_eq!(audio, Some(AudioOut::Ac3 { channels: 6 }));
                assert_eq!(audio_backend, Some(AudioBackend::Local));
                assert!(reasons.contains(&"matrix:roku-default-2026Q1".to_string()));
                assert!(reasons.contains(&"AudioCodecNotSupported:dts".to_string()));
                assert!(reasons.contains(&"target:ac3-6".to_string()));
            }
            other => panic!("expected tier-1 Remux, got {other:?}"),
        }

        // caps@0.2 advertising ac3 → the appliance takes the conversion (§12.4)
        let caps = caps_tier1(true, &["aac", "ac3"]);
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, Some(&caps), true),
        );
        assert!(matches!(
            d,
            Decision::Remux {
                audio: Some(AudioOut::Ac3 { channels: 6 }),
                audio_backend: Some(AudioBackend::Appliance),
                ..
            }
        ));
    }

    #[test]
    fn gl2_ac3_track_selected_is_tier0_direct() {
        let info = contact_like();
        let m = roku_default();
        let p = roku_profile();
        let ac3 = info.streams.iter().find(|s| s.index == 2).unwrap();
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(ac3),
            &ladder_ctx(&p, &m, None, true),
        );
        assert_eq!(d, Decision::DirectPlay);
    }

    #[test]
    fn gl2_select_audio_prefers_directly_playable_track() {
        let info = contact_like();
        let m = roku_default();
        // stream_list pairs: (roku index, ffprobe index)
        let exposed = vec![(1usize, 1usize), (2, 2)];

        // no explicit request: the DTS default is not directly playable →
        // the AC3 track wins (§12.3 track selection)
        let (e, s) = select_audio(&info, &exposed, None, &m).unwrap();
        assert_eq!(e, 2);
        assert_eq!(s.codec, "ac3");

        // explicit request wins even when it is not directly playable
        let (e, s) = select_audio(&info, &exposed, Some(1), &m).unwrap();
        assert_eq!(e, 1);
        assert_eq!(s.codec, "dts");

        // same-language-as-default preference: with only a foreign-language
        // playable track, it still beats converting the default
        let mut foreign = contact_like();
        foreign.streams[2].language = Some("fre".into());
        let (e, s) = select_audio(&foreign, &exposed, None, &m).unwrap();
        assert_eq!((e, s.codec.as_str()), (2, "ac3"));
    }

    #[test]
    fn gl2_main10_is_tier2_full_transcode() {
        // The Contact video shape: HEVC Main10 → the matrix denies both paths.
        let info = MediaInfo {
            duration_secs: 8981.0,
            bit_rate: None,
            size: 0,
            streams: vec![
                ladder_video(
                    "hevc",
                    Some("Main 10"),
                    Some("yuv420p10le"),
                    Some("24000/1001"),
                ),
                ladder_audio(1, "dts", 6, true, Some("eng")),
            ],
        };
        let m = roku_default();
        let p = roku_profile();
        let dts = info.streams.iter().find(|s| s.index == 1).unwrap();

        // no appliance, fallback_local on → local best-effort tier 2
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, None, true),
        );
        match d {
            Decision::Transcode {
                audio,
                video_backend,
                reasons,
            } => {
                assert_eq!(video_backend, VideoBackend::Local);
                assert_eq!(audio, Some(AudioOut::Ac3 { channels: 6 }));
                assert!(reasons.contains(&"VideoNotDirectPlayable:hevc".to_string()));
            }
            other => panic!("expected tier-2 Transcode, got {other:?}"),
        }

        // capable appliance (decodes hevc, encodes h264) → Appliance backend
        let caps = caps_transcoding();
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, Some(&caps), true),
        );
        assert!(matches!(
            d,
            Decision::Transcode {
                video_backend: VideoBackend::Appliance,
                ..
            }
        ));

        // §12.3: Unplayable only when no appliance AND local disabled
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, None, false),
        );
        match d {
            Decision::Unplayable { reasons } => {
                assert!(reasons.contains(&"NoTranscodeBackend".to_string()));
            }
            other => panic!("expected Unplayable, got {other:?}"),
        }
    }

    #[test]
    fn gl2_pgs_burn_forces_tier2_and_drop_does_not() {
        let mut info = contact_like();
        info.streams.push(Stream {
            index: 2,
            kind: StreamKind::Subtitle,
            codec: "hdmv_pgs_subtitle".into(),
            language: Some("eng".into()),
            title: None,
            channels: None,
            width: None,
            height: None,
            bit_rate: None,
            is_default: false,
            is_forced: false,
            profile: None,
            level: None,
            pix_fmt: None,
            avg_frame_rate: None,
            sample_rate: None,
            channel_layout: None,
        });
        let m = roku_default();
        let p = roku_profile();
        let dts = info.streams.iter().find(|s| s.index == 1).unwrap();

        // burn (the §12.10 #1 default): the burn filter lives in the video
        // re-encode ⇒ tier 2
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, None, true),
        );
        match d {
            Decision::Transcode { reasons, .. } => {
                assert!(reasons.contains(&"PgsBurnRequired".to_string()));
            }
            other => panic!("expected tier-2 Transcode under pgs_policy=burn, got {other:?}"),
        }

        // drop: embedded image subs are removed, tier 0/1 stays possible
        let ctx = LadderCtx {
            pgs_policy: PgsPolicy::Drop,
            ..ladder_ctx(&p, &m, None, true)
        };
        let d = decide_ladder(Path::new("contact.mkv"), &info, Some(dts), &ctx);
        assert!(matches!(d, Decision::Remux { .. }));
    }

    #[test]
    fn gl2_caps_gating_old_daemons_stay_local() {
        // §12.7 GL4: r5/r6 daemons (no caps@0.2 markers) degrade tier 1 to the
        // local converter silently — the decision never errors on old caps.
        let info = contact_like();
        let m = roku_default();
        let p = roku_profile();
        let dts = info.streams.iter().find(|s| s.index == 1).unwrap();

        // old daemon: no video_copy, no audio_encoders
        let old = CapsReport::default();
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, Some(&old), true),
        );
        assert!(matches!(
            d,
            Decision::Remux {
                audio_backend: Some(AudioBackend::Local),
                ..
            }
        ));

        // video_copy but the target encoder is not advertised → still local
        let partial = caps_tier1(true, &["aac"]);
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, Some(&partial), true),
        );
        assert!(matches!(
            d,
            Decision::Remux {
                audio_backend: Some(AudioBackend::Local),
                ..
            }
        ));

        // target advertised → appliance
        let ready = caps_tier1(true, &["ac3"]);
        let d = decide_ladder(
            Path::new("contact.mkv"),
            &info,
            Some(dts),
            &ladder_ctx(&p, &m, Some(&ready), true),
        );
        assert!(matches!(
            d,
            Decision::Remux {
                audio_backend: Some(AudioBackend::Appliance),
                ..
            }
        ));
    }
}
