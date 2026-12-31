//! ffprobe wrapper with an in-memory cache keyed by path, size and mtime.

use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;
use tokio::process::Command;

use crate::config::UsbDevice;

/// Transcode-backend candidate surfaced by [`usb_backend_candidate`] (step H3 prep).
/// The playback pipeline currently never re-encodes video (§ playback.rs); once H3
/// lands, `UsbAppliance` becomes a third option alongside direct play and local
/// remux, feeding the same HLS/fMP4 machinery (§5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendCandidate {
    /// Status quo: no USB appliance in play (disabled, absent, or not checked).
    LocalOnly,
    /// A USB appliance is enabled *and* attached; it may serve as transcode backend.
    UsbAppliance { vid: u16, pid: u16 },
}

/// Decision hook: surface the USB appliance as a transcode backend candidate **only
/// when `[usb_device] enable = true` AND the device is physically present**. With the
/// section disabled (the default) this returns [`BackendCandidate::LocalOnly`]
/// without ever touching libusb, so existing behaviour is unchanged.
///
/// `present` is injected so tests stay hardware-free; production callers pass
/// [`crate::usb_dev::appliance_present`]. TODO(H3): replace the synchronous presence
/// check with a cached/async view driven by the hotplug monitor, and wire the
/// result into `playback::decide` + the session manager (max_sessions enforcement).
pub fn usb_backend_candidate(
    usb: &UsbDevice,
    present: impl FnOnce(u16, u16) -> bool,
) -> BackendCandidate {
    if !usb.enable {
        return BackendCandidate::LocalOnly;
    }
    if present(usb.vid, usb.pid) {
        BackendCandidate::UsbAppliance {
            vid: usb.vid,
            pid: usb.pid,
        }
    } else {
        BackendCandidate::LocalOnly
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum StreamKind {
    Video,
    Audio,
    Subtitle,
}

#[derive(Debug, Clone)]
pub struct Stream {
    /// ffprobe stream index, used for `-map 0:<index>`.
    pub index: usize,
    pub kind: StreamKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_rate: Option<u64>,
    pub is_default: bool,
    pub is_forced: bool,
    // --- §12.9 P0 field extensions (all additive; missing = None) ---
    /// Video: codec profile as ffprobe names it ("High", "Main", "Main 10").
    pub profile: Option<String>,
    /// Video: level, kept as text (ffprobe emits numbers for h264/hevc, strings
    /// for some other codecs).
    pub level: Option<String>,
    /// Video: pixel format ("yuv420p10le") — the bit depth lives here (§12.2).
    pub pix_fmt: Option<String>,
    /// Video: average frame rate as ffprobe reports it ("24000/1001").
    pub avg_frame_rate: Option<String>,
    /// Audio: sample rate in Hz.
    pub sample_rate: Option<u32>,
    /// Audio: channel layout as ffprobe names it ("5.1", "stereo").
    pub channel_layout: Option<String>,
}

/// Bitmap subtitle codecs: cannot render as text in this pipeline (§12.2); the
/// ladder's `pgs_policy` decides burn (forces tier 2) vs drop.
const IMAGE_SUB_CODECS: [&str; 4] = ["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle", "xsub"];

impl Stream {
    /// Video bit depth derived from `pix_fmt` (yuv420p10le/p010le → 10, *12 → 12,
    /// anything else — including missing info — → 8).
    pub fn bit_depth(&self) -> u32 {
        let p = self.pix_fmt.as_deref().unwrap_or("");
        if p.ends_with("10le") || p.ends_with("10be") || p.starts_with("p010") {
            10
        } else if p.ends_with("12le") || p.ends_with("12be") || p.starts_with("p012") {
            12
        } else {
            8
        }
    }

    /// Average frame rate from ffprobe's rational string ("24000/1001" → 23.976).
    /// "0/0" (unknown) yields `None`.
    pub fn fps(&self) -> Option<f64> {
        let s = self.avg_frame_rate.as_deref()?.trim();
        if let Some((num, den)) = s.split_once('/') {
            let n: f64 = num.trim().parse().ok()?;
            let d: f64 = den.trim().parse().ok()?;
            if d > 0.0 { Some(n / d) } else { None }
        } else {
            s.parse().ok()
        }
    }

    /// True for embedded bitmap subtitles (PGS, DVD/DVB, VobSub).
    pub fn is_image_subtitle(&self) -> bool {
        self.kind == StreamKind::Subtitle && IMAGE_SUB_CODECS.contains(&self.codec.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct MediaInfo {
    pub duration_secs: f64,
    pub bit_rate: Option<u64>,
    pub size: u64,
    pub streams: Vec<Stream>,
}

impl MediaInfo {
    pub fn video(&self) -> Option<&Stream> {
        self.streams.iter().find(|s| s.kind == StreamKind::Video)
    }
    pub fn audio(&self) -> impl Iterator<Item = &Stream> {
        self.streams.iter().filter(|s| s.kind == StreamKind::Audio)
    }
}

#[derive(Deserialize)]
struct RawOutput {
    #[serde(default)]
    streams: Vec<RawStream>,
    format: Option<RawFormat>,
}

#[derive(Deserialize)]
struct RawFormat {
    duration: Option<String>,
    bit_rate: Option<String>,
    size: Option<String>,
}

#[derive(Deserialize)]
struct RawStream {
    index: usize,
    codec_type: Option<String>,
    codec_name: Option<String>,
    channels: Option<u32>,
    width: Option<u32>,
    height: Option<u32>,
    bit_rate: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default, deserialize_with = "deserialize_string_or_number")]
    level: Option<String>,
    #[serde(default)]
    pix_fmt: Option<String>,
    #[serde(default)]
    avg_frame_rate: Option<String>,
    #[serde(default, deserialize_with = "deserialize_u32_or_string")]
    sample_rate: Option<u32>,
    #[serde(default)]
    channel_layout: Option<String>,
    #[serde(default)]
    tags: HashMap<String, String>,
    #[serde(default)]
    disposition: HashMap<String, i64>,
}

/// ffprobe emits some numeric fields as JSON numbers and others as strings
/// (`level` vs `sample_rate`); accept both shapes.
fn deserialize_string_or_number<'de, D>(des: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(des)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::String(s)) => Some(s),
        Some(other) => Some(other.to_string()),
    })
}

