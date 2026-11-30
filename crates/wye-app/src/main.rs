#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod commands;
mod i18n;
mod logging;
mod login_item;
mod tray;

use std::sync::{Arc, Mutex};
use tauri::{Manager, RunEvent, WindowEvent};
use wye_core::engine::{Engine, EngineCommand, EngineOptions, SystemClock};

/// The control thread is joined on exit, before the application releases its platform hooks.
struct Audio(Mutex<Option<Arc<Engine>>>);

impl Audio {
    fn engine(&self) -> Result<Arc<Engine>, String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Wye is closing".into())
    }
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--cli") {
        let args = std::env::args().skip(2).collect();
        std::process::exit(wye_cli::main_entry(args));
    }

    logging::init();
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _, _| {
            if let Err(error) = tray::show(app) {
                tracing::error!(%error, "Could not open the panel");
            }
        }))
        .plugin(tauri_plugin_positioner::init());
    #[cfg(windows)]
    let builder = builder.plugin(tauri_plugin_autostart::Builder::new().build());

    let app = builder
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let settings_path =
                wye_core::settings::default_path().ok_or("Missing settings directory")?;
            let platform = wye_cli::native_platform()?;
            app.manage(tray::Panel::default());
            let tray = tray::create(app.handle())?;
            let feed = Arc::new(Mutex::new(commands::Feed::default()));
            app.manage(feed.clone());
            let handle = app.handle().clone();
            let engine = Engine::start(
                platform,
                EngineOptions {
                    settings_path,
                    clock: Arc::new(SystemClock),
                    manual_tick: None,
                },
                Box::new(move |snapshot| {
                    tray.update(&handle, &snapshot);
                    feed.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .publish(snapshot);
                }),
            )?;
            engine.send(EngineCommand::SetLaunchAtLogin {
                on: login_item::is_enabled(app.handle()),
            });
            app.manage(Audio(Mutex::new(Some(Arc::new(engine)))));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::engine_cmd,
            commands::get_snapshot,
            commands::subscribe,
            commands::set_launch_at_login,
            commands::get_launch_at_login,
            commands::diagnostics,
            commands::open_log_directory,
            commands::open_releases,
            commands::relaunch,
            commands::quit,
            commands::app_info,
        ])
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            match event {
                WindowEvent::Focused(false) => tray::hide(window.app_handle()),
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    tray::hide(window.app_handle());
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("Could not initialize Wye");
    app.run(|handle, event| {
        #[cfg(target_os = "macos")]
        if matches!(
            event,
            RunEvent::Reopen {
                has_visible_windows: false,
                ..
            }
        ) {
            if let Err(error) = tray::show(handle) {
                tracing::error!(%error, "Could not reopen panel");
            }
        }
        if matches!(event, RunEvent::Exit) {
            if let Some(engine) = handle
                .state::<Audio>()
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                engine.send(EngineCommand::Shutdown);
                drop(engine);
            }
            logging::shutdown();
        }
    });
}
