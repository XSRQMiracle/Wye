//! "Launch at login". macOS registers the app bundle itself as a login item through
//! `SMAppService.mainAppService` (listed under System Settings → General → Login Items and
//! follows the bundle when it is moved). Windows uses the autostart plugin (HKCU Run key).

use tauri::{AppHandle, Runtime};

#[cfg(target_os = "macos")]
mod imp {
    use objc2_service_management::{SMAppService, SMAppServiceStatus};

    pub fn is_enabled() -> bool {
        // SAFETY: plain class method / property getter, no preconditions.
        let status = unsafe { SMAppService::mainAppService().status() };
        status == SMAppServiceStatus::Enabled
    }

    pub fn set_enabled(on: bool) -> Result<(), String> {
        // SAFETY: as above; register/unregister report failure through NSError.
        unsafe {
            let service = SMAppService::mainAppService();
            let r = if on {
                service.registerAndReturnError()
            } else {
                service.unregisterAndReturnError()
            };
            r.map_err(|e| e.localizedDescription().to_string())?;
            if on && service.status() == SMAppServiceStatus::RequiresApproval {
                // The user disabled Wye in Login Items before; only they can re-allow it.
                SMAppService::openSystemSettingsLoginItems();
            }
        }
        Ok(())
    }
}

/// Whether the app is currently registered to start at login.
pub fn is_enabled<R: Runtime>(_app: &AppHandle<R>) -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::is_enabled()
    }
    #[cfg(windows)]
    {
        use tauri_plugin_autostart::ManagerExt;
        _app.autolaunch().is_enabled().unwrap_or(false)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

/// Registers or unregisters the login item. Returns the resulting state.
pub fn set_enabled<R: Runtime>(app: &AppHandle<R>, on: bool) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    imp::set_enabled(on)?;
    #[cfg(windows)]
    {
        use tauri_plugin_autostart::ManagerExt;
        let al = app.autolaunch();
        if on { al.enable() } else { al.disable() }.map_err(|e| e.to_string())?;
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = on;
    Ok(is_enabled(app))
}