fn deserialize_u32_or_string<'de, D>(des: D) -> Result<Option<u32>, D::Error>
where
    D: Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(des)?;
    Ok(match v {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(n)) => n.as_u64().and_then(|x| u32::try_from(x).ok()),
        Some(serde_json::Value::String(s)) => s.trim().parse().ok(),
        Some(_) => None,
    })
}

pub fn parse_ffprobe_json(json: &str) -> Result<MediaInfo, String> {
    let raw: RawOutput = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let format = raw.format.ok_or("ffprobe output has no format")?;
    let mut streams = Vec::new();
    for s in raw.streams {
        let kind = match s.codec_type.as_deref() {
            Some("video") => StreamKind::Video,
            Some("audio") => StreamKind::Audio,
            Some("subtitle") => StreamKind::Subtitle,
            _ => continue,
        };
        // cover art inside mkv/mp4 shows up as a video stream
        if kind == StreamKind::Video && s.disposition.get("attached_pic") == Some(&1) {
            continue;
        }
        let tag = |k: &str| {
            s.tags
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(k))
                .map(|(_, v)| v.clone())
        };
        streams.push(Stream {
            index: s.index,
            kind,
            codec: s.codec_name.unwrap_or_default(),
            language: tag("language").filter(|l| l != "und"),
            title: tag("title"),
            channels: s.channels,
            width: s.width,
            height: s.height,
            bit_rate: s.bit_rate.and_then(|b| b.parse().ok()),
            is_default: s.disposition.get("default") == Some(&1),
            is_forced: s.disposition.get("forced") == Some(&1),
            profile: s.profile,
            level: s.level,
            pix_fmt: s.pix_fmt,
            avg_frame_rate: s.avg_frame_rate,
            sample_rate: s.sample_rate,
            channel_layout: s.channel_layout,
        });
    }
    Ok(MediaInfo {
        duration_secs: format.duration.and_then(|d| d.parse().ok()).unwrap_or(0.0),
        bit_rate: format.bit_rate.and_then(|b| b.parse().ok()),
        size: format.size.and_then(|b| b.parse().ok()).unwrap_or(0),
        streams,
    })
}

type CacheKey = (PathBuf, u64, Option<SystemTime>);

pub struct Prober {
    ffprobe: String,
    cache: Mutex<HashMap<CacheKey, MediaInfo>>,
}

