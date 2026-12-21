// Windows 下全构建统一使用 GUI 子系统，确保作为 VcXsrv 静默 COMSPEC 代理时（含 Debug）绝不弹出终端窗口；
// Debug 模式正常启动主程序时通过 AttachConsole 保留 `npm run tauri dev` 终端日志输出。
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(windows)]
    if let Some(code) = glance_ide_lib::app_services::x11::server::maybe_run_silent_comspec_proxy()
    {
        std::process::exit(code);
    }

    #[cfg(all(windows, debug_assertions))]
    glance_ide_lib::app_services::x11::server::attach_parent_console_for_debug();

    glance_ide_lib::run()
}
