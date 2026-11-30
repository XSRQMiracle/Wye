//! `wye` debugging CLI, also reachable from the GUI binary as `Wye --cli <command> …` so that
//! macOS attributes the capture permission to the signed app bundle.
//!
//! ```text
//! wye devices [--json]
//! wye run [--to <id>,<id>…] [--policy auto|prefer_reference|prefer_takeover] [--offset <id>=<ms>] [--secs N] [--no-follow-system-volume]
//! wye calibrate <id>|--all
//! wye settings [--path]
//! ```
//!
//! Exit codes: 0 success, 1 runtime error, 2 usage error.

mod audio;
mod fake;

use std::io::Write;
use std::sync::Arc;

use wye_core::settings::{self, Settings};
use wye_platform::{DeviceInfo, DeviceMode, Platform, PlatformError, Transport};

const USAGE: &str = "usage:
  wye [--fake] devices [--json]
  wye [--fake] run [--to <id>,<id>...] [--policy auto|prefer_reference|prefer_takeover] [--offset <id>=<ms>] [--secs N] [--no-follow-system-volume]
  wye [--fake] calibrate <id>|--all
  wye settings [--path]";

/// Creates the platform adapter of the current OS.
pub fn native_platform() -> Result<Arc<dyn Platform>, PlatformError> {
    #[cfg(target_os = "macos")]
    {
        Ok(Arc::new(wye_mac::MacPlatform::new()?))
    }
    #[cfg(windows)]
    {
        Ok(Arc::new(wye_win::WinPlatform::new()?))
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        Err(PlatformError::Unsupported(
            "only macOS and Windows are supported",
        ))
    }
}

/// Entry point shared by the standalone binary and the app's `--cli` mode.
pub fn main_entry(args: Vec<String>) -> i32 {
    if args.first().is_some_and(|s| s == "--fake") {
        return run_fake(&args[1..]);
    }
    match native_platform() {
        Ok(platform) => run(args, platform),
        Err(e) => {
            eprintln!("wye: {e}");
            1
        }
    }
}

/// Runs a command with an injected audio platform.
pub fn run(args: Vec<String>, platform: Arc<dyn Platform>) -> i32 {
    if args.first().is_some_and(|s| s == "--fake") {
        return run_fake(&args[1..]);
    }
    let Some(path) = settings::default_path() else {
        eprintln!("wye: cannot determine the settings location");
        return 1;
    };
    dispatch(&args, platform, &path, false)
}

fn run_fake(args: &[String]) -> i32 {
    let directory = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("wye: {e}");
            return 1;
        }
    };
    let host = fake::Audio::start();
    dispatch(
        args,
        host.platform.clone(),
        &directory.path().join("settings.json"),
        true,
    )
}

fn dispatch(
    args: &[String],
    platform: Arc<dyn Platform>,
    path: &std::path::Path,
    fake: bool,
) -> i32 {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();
    let r = match args.first().map(String::as_str) {
        Some("devices") => devices(&args[1..], platform.as_ref(), &mut out),
        Some("settings") => settings_cmd(&args[1..], path, &mut out),
        Some("run") => audio::run(&args[1..], platform, path, fake, &mut out),
        Some("calibrate") => audio::calibrate(&args[1..], platform, path, fake, &mut out),
        Some("-h" | "--help" | "help") => {
            let _ = writeln!(out, "{USAGE}");
            return 0;
        }
        _ => {
            eprintln!("{USAGE}");
            return 2;
        }
    };
    match r {
        Ok(code) => code,
        Err(e) => {
            eprintln!("wye: {e}");
            1
        }
    }
}

type CmdResult = Result<i32, Box<dyn std::error::Error>>;

fn usage_error(msg: &str) -> CmdResult {
    eprintln!("wye: {msg}\n{USAGE}");
    Ok(2)
}

/// Same spelling as the serde representation used by the GUI.
fn transport_name(t: Transport) -> &'static str {
    match t {
        Transport::BuiltIn => "built_in",
        Transport::Usb => "usb",
        Transport::Bluetooth => "bluetooth",
        Transport::BluetoothLe => "bluetooth_le",
        Transport::Hdmi => "hdmi",
        Transport::DisplayPort => "display_port",
        Transport::AirPlay => "air_play",
        Transport::Thunderbolt => "thunderbolt",
        Transport::Pci => "pci",
        Transport::Virtual => "virtual",
        Transport::Aggregate => "aggregate",
        Transport::Other => "other",
    }
}