impl Prober {
    pub fn new(ffprobe: String) -> Prober {
        Prober {
            ffprobe,
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub async fn probe(&self, path: &Path) -> Result<MediaInfo, String> {
        let meta = tokio::fs::metadata(path).await.map_err(|e| e.to_string())?;
        let key = (path.to_path_buf(), meta.len(), meta.modified().ok());
        if let Some(info) = self.cache.lock().unwrap().get(&key) {
            return Ok(info.clone());
        }
        let out = Command::new(&self.ffprobe)
            .args([
                "-v",
                "error",
                "-print_format",
                "json",
                "-show_format",
                "-show_streams",
            ])
            .arg(path)
            .stdin(std::process::Stdio::null())
            .output()
            .await
            .map_err(|e| format!("cannot run {}: {e}", self.ffprobe))?;
        if !out.status.success() {
            return Err(format!(
                "ffprobe failed on {}: {}",
                path.display(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }
        let info = parse_ffprobe_json(&String::from_utf8_lossy(&out.stdout))?;
        self.cache.lock().unwrap().insert(key, info.clone());
        Ok(info)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::UsbDevice;

    #[test]
    fn usb_hook_stays_local_when_disabled_and_never_probes() {
        let usb = UsbDevice::default(); // enable = false
        let c = usb_backend_candidate(&usb, |_vid, _pid| {
            panic!("presence must not be probed while the appliance is disabled")
        });
        assert_eq!(c, BackendCandidate::LocalOnly);
    }

    #[test]
    fn usb_hook_surfaces_appliance_only_when_enabled_and_present() {
        let mut usb = UsbDevice::default();
        usb.enable = true;
        usb.vid = 0xABCD;
        usb.pid = 0x1234;
        assert_eq!(
            usb_backend_candidate(&usb, |v, p| {
                assert_eq!((v, p), (0xABCD, 0x1234));
                true
            }),
            BackendCandidate::UsbAppliance {
                vid: 0xABCD,
                pid: 0x1234
            }
        );
        // enabled but absent → unchanged local-only behaviour
        assert_eq!(
            usb_backend_candidate(&usb, |_v, _p| false),
            BackendCandidate::LocalOnly
        );
    }

    #[test]
    fn parses_streams_and_skips_cover_art() {
        let json = r#"{
          "streams": [
            {"index":0,"codec_type":"video","codec_name":"hevc","width":1920,"height":1080,
             "profile":"Main 10","level":153,"pix_fmt":"yuv420p10le","avg_frame_rate":"24000/1001",
             "disposition":{"default":1,"attached_pic":0}},
            {"index":1,"codec_type":"audio","codec_name":"dts","channels":6,
             "sample_rate":"48000","channel_layout":"5.1",
             "tags":{"language":"eng","title":"DTS 5.1"},"disposition":{"default":1}},
            {"index":2,"codec_type":"subtitle","codec_name":"subrip","tags":{"language":"und"}},
            {"index":3,"codec_type":"video","codec_name":"mjpeg","disposition":{"attached_pic":1}},
            {"index":4,"codec_type":"attachment","codec_name":"ttf"}
          ],
          "format": {"duration":"5400.5","bit_rate":"8000000","size":"5400000000"}
        }"#;
        let info = parse_ffprobe_json(json).unwrap();
        assert_eq!(info.streams.len(), 3);
        let v = info.video().unwrap();
        assert_eq!(v.codec, "hevc");
        // §12.9 P0 fields: profile/level/pix_fmt/fps drive the matrix checks
        assert_eq!(v.profile.as_deref(), Some("Main 10"));
        assert_eq!(v.level.as_deref(), Some("153"));
        assert_eq!(v.pix_fmt.as_deref(), Some("yuv420p10le"));
        assert_eq!(v.bit_depth(), 10);
        assert!((v.fps().unwrap() - 23.976).abs() < 1e-3);
        let a = info.audio().next().unwrap();
        assert_eq!(a.codec, "dts");
        assert_eq!(a.language.as_deref(), Some("eng"));
        assert_eq!(a.sample_rate, Some(48000));
        assert_eq!(a.channel_layout.as_deref(), Some("5.1"));
        assert!(a.is_default);
        assert_eq!(info.streams[2].language, None);
        assert!((info.duration_secs - 5400.5).abs() < 1e-9);
    }

    #[test]
    fn p0_fields_are_optional_and_helpers_default_safely() {
        // old-style ffprobe output without any of the new fields still parses
        let json = r#"{
          "streams": [
            {"index":0,"codec_type":"video","codec_name":"h264","width":1280,"height":720},
            {"index":1,"codec_type":"audio","codec_name":"aac","channels":2}
          ],
          "format": {"duration":"10"}
        }"#;
        let info = parse_ffprobe_json(json).unwrap();
        let v = info.video().unwrap();
        assert_eq!(v.bit_depth(), 8); // unknown pix_fmt ⇒ 8
        assert_eq!(v.fps(), None);
        assert_eq!(v.profile, None);
        // level as a JSON number becomes text; sample_rate as string parses
        let json2 = r#"{
          "streams": [
            {"index":0,"codec_type":"video","codec_name":"h264","level":40},
            {"index":1,"codec_type":"audio","codec_name":"aac","sample_rate":44100}
          ],
          "format": {"duration":"10"}
        }"#;
        let info2 = parse_ffprobe_json(json2).unwrap();
        assert_eq!(info2.video().unwrap().level.as_deref(), Some("40"));
        assert_eq!(info2.audio().next().unwrap().sample_rate, Some(44100));
    }

    #[test]
    fn image_subtitle_detection() {
        let json = r#"{
          "streams": [
            {"index":0,"codec_type":"video","codec_name":"h264"},
            {"index":1,"codec_type":"subtitle","codec_name":"hdmv_pgs_subtitle"},
            {"index":2,"codec_type":"subtitle","codec_name":"subrip"}
          ],
          "format": {"duration":"10"}
        }"#;
        let info = parse_ffprobe_json(json).unwrap();
        assert!(info.streams[1].is_image_subtitle());
        assert!(!info.streams[2].is_image_subtitle());
        assert!(!info.video().unwrap().is_image_subtitle());
    }
}
