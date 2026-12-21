//! SSH X11 转发配置与状态探测薄命令层。

use tauri::State;

use crate::app_services::x11::X11StatusDto;
use crate::AppState;

use super::CmdError;

#[tauri::command]
pub async fn x11_set_config(
    state: State<'_, AppState>,
    enabled: bool,
    display_address: String,
) -> Result<(), CmdError> {
    state.x11.set_config(enabled, display_address);
    state.x11.prewarm();
    Ok(())
}

#[tauri::command]
pub async fn x11_get_status(state: State<'_, AppState>) -> Result<X11StatusDto, CmdError> {
    Ok(state.x11.get_status().await)
}
