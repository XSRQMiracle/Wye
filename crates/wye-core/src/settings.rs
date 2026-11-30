//! Persisted settings (JSON). Loaded/saved on the control thread only.

use crate::align::AlignPolicy;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const SETTINGS_VERSION: u32 = 1;
pub const APP_ID: &str = "io.github.xsrqmiracle.wye";

/// Settings file location shared by the app and the CLI (no Tauri dependency):
/// macOS `~/Library/Application Support/<APP_ID>/settings.json`,
/// Windows `%APPDATA%\\<APP_ID>\\settings.json`.
pub fn default_path() -> Option<std::path::PathBuf> {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|h| {
            std::path::PathBuf::from(h)
                .join("Library/Application Support")
                .join(APP_ID)
                .join("settings.json")
        })
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA").map(|a| {
            std::path::PathBuf::from(a)
                .join(APP_ID)
                .join("settings.json")
        })
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        std::env::var_os("HOME").map(|h| {
            std::path::PathBuf::from(h)
                .join(".config")
                .join(APP_ID)
                .join("settings.json")
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub version: u32,
    /// Keyed by `DeviceId.0` (Core Audio UID / Windows endpoint ID).
    pub devices: BTreeMap<String, DeviceSettings>,
    pub policy: AlignPolicy,
    pub launch_at_login: bool,
    /// "zh-Hans" | "en" | "system".
    pub language: String,
    pub show_advanced: bool,
    /// sinc256 instead of sinc128.
    pub high_quality: bool,
    /// Show transport = Virtual devices (BlackHole etc.).
    pub show_virtual: bool,
    /// Multiply mirror gains with the default device's system volume.
    pub follow_system_volume: bool,
    pub show_debug: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DeviceSettings {
    /// Last known display name (for showing remembered-but-absent devices).
    pub name: String,
    pub enabled: bool,
    /// 0.0 ..= 1.0 slider position (gain = position³).
    pub volume: f32,
    /// User fine-tune, milliseconds, positive = later.
    pub offset_ms: f32,
    /// Result of acoustic calibration: measured output-timestamp → acoustic latency (ms), if any.
    pub calibrated_latency_ms: Option<f32>,
    /// Reported latency at calibration time; calibration is discarded when it changes by > 5 ms.
    pub calibrated_reported_ms: Option<f32>,
    /// Calibration done < 30 min after a Bluetooth connection (warm-up drift).
    pub calibration_provisional: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            version: SETTINGS_VERSION,
            devices: BTreeMap::new(),
            policy: AlignPolicy::Auto,
            launch_at_login: false,
            language: "system".into(),
            show_advanced: false,
            high_quality: false,
            show_virtual: false,
            follow_system_volume: true,
            show_debug: false,
        }
    }
}

impl Default for DeviceSettings {
    fn default() -> Self {
        DeviceSettings {
            name: String::new(),
            enabled: false,
            volume: 1.0,
            offset_ms: 0.0,
            calibrated_latency_ms: None,
            calibrated_reported_ms: None,
            calibration_provisional: false,
        }
    }
}

/// How [`load`] obtained the settings it returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoadOutcome {
    /// The file was read and parsed.
    Loaded,
    /// There was no file (first start); defaults are used.
    Missing,
    /// The file could not be parsed; it was renamed to `backup` and defaults are used.
    Recovered { backup: PathBuf },
    /// The file exists but could not be read (permissions, I/O error); defaults are used and
    /// the file is left untouched.
    Unreadable(String),
}

/// Path of the backup a corrupt settings file is renamed to (`settings.json.bad`).
pub fn backup_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".bad");
    path.with_file_name(name)
}

/// Reads the settings file. Never fails: a missing file yields defaults; a file that cannot be
/// parsed is renamed to `<name>.bad` (replacing an older backup) and defaults are used.
pub fn load(path: &Path) -> (Settings, LoadOutcome) {
    let text = match std::fs::read(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (Settings::default(), LoadOutcome::Missing)
        }
        Err(e) => return (Settings::default(), LoadOutcome::Unreadable(e.to_string())),
    };
    match serde_json::from_slice::<Settings>(&text) {
        Ok(s) => (s, LoadOutcome::Loaded),
        Err(_) => {
            let backup = backup_path(path);
            match std::fs::rename(path, &backup) {
                Ok(()) => (Settings::default(), LoadOutcome::Recovered { backup }),
                Err(e) => (Settings::default(), LoadOutcome::Unreadable(e.to_string())),
            }
        }
    }
}

/// Writes the settings atomically: the JSON goes to `<name>.tmp` in the same directory, is
/// flushed to disk and then renamed over the target, so a crash never leaves a half-written
/// file. Creates the parent directory if needed.
pub fn save(settings: &Settings, path: &Path) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        if !dir.as_os_str().is_empty() {
            std::fs::create_dir_all(dir)?;
        }
    }
    let mut tmp_name = path.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(".tmp");
    let tmp = path.with_file_name(tmp_name);
    let json = serde_json::to_vec_pretty(settings).map_err(std::io::Error::other)?;
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&json)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "wye-settings-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn save_then_load_roundtrip() {
        let dir = temp_dir("rt");
        let path = dir.join("nested").join("settings.json");
        let mut s = Settings {
            high_quality: true,
            ..Default::default()
        };
        s.devices.insert("a".into(), DeviceSettings::default());
        save(&s, &path).unwrap();
        assert!(!path.with_file_name("settings.json.tmp").exists());
        let (back, outcome) = load(&path);
        assert_eq!(outcome, LoadOutcome::Loaded);
        assert_eq!(back, s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_file_gives_defaults() {
        let dir = temp_dir("missing");
        let (s, outcome) = load(&dir.join("settings.json"));
        assert_eq!(outcome, LoadOutcome::Missing);
        assert_eq!(s, Settings::default());
    }

    #[test]
    fn corrupt_file_is_backed_up_and_defaults_used() {
        let dir = temp_dir("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let (s, outcome) = load(&path);
        assert_eq!(s, Settings::default());
        let backup = dir.join("settings.json.bad");
        assert_eq!(
            outcome,
            LoadOutcome::Recovered {
                backup: backup.clone()
            }
        );
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn roundtrip_and_forward_compat() {
        let mut s = Settings::default();
        s.devices.insert(
            "BuiltInSpeakerDevice".into(),
            DeviceSettings {
                name: "MacBook Air 扬声器".into(),
                enabled: true,
                volume: 0.8,
                offset_ms: -3.5,
                ..Default::default()
            },
        );
        let j = serde_json::to_string_pretty(&s).unwrap();
        let back: Settings = serde_json::from_str(&j).unwrap();
        assert_eq!(s, back);
        // unknown fields are ignored, missing fields defaulted
        let old: Settings =
            serde_json::from_str(r#"{"version":1,"devices":{"x":{"enabled":true}},"future":1}"#)
                .unwrap();
        assert_eq!(old.devices["x"].volume, 1.0);
    }
}
