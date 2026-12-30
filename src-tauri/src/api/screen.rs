//! 截图 API

use tauri::{AppHandle, State};

use crate::core::permission::{require, PermissionEngine};
use crate::error::{Result, VoloError};
use crate::plugin::manager::PluginState;

#[cfg(target_os = "macos")]
use base64::Engine;

/// 非交互整屏截图 primitive，后台只检查系统权限，不弹出授权提示。
/// 截图结果保持 PNG data URI，不经过临时文件或系统剪贴板。
pub(crate) fn capture_screen_image() -> Result<String> {
    #[cfg(target_os = "macos")]
    {
        crate::platform::macos::screen::capture_primary(false)
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err(VoloError::Other(
            "Screen capture not supported on this platform".to_string(),
        ))
    }
}

/// 截取屏幕
#[tauri::command]
pub async fn screen_capture(
    app: AppHandle,
    engine: State<'_, PermissionEngine>,
    plugins: State<'_, PluginState>,
    plugin_id: Option<String>,
) -> Result<String> {
    require(
        &app,
        &engine,
        &plugins,
        plugin_id.as_deref(),
        "screen.capture",
        None,
    )
    .await?;

    // ScreenCaptureKit uses asynchronous system callbacks. Keep the waiting
    // worker off the Tauri async executor; only an interactive command may
    // request the OS Screen Recording permission.
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(|| crate::platform::macos::screen::capture_primary(true))
            .await
            .map_err(|error| VoloError::Other(format!("Screen capture worker failed: {error}")))?
    }
    #[cfg(not(target_os = "macos"))]
    {
        capture_screen_image()
    }
}

/// 截取选定区域。
///
/// 这是交互式能力，需要用户现场框选区域，因此只保留前台命令，不提供给后台 Headless Tool。
#[tauri::command]
pub async fn screen_capture_area(
    app: AppHandle,
    engine: State<'_, PermissionEngine>,
    plugins: State<'_, PluginState>,
    plugin_id: Option<String>,
) -> Result<String> {
    require(
        &app,
        &engine,
        &plugins,
        plugin_id.as_deref(),
        "screen.capture",
        None,
    )
    .await?;

    #[cfg(target_os = "macos")]
    {
        let temp_dir = std::env::temp_dir();
        let temp_file = temp_dir.join(format!("volo_capture_{}.png", uuid::Uuid::new_v4()));

        let output = std::process::Command::new("screencapture")
            .arg("-x")
            .arg("-s")
            .arg(&temp_file)
            .output()
            .map_err(|error| VoloError::Other(format!("Failed to capture screen: {}", error)))?;

        if !output.status.success() {
            return Err(VoloError::Other(
                "Screen capture cancelled or failed".to_string(),
            ));
        }

        if !temp_file.exists() {
            return Err(VoloError::Other(
                "Screen capture failed: no file created".to_string(),
            ));
        }

        let image_data = std::fs::read(&temp_file)?;
        let _ = std::fs::remove_file(&temp_file);

        let base64 = base64::engine::general_purpose::STANDARD.encode(image_data);
        Ok(format!("data:image/png;base64,{}", base64))
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err(VoloError::Other(
            "Screen capture not supported on this platform".to_string(),
        ))
    }
}