fn mode_name(m: DeviceMode) -> &'static str {
    match m {
        DeviceMode::Normal => "normal",
        DeviceMode::BluetoothHandsFree => "hands_free",
    }
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

fn device_json(d: &DeviceInfo, is_default: bool) -> serde_json::Value {
    serde_json::json!({
        "id": d.id.0,
        "name": d.name,
        "transport": transport_name(d.transport),
        "rate": d.nominal_rate,
        "channels": d.output_channels,
        "after_timestamp_ms": ms(d.reported_latency.after_timestamp),
        "total_latency_ms": ms(d.reported_latency.total),
        "buffer_frames": d.buffer_frames,
        "is_default": is_default,
        "mode": mode_name(d.mode),
        "busy": d.busy,
        "physical_group": d.physical_group,
        "can_be_default": d.can_be_default,
    })
}

fn devices(args: &[String], platform: &dyn Platform, out: &mut dyn Write) -> CmdResult {
    let mut json = false;
    for a in args {
        match a.as_str() {
            "--json" => json = true,
            other => return usage_error(&format!("unknown option `{other}`")),
        }
    }
    let list = platform.output_devices()?;
    let default = platform.default_output()?;
    let is_default = |d: &DeviceInfo| default.as_ref() == Some(&d.id);
    if json {
        let v: Vec<_> = list.iter().map(|d| device_json(d, is_default(d))).collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&v)?)?;
        return Ok(0);
    }
    for d in &list {
        writeln!(
            out,
            "{} {}\n    id={}  transport={}  rate={} Hz  ch={}  latency after/total={:.2}/{:.2} ms  buffer={}  mode={}{}",
            if is_default(d) { "*" } else { " " },
            d.name,
            d.id,
            transport_name(d.transport),
            d.nominal_rate,
            d.output_channels,
            ms(d.reported_latency.after_timestamp),
            ms(d.reported_latency.total),
            d.buffer_frames,
            mode_name(d.mode),
            if d.busy { "  busy" } else { "" },
        )?;
    }
    if list.is_empty() {
        writeln!(out, "(no output devices)")?;
    }
    Ok(0)
}

fn settings_cmd(args: &[String], path: &std::path::Path, out: &mut dyn Write) -> CmdResult {
    let mut path_only = false;
    for a in args {
        match a.as_str() {
            "--path" => path_only = true,
            other => return usage_error(&format!("unknown option `{other}`")),
        }
    }
    if path_only {
        writeln!(out, "{}", path.display())?;
        return Ok(0);
    }
    let settings = load_settings(path)?;
    writeln!(out, "{}", serde_json::to_string_pretty(&settings)?)?;
    Ok(0)
}

/// Reads the settings file; a missing file yields the defaults.
fn load_settings(path: &std::path::Path) -> Result<Settings, Box<dyn std::error::Error>> {
    let (settings, outcome) = settings::load(path);
    match outcome {
        settings::LoadOutcome::Unreadable(e) => Err(e.into()),
        _ => Ok(settings),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_names_match_serde() {
        for t in [
            Transport::BuiltIn,
            Transport::Usb,
            Transport::Bluetooth,
            Transport::BluetoothLe,
            Transport::Hdmi,
            Transport::DisplayPort,
            Transport::AirPlay,
            Transport::Thunderbolt,
            Transport::Pci,
            Transport::Virtual,
            Transport::Aggregate,
            Transport::Other,
        ] {
            let s = serde_json::to_value(t).unwrap();
            assert_eq!(s.as_str().unwrap(), transport_name(t));
        }
    }

    #[test]
    fn missing_settings_file_gives_defaults() {
        let p = std::env::temp_dir().join("wye-cli-test-does-not-exist/settings.json");
        assert_eq!(load_settings(&p).unwrap(), Settings::default());
    }

    #[test]
    fn unknown_option_is_usage_error() {
        let mut out = Vec::new();
        assert_eq!(
            settings_cmd(
                &["--bogus".into()],
                std::path::Path::new("settings.json"),
                &mut out
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn settings_path_prints_one_line() {
        let mut out = Vec::new();
        assert_eq!(
            settings_cmd(
                &["--path".into()],
                std::path::Path::new("settings.json"),
                &mut out
            )
            .unwrap(),
            0
        );
        let s = String::from_utf8(out).unwrap();
        assert!(s.trim_end().ends_with("settings.json"), "{s}");
        assert_eq!(s.lines().count(), 1);
    }
}
