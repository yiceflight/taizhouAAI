use tauri::{AppHandle, Manager};
use tauri_plugin_autostart::ManagerExt;

pub const FLAG: &str = "--start-at-login";

#[tauri::command]
pub fn get_autostart(app: AppHandle) -> Result<Option<bool>, String> {
    if crate::environment::IS_TEST {
        return Ok(None);
    }
    app.autolaunch()
        .is_enabled()
        .map(Some)
        .map_err(|e| format!("无法读取系统启动项：{e}"))
}

#[tauri::command]
pub fn set_autostart(app: AppHandle, enabled: bool) -> Result<bool, String> {
    if crate::environment::IS_TEST {
        return Err("测试版不修改系统启动项。".into());
    }
    let manager = app.autolaunch();
    if enabled {
        manager.enable()
    } else {
        manager.disable()
    }
    .map_err(|e| format!("无法修改系统启动项：{e}"))?;
    if get_autostart(app.clone())? != Some(enabled) {
        return Err("系统启动项未生效，请检查系统的登录项权限。".into());
    }
    Ok(enabled)
}

pub fn connect_browser(app: &AppHandle) {
    if crate::environment::IS_TEST || !std::env::args_os().any(|arg| arg == FLAG) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        if app.state::<crate::bridge::Bridge>().status().connected
            || get_autostart(app.clone()) != Ok(Some(true))
        {
            return;
        }
        // Only at OS login. Do not reopen Chrome if the user quits it later.
        if let Err(error) = crate::open_in_chrome("about:blank") {
            crate::runtime_log::record(
                &app,
                "warning",
                "app",
                "app.browser_start_failed",
                "登录后未能打开 Chrome",
                serde_json::json!({"error":error}),
            );
        }
    });
}
