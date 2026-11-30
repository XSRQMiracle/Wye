use crate::{commands, i18n, login_item, Audio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager};
use wye_core::engine::{EngineCommand, EngineSnapshot, EngineStatus, Notice};

const ID: &str = "wye";
const IDLE: Image<'static> = tauri::include_image!("icons/tray-idle.png");
const RUNNING: Image<'static> = tauri::include_image!("icons/tray-running.png");
const ATTENTION: Image<'static> = tauri::include_image!("icons/tray-attention.png");

#[derive(Default)]
pub struct Panel {
    hidden: Mutex<Option<Instant>>,
}

pub fn hide(app: &AppHandle) {
    let Some(win) = app.get_webview_window("main") else {
        return;
    };
    if win.is_visible().unwrap_or(false) && win.hide().is_ok() {
        *app.state::<Panel>()
            .hidden
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
        if let Some(audio) = app.try_state::<Audio>() {
            if let Ok(engine) = audio.engine() {
                engine.send(EngineCommand::SetDebugStreaming { on: false });
            }
        }
    }
}

pub fn show(app: &AppHandle) -> tauri::Result<()> {
    let Some(win) = app.get_webview_window("main") else {
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    if let Some(rect) = app.tray_by_id(ID).map(|t| t.rect()).transpose()?.flatten() {
        let pos = rect.position.to_physical::<f64>(1.);
        let size = rect.size.to_physical::<f64>(1.);
        // The tray reports physical coordinates. The backend's macOS point lookup
        // takes Quartz display coordinates (points), so match physical bounds first.
        let center = pos.x + size.width / 2.;
        if let Some(monitor) = win.available_monitors()?.into_iter().find(|m| {
            let p = m.position();
            let s = m.size();
            center >= f64::from(p.x)
                && center < f64::from(p.x) + f64::from(s.width)
                && pos.y >= f64::from(p.y)
                && pos.y < f64::from(p.y) + f64::from(s.height)
        }) {
            let scale = monitor.scale_factor();
            let work = monitor.work_area();
            let window = win.outer_size()?.to_logical::<f64>(win.scale_factor()?);
            let left = f64::from(work.position.x) / scale;
            let top = f64::from(work.position.y) / scale;
            let right = left + f64::from(work.size.width) / scale - window.width;
            let bottom = top + f64::from(work.size.height) / scale - window.height;
            let x = (center / scale - window.width / 2.).clamp(left, right.max(left));
            let y = ((pos.y + size.height) / scale + 4.).clamp(top, bottom.max(top));
            win.set_position(tauri::LogicalPosition::new(x, y))?;
        }
    }
    #[cfg(windows)]
    {
        use tauri_plugin_positioner::{Position, WindowExt};
        if win.move_window_constrained(Position::TrayCenter).is_err() {
            win.center()?;
        }
    }
    #[cfg(target_os = "macos")]
    app.show()?;
    win.show()?;
    win.set_focus()?;
    if let Some(audio) = app.try_state::<Audio>() {
        if let Ok(engine) = audio.engine() {
            engine.send(EngineCommand::SetDebugStreaming { on: true });
        }
    }
    Ok(())
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Icon {
    Idle,
    Running,
    Attention,
}

#[derive(PartialEq, Eq, Clone, Copy)]
struct Presentation {
    lang: &'static str,
    paused: bool,
    login: bool,
    icon: Icon,
}

impl Presentation {
    fn apply(self, app: &AppHandle) -> tauri::Result<()> {
        let Some(tray) = app.tray_by_id(ID) else {
            return Ok(());
        };
        let text = i18n::Strings::load(self.lang);
        let item = |id, key| MenuItem::with_id(app, id, text.get(key), true, None::<&str>);
        let open = item("open", "tray.open")?;
        let pause = item(
            "pause",
            if self.paused {
                "tray.resume"
            } else {
                "tray.pause"
            },
        )?;
        let login = CheckMenuItem::with_id(
            app,
            "login",
            text.get("tray.launch_at_login"),
            true,
            self.login,
            None::<&str>,
        )?;
        let sep = PredefinedMenuItem::separator(app)?;
        let quit = item("quit", "tray.quit")?;
        tray.set_menu(Some(Menu::with_items(
            app,
            &[&open, &pause, &login, &sep, &quit],
        )?))?;
        tray.set_tooltip(Some(text.get("tray.tooltip")))?;
        let icon = match self.icon {
            Icon::Idle => IDLE,
            Icon::Running => RUNNING,
            Icon::Attention => ATTENTION,
        };
        tray.set_icon_with_as_template(Some(icon), cfg!(target_os = "macos"))
    }
}

pub struct Tray(Mutex<Presentation>);

impl Tray {
    pub fn update(&self, app: &AppHandle, snapshot: &EngineSnapshot) {
        let attention = snapshot.notices.iter().any(|n| {
            matches!(
                n,
                Notice::PermissionNeeded
                    | Notice::MicPermissionNeeded
                    | Notice::CaptureSlow
                    | Notice::MirrorLate { .. }
                    | Notice::HandsFree { .. }
                    | Notice::ClockOutOfRange { .. }
            )
        }) || matches!(
            snapshot.status,
            EngineStatus::Failed { .. }
                | EngineStatus::Recovering { .. }
                | EngineStatus::NeedsPermission
        );
        let value = Presentation {
            lang: i18n::resolve(&snapshot.settings.language),
            paused: matches!(snapshot.status, EngineStatus::Paused),
            login: snapshot.settings.launch_at_login,
            icon: if attention {
                Icon::Attention
            } else if matches!(snapshot.status, EngineStatus::Running { .. }) {
                Icon::Running
            } else {
                Icon::Idle
            },
        };
        let mut current = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if *current != value {
            *current = value;
            let handle = app.clone();
            let _ = app.run_on_main_thread(move || {
                if let Err(error) = value.apply(&handle) {
                    tracing::error!(%error, "Could not update tray");
                }
            });
        }
    }
}

pub fn create(app: &AppHandle) -> tauri::Result<Tray> {
    let initial = Presentation {
        lang: i18n::system_language(),
        paused: false,
        login: login_item::is_enabled(app),
        icon: Icon::Idle,
    };
    TrayIconBuilder::with_id(ID)
        .icon(IDLE)
        .icon_as_template(true)
        .show_menu_on_left_click(false)
        .on_tray_icon_event(|tray, event| {
            let app = tray.app_handle();
            tauri_plugin_positioner::on_tray_event(app, &event);
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                let recently_hidden = app
                    .state::<Panel>()
                    .hidden
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(200));
                if recently_hidden {
                    return;
                }
                if app
                    .get_webview_window("main")
                    .is_some_and(|w| w.is_visible().unwrap_or(false))
                {
                    hide(app);
                } else if let Err(error) = show(app) {
                    tracing::error!(%error, "Could not open panel");
                }
            }
        })
        .on_menu_event(|app, event| match event.id().as_ref() {
            "open" => {
                if let Err(error) = show(app) {
                    tracing::error!(%error, "Could not open panel");
                }
            }
            "pause" => {
                if let Ok(engine) = app.state::<Audio>().engine() {
                    engine.send(EngineCommand::SetPaused {
                        paused: !matches!(engine.snapshot().status, EngineStatus::Paused),
                    });
                }
            }
            "login" => {
                if let Err(error) =
                    commands::set_launch_at_login(app.clone(), !login_item::is_enabled(app))
                {
                    tracing::error!(%error, "Could not change login item");
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .build(app)?;
    initial.apply(app)?;
    Ok(Tray(Mutex::new(initial)))
}
