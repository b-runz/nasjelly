use serde::Deserialize;
use std::path::{Path, PathBuf};

use crate::matrix::PgsPolicy;

#[derive(Debug, Clone, Deserialize)]
pub struct Folder {
    pub name: String,
    pub path: PathBuf,
}

fn default_server_name() -> String {
    "NasJelly".into()
}
fn default_port() -> u16 {
    8096
}
fn default_ffmpeg() -> String {
    "ffmpeg".into()
}
fn default_ffprobe() -> String {
    "ffprobe".into()
}
fn default_usb_enable() -> bool {
    false
}
fn default_usb_vid() -> u16 {
    crate::usb_dev::DEFAULT_VID
}
fn default_usb_pid() -> u16 {
    crate::usb_dev::DEFAULT_PID
}
fn default_usb_max_sessions() -> usize {
    1
}
fn default_usb_fallback_local() -> bool {
    true
}
fn default_usb_require_vendor_class() -> bool {
    true
}

/// `[usb_device]`: the USB hardware-transcode appliance (spec §5 / step H3).
/// Disabled by default — with `enable = false` nothing in the request path even
/// looks at the USB stack, so existing behaviour is unchanged.
#[derive(Debug, Clone, Deserialize)]
pub struct UsbDevice {
    /// Master switch. When false the appliance is never offered as a backend.
    #[serde(default = "default_usb_enable")]
    pub enable: bool,
    /// Primary gadget VID (§11/D1 default 0x1234; final values fixed at D1 bring-up).
    #[serde(default = "default_usb_vid")]
    pub vid: u16,
    /// Primary gadget PID (§11/D1 default 0x0001).
    #[serde(default = "default_usb_pid")]
    pub pid: u16,
    /// Extra discovery targets tried after `vid`/`pid`, in order. Each entry is
    /// `"VID:PID"` (hex with optional `0x`, or decimal). The composite gadget keeps
    /// its device-default IDs until D1 optionally pins 0x1234:0x0001, so listing
    /// every plausible pair makes discovery robust against that uncertainty.
    /// Malformed entries are logged and skipped.
    #[serde(default)]
    pub candidates: Vec<String>,
    /// Require a vendor-specific (interface class 0xFF) function before accepting a
    /// VID/PID match. Recommended: the phone's composite gadget shares its default
    /// VID/PID with look-alike configurations (e.g. the RNDIS rescue path), and the
    /// f_fs function is the 0xFF one. If the filter matches nothing but VID/PID
    /// matches exist, discovery falls back to VID/PID-only with a warning.
    #[serde(default = "default_usb_require_vendor_class")]
    pub require_vendor_class: bool,
    /// Cap on concurrent appliance sessions. Enforced together with the daemon's
    /// `caps.limits.max_sessions` (the smaller wins) since H3.
    #[serde(default = "default_usb_max_sessions")]
    pub max_sessions: usize,
    /// Fall back to local transcode / direct play when the appliance is absent or
    /// disappears mid-stream. Enforced by the H4 failover policy: credit starvation
    /// (Timeout), link loss (Disconnected) and defence trips all route here instead
    /// of being hard errors.
    #[serde(default = "default_usb_fallback_local")]
    pub fallback_local: bool,
}

impl UsbDevice {
    /// Ordered discovery list (primary first, de-duplicated; see
    /// [`crate::usb_dev::target_list`]).
    pub fn targets(&self) -> Vec<crate::usb_dev::Target> {
        crate::usb_dev::target_list(
            crate::usb_dev::Target {
                vid: self.vid,
                pid: self.pid,
            },
            &self.candidates,
        )
    }
}

impl Default for UsbDevice {
    fn default() -> Self {
        UsbDevice {
            enable: default_usb_enable(),
            vid: default_usb_vid(),
            pid: default_usb_pid(),
            candidates: Vec::new(),
            require_vendor_class: default_usb_require_vendor_class(),
            max_sessions: default_usb_max_sessions(),
            fallback_local: default_usb_fallback_local(),
        }
    }
}

/// `[client]`: client-capability matrix and playback-ladder knobs (§12).
#[derive(Debug, Clone, Deserialize)]
pub struct Client {
    /// §12.9 P0 flag: enable the playback ladder (matrix-refined tier 0/1/2
    /// routing with `Unplayable`→tier-2). `false` (default) keeps the legacy
    /// profile-string matching behaviour unchanged.
    #[serde(default)]
    pub ladder: bool,
    /// Image-subtitle policy override (§12.10 #1): `"burn"` forces tier 2,
    /// `"drop"` removes embedded image subs. `None` = matrix default (burn).
    #[serde(default)]
    pub pgs_policy: Option<PgsPolicy>,
    /// Optional JSON override for the built-in client matrix (§12.2).
    #[serde(default)]
    pub profile_file: Option<PathBuf>,
}

