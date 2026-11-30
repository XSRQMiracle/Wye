use crate::{i18n, logging, login_item, Audio};
use serde::Serialize;
use serde_json::{json, Value};
use std::process::Command;
use std::sync::{Arc, Mutex};
use tauri::{ipc::Channel, AppHandle, Manager, State};
use wye_core::engine::{EngineCommand, EngineSnapshot};

#[derive(Default)]
pub struct Feed {
    latest: Option<EngineSnapshot>,
    channel: Option<Channel<EngineSnapshot>>,
}

impl Feed {
    pub fn publish(&mut self, snapshot: EngineSnapshot) {
        if self
            .channel
            .as_ref()
            .is_some_and(|channel| channel.send(snapshot.clone()).is_err())
        {
            self.channel = None;
        }
        self.latest = Some(snapshot);
    }
}

#[tauri::command]
pub fn subscribe(
    engine: State<'_, Audio>,
    feed: State<'_, Arc<Mutex<Feed>>>,
    channel: Channel<EngineSnapshot>,
) -> Result<(), String> {
    let engine = engine.engine()?;
    let mut feed = feed.lock().unwrap_or_else(|e| e.into_inner());
    // Installing and seeding the subscriber share the publisher's lock, so an
    // older initial snapshot cannot overwrite a newer one during a reload.
    channel
        .send(feed.latest.clone().unwrap_or_else(|| engine.snapshot()))
        .map_err(|e| e.to_string())?;
    feed.channel = Some(channel);
    Ok(())
}

#[tauri::command]
pub fn engine_cmd(engine: State<'_, Audio>, cmd: EngineCommand) -> Result<(), String> {
    engine.engine()?.send(cmd);
    Ok(())
}

#[tauri::command]
pub fn get_snapshot(engine: State<'_, Audio>) -> Result<EngineSnapshot, String> {
    Ok(engine.engine()?.snapshot())
}

#[tauri::command]
pub fn get_launch_at_login(app: AppHandle) -> bool {
    login_item::is_enabled(&app)
}

#[tauri::command]
pub fn set_launch_at_login(app: AppHandle, on: bool) -> Result<bool, String> {
    let enabled = login_item::set_enabled(&app, on)?;
    app.state::<Audio>()
        .engine()?
        .send(EngineCommand::SetLaunchAtLogin { on: enabled });
    Ok(enabled)
}

#[derive(Serialize)]
pub struct AppInfo {
    version: &'static str,
    platform: &'static str,
    system_language: &'static str,
}

#[tauri::command]
pub fn app_info() -> AppInfo {
    AppInfo {
        version: env!("CARGO_PKG_VERSION"),
        platform: std::env::consts::OS,
        system_language: i18n::system_language(),
    }
}

#[tauri::command]
pub fn diagnostics(engine: State<'_, Audio>) -> Result<String, String> {
    #[cfg(target_os = "macos")]
    let os = Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output();
    #[cfg(windows)]
    let os = Command::new("cmd").args(["/d", "/c", "ver"]).output();
    #[cfg(not(any(target_os = "macos", windows)))]
    let os = Command::new("uname").arg("-r").output();
    let os_version = os
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned());
    let snapshot = engine.engine()?.snapshot();
    let mut report = json!({"version":env!("CARGO_PKG_VERSION"),"os":std::env::consts::OS,"os_version":os_version,
        "devices":snapshot.devices,"snapshot":snapshot,"logs":logging::tail(&logging::log_dir(),200)});
    let private: Vec<_> = ["HOME", "USERPROFILE", "USER", "USERNAME"]
        .into_iter()
        .filter_map(|k| std::env::var(k).ok())
        .filter(|s| !s.is_empty())
        .collect();
    redact(&mut report, &private);
    serde_json::to_string_pretty(&report).map_err(|e| e.to_string())
}

fn redact(value: &mut Value, private: &[String]) {
    match value {
        Value::String(s) => {
            for text in private {
                *s = s.replace(text, "…");
            }
        }
        Value::Object(map) => map.values_mut().for_each(|v| redact(v, private)),
        Value::Array(list) => list.iter_mut().for_each(|v| redact(v, private)),
        _ => {}
    }
}

#[tauri::command]
pub fn open_log_directory() -> Result<(), String> {
    let dir = logging::log_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    #[cfg(target_os = "macos")]
    let program = "/usr/bin/open";
    #[cfg(windows)]
    let program = "explorer.exe";
    #[cfg(not(any(target_os = "macos", windows)))]
    let program = "xdg-open";
    Command::new(program)
        .arg(dir)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn open_releases() -> Result<(), String> {
    const RELEASES: &str = "https://github.com/XSRQMiracle/Wye/releases";
    #[cfg(target_os = "macos")]
    let mut command = Command::new("/usr/bin/open");
    #[cfg(windows)]
    let mut command = {
        let mut cmd = Command::new("rundll32.exe");
        cmd.arg("url.dll,FileProtocolHandler");
        cmd
    };
    #[cfg(not(any(target_os = "macos", windows)))]
    let mut command = Command::new("xdg-open");
    command
        .arg(RELEASES)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn relaunch(app: AppHandle) {
    app.request_restart();
}

#[tauri::command]
pub fn quit(app: AppHandle) {
    app.exit(0);
}