impl Default for Client {
    fn default() -> Self {
        Client {
            ladder: false,
            pgs_policy: None,
            profile_file: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Config {
    #[serde(default = "default_server_name")]
    pub server_name: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub username: String,
    #[serde(default)]
    pub password: String,
    #[serde(default = "default_ffmpeg")]
    pub ffmpeg: String,
    #[serde(default = "default_ffprobe")]
    pub ffprobe: String,
    /// Where HLS segments are written while remuxing. Defaults to the system temp dir;
    /// on the NAS point it at a disk share, /tmp there is small RAM.
    #[serde(default)]
    pub transcode_dir: Option<PathBuf>,
    /// USB hardware-transcode appliance settings (step H3). Absent section = disabled.
    #[serde(default)]
    pub usb_device: UsbDevice,
    /// Client capability matrix + playback-ladder settings (§12). Absent = defaults.
    #[serde(default)]
    pub client: Client,
    pub folders: Vec<Folder>,
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let cfg: Config =
            toml::from_str(&text).map_err(|e| format!("cannot parse {}: {e}", path.display()))?;
        if cfg.folders.is_empty() {
            return Err("config must list at least one [[folders]] entry".into());
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minimal_config_with_defaults() {
        let cfg: Config = toml::from_str(
            r#"
            username = "me"
            password = "pw"
            [[folders]]
            name = "Downloads"
            path = "/share/Downloads"
            "#,
        )
        .unwrap();
        assert_eq!(cfg.port, 8096);
        assert_eq!(cfg.server_name, "NasJelly");
        assert_eq!(cfg.folders[0].path, PathBuf::from("/share/Downloads"));
        assert_eq!(cfg.transcode_dir, None);
        // no [usb_device] section: the appliance stays off with spec defaults
        assert!(!cfg.usb_device.enable);
        assert_eq!(cfg.usb_device.vid, 0x1234);
        assert_eq!(cfg.usb_device.pid, 0x0001);
        assert!(cfg.usb_device.candidates.is_empty());
        assert!(cfg.usb_device.require_vendor_class);
        assert_eq!(cfg.usb_device.max_sessions, 1);
        assert!(cfg.usb_device.fallback_local);
        // default target list = just the primary pair
        assert_eq!(cfg.usb_device.targets().len(), 1);
        // no [client] section: ladder off, matrix defaults, no override
        assert!(!cfg.client.ladder);
        assert_eq!(cfg.client.pgs_policy, None);
        assert_eq!(cfg.client.profile_file, None);
    }

    #[test]
    fn parses_full_usb_device_section() {
        let cfg: Config = toml::from_str(
            r#"
            username = "me"
            [[folders]]
            name = "Downloads"
            path = "/share/Downloads"
            [usb_device]
            enable = true
            vid = 0xAAAA
            pid = 0xBBBB
            candidates = ["0xcccc:0xdddd", "1:2"]
            require_vendor_class = false
            max_sessions = 2
            fallback_local = false
            "#,
        )
        .unwrap();
        assert!(cfg.usb_device.enable);
        assert_eq!(cfg.usb_device.vid, 0xAAAA);
        assert_eq!(cfg.usb_device.pid, 0xBBBB);
        assert!(!cfg.usb_device.require_vendor_class);
        assert_eq!(cfg.usb_device.max_sessions, 2);
        assert!(!cfg.usb_device.fallback_local);
        // targets: primary first, then candidates in order (hex + decimal forms)
        let t = cfg.usb_device.targets();
        assert_eq!(t[0].vid, 0xAAAA);
        assert_eq!(t[1].vid, 0xcccc);
        assert_eq!(t[1].pid, 0xdddd);
        assert_eq!(t[2].vid, 1);
        assert_eq!(t[2].pid, 2);
    }

    #[test]
    fn partial_usb_device_section_fills_the_rest() {
        let cfg: Config = toml::from_str(
            r#"
            username = "me"
            [[folders]]
            name = "D"
            path = "/d"
            [usb_device]
            enable = true
            "#,
        )
        .unwrap();
        assert!(cfg.usb_device.enable);
        assert_eq!(cfg.usb_device.vid, 0x1234);
        assert_eq!(cfg.usb_device.pid, 0x0001);
        assert_eq!(cfg.usb_device.max_sessions, 1);
        assert!(cfg.usb_device.fallback_local);
        assert!(cfg.usb_device.require_vendor_class);
    }

    #[test]
    fn parses_full_client_section() {
        let cfg: Config = toml::from_str(
            r#"
            username = "me"
            [[folders]]
            name = "D"
            path = "/d"
            [client]
            ladder = true
            pgs_policy = "drop"
            profile_file = "/etc/nasjelly/matrix.json"
            "#,
        )
        .unwrap();
        assert!(cfg.client.ladder);
        assert_eq!(cfg.client.pgs_policy, Some(PgsPolicy::Drop));
        assert_eq!(
            cfg.client.profile_file.as_deref(),
            Some(Path::new("/etc/nasjelly/matrix.json"))
        );
    }
}
