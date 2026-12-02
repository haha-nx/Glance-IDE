//! 本地 X Server 地址解析、跨平台探测与 Windows 托管 VcXsrv 生命周期管理。

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(windows)]
use super::protocol;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum X11Endpoint {
    Tcp { host: String, port: u16 },
    Unix(PathBuf),
}

#[derive(Debug, Clone)]
pub struct X11Target {
    pub endpoint: X11Endpoint,
    pub real_cookie: Option<[u8; 16]>,
    pub display_label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedX11Address {
    pub endpoint: X11Endpoint,
    pub display_num: Option<String>,
    pub display_label: String,
}

fn has_control_or_space(s: &str) -> bool {
    s.chars().any(|c| c.is_control() || c.is_whitespace())
}

fn parse_display_and_opt_screen(raw: &str) -> Result<(u16, Option<u16>), String> {
    let parts: Vec<&str> = raw.split('.').collect();
    if parts.len() > 2 || parts[0].is_empty() {
        return Err(format!("无效的 X11 显示号格式: {raw}"));
    }
    let display: u16 = parts[0]
        .parse()
        .map_err(|_| format!("无效的 X11 显示号: {}", parts[0]))?;
    let screen = if parts.len() == 2 {
        if parts[1].is_empty() {
            return Err(format!("无效的 X11 screen 编号: {raw}"));
        }
        Some(
            parts[1]
                .parse::<u16>()
                .map_err(|_| format!("无效的 X11 screen 编号: {}", parts[1]))?,
        )
    } else {
        None
    };
    Ok((display, screen))
}

fn extract_unix_socket_display(path: &str) -> Option<String> {
    if let Some((_, tail)) = path.rsplit_once(':') {
        let disp = tail.split('.').next().unwrap_or("");
        if !disp.is_empty() && disp.chars().all(|c| c.is_ascii_digit()) {
            return Some(disp.to_string());
        }
    }
    let file_name = Path::new(path).file_name()?.to_str()?;
    if let Some(rest) = file_name.strip_prefix('X') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            return Some(rest.to_string());
        }
    }
    None
}

/// 解析自定义或 `DISPLAY` 风格的 X11 地址（可注入平台参数便于跨平台单元测试）。
pub fn parse_x11_address_for_platform(
    raw: &str,
    is_unix: bool,
    unix_socket_exists: impl Fn(&Path) -> bool,
) -> Result<ParsedX11Address, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("X11 地址不能为空".into());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("X11 地址包含非法控制字符".into());
    }

    if trimmed.starts_with('/') {
        let path = PathBuf::from(trimmed);
        return Ok(ParsedX11Address {
            endpoint: X11Endpoint::Unix(path),
            display_num: extract_unix_socket_display(trimmed),
            display_label: trimmed.to_string(),
        });
    }

    if let Some(rest) = trimmed.strip_prefix(':') {
        if has_control_or_space(rest) {
            return Err(format!("无效的 X11 地址: {trimmed}"));
        }
        let (display, _screen) = parse_display_and_opt_screen(rest)?;
        let port = 6000u16
            .checked_add(display)
            .ok_or_else(|| format!("X11 显示号超出端口范围: {display}"))?;
        let sock_path = PathBuf::from(format!("/tmp/.X11-unix/X{display}"));
        let endpoint = if is_unix && unix_socket_exists(&sock_path) {
            X11Endpoint::Unix(sock_path)
        } else {
            X11Endpoint::Tcp {
                host: "127.0.0.1".to_string(),
                port,
            }
        };
        return Ok(ParsedX11Address {
            endpoint,
            display_num: Some(display.to_string()),
            display_label: trimmed.to_string(),
        });
    }

    let (host_raw, rest) = trimmed
        .rsplit_once(':')
        .ok_or_else(|| format!("无效的 X11 地址格式（需为 host:port、host:display 或 :display）: {trimmed}"))?;
    if host_raw.is_empty() || rest.is_empty() || has_control_or_space(host_raw) || has_control_or_space(rest) {
        return Err(format!("无效的 X11 地址: {trimmed}"));
    }

    let host = if let Some(inner) = host_raw.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        if inner.is_empty() || inner.contains('[') || inner.contains(']') {
            return Err(format!("无效的 IPv6 主机地址: {host_raw}"));
        }
        inner.to_string()
    } else {
        if host_raw.contains(':') || host_raw.contains('[') || host_raw.contains(']') {
            return Err(format!("IPv6 地址请使用方括号包裹，例如 [::1]:0: {trimmed}"));
        }
        host_raw.to_string()
    };

    let (val, screen) = parse_display_and_opt_screen(rest)?;
    let (port, display_num) = if screen.is_some() {
        if val >= 6000 {
            return Err(format!("带 screen 后缀时需使用显示号而非端口号: {trimmed}"));
        }
        let port = 6000u16
            .checked_add(val)
            .ok_or_else(|| format!("X11 显示号超出端口范围: {val}"))?;
        (port, Some(val.to_string()))
    } else if val >= 6000 {
        (val, Some((val - 6000).to_string()))
    } else {
        let port = 6000u16
            .checked_add(val)
            .ok_or_else(|| format!("X11 显示号超出端口范围: {val}"))?;
        (port, Some(val.to_string()))
    };

    Ok(ParsedX11Address {
        endpoint: X11Endpoint::Tcp { host, port },
        display_num,
        display_label: trimmed.to_string(),
    })
}

pub fn parse_x11_address(raw: &str) -> Result<ParsedX11Address, String> {
    parse_x11_address_for_platform(raw, cfg!(unix), |p| p.exists())
}

/// 探测本地 X11 端点是否可达。
pub async fn probe_endpoint(endpoint: &X11Endpoint, timeout: Duration) -> Result<(), String> {
    match endpoint {
        X11Endpoint::Tcp { host, port } => {
            tokio::time::timeout(timeout, tokio::net::TcpStream::connect((host.as_str(), *port)))
                .await
                .map_err(|_| format!("连接 {host}:{port} 超时"))?
                .map_err(|e| format!("无法连接 {host}:{port}: {e}"))?;
            Ok(())
        }
        X11Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                tokio::time::timeout(timeout, tokio::net::UnixStream::connect(path))
                    .await
                    .map_err(|_| format!("连接 Unix Socket {} 超时", path.display()))?
                    .map_err(|e| format!("无法连接 Unix Socket {}: {e}", path.display()))?;
                Ok(())
            }
            #[cfg(not(unix))]
            {
                Err(format!(
                    "当前操作系统不支持连接 Unix Domain Socket: {}",
                    path.display()
                ))
            }
        }
    }
}

/// 在指定端口范围（默认 6010..=6099）查找首个空闲的本地 X11 端口，返回 `(port, display_num)`。
pub fn find_free_display_port_in_range(start_port: u16, end_port: u16) -> Result<(u16, u16), String> {
    for port in start_port..=end_port {
        if port < 6000 {
            continue;
        }
        if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
            drop(listener);
            return Ok((port, port - 6000));
        }
    }
    Err(format!(
        "在 {start_port}..={end_port} 范围内未找到可用 X11 显示端口"
    ))
}

pub fn find_free_display_port() -> Result<(u16, u16), String> {
    find_free_display_port_in_range(6010, 6099)
}

#[cfg(unix)]
pub async fn probe_unix_auto_target() -> Result<X11Target, String> {
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(disp) = std::env::var("DISPLAY") {
        let trimmed = disp.trim();
        if !trimmed.is_empty() {
            candidates.push(trimmed.to_string());
        }
    }
    candidates.push("/tmp/.X11-unix/X0".to_string());
    candidates.push("127.0.0.1:6000".to_string());

    for raw in candidates {
        let Ok(parsed) = parse_x11_address(&raw) else {
            continue;
        };
        if probe_endpoint(&parsed.endpoint, Duration::from_millis(600))
            .await
            .is_ok()
        {
            let real_cookie =
                super::protocol::read_system_xauth_cookie(parsed.display_num.as_deref());
            return Ok(X11Target {
                endpoint: parsed.endpoint,
                real_cookie,
                display_label: parsed.display_label,
            });
        }
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/Applications/Utilities/XQuartz.app").exists() {
            Err("未检测到运行中的 XQuartz，请先启动 XQuartz 或在终端运行一次 xterm".into())
        } else {
            Err("未检测到运行中的 XQuartz，请先安装或启动 XQuartz".into())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("未检测到可用的本地 X Server（请检查 DISPLAY 或启动 X11 服务）".into())
    }
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VcXsrvOrigin {
    Bundled,
    System,
}

#[cfg(windows)]
pub fn find_vcxsrv_binary(resource_dir: Option<&Path>) -> Option<(PathBuf, VcXsrvOrigin)> {
    let mut candidates: Vec<(PathBuf, VcXsrvOrigin)> = Vec::new();

    if let Some(res) = resource_dir {
        candidates.push((res.join("vcxsrv").join("vcxsrv.exe"), VcXsrvOrigin::Bundled));
        candidates.push((
            res.join("resources").join("vcxsrv").join("vcxsrv.exe"),
            VcXsrvOrigin::Bundled,
        ));
    }

    // 开发环境路径（cwd 为仓库根目录或 src-tauri）
    candidates.push((
        PathBuf::from("src-tauri/resources/vcxsrv/vcxsrv.exe"),
        VcXsrvOrigin::Bundled,
    ));
    candidates.push((
        PathBuf::from("resources/vcxsrv/vcxsrv.exe"),
        VcXsrvOrigin::Bundled,
    ));

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push((dir.join("vcxsrv").join("vcxsrv.exe"), VcXsrvOrigin::Bundled));
            candidates.push((
                dir.join("resources").join("vcxsrv").join("vcxsrv.exe"),
                VcXsrvOrigin::Bundled,
            ));
        }
    }

    candidates.push((
        PathBuf::from(r"C:\Program Files\VcXsrv\vcxsrv.exe"),
        VcXsrvOrigin::System,
    ));
    candidates.push((
        PathBuf::from(r"C:\Program Files (x86)\VcXsrv\vcxsrv.exe"),
        VcXsrvOrigin::System,
    ));

    candidates
        .into_iter()
        .find(|(path, _)| path.is_file())
}

#[cfg(windows)]
mod win32_job {
    use std::ffi::c_void;
    use std::mem::size_of;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    pub(super) struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(lp_job_attributes: *mut c_void, lp_name: *const u16) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_information_class: u32,
            lp_job_object_information: *const c_void,
            cb_job_object_information_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(h_job: *mut c_void, h_process: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(super) struct Win32JobGuard(*mut c_void);

    // SAFETY: Windows Job Object 内核句柄可在线程间传递，且仅在 Drop 时调用 CloseHandle 释放。
    unsafe impl Send for Win32JobGuard {}
    unsafe impl Sync for Win32JobGuard {}

    impl Drop for Win32JobGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
                self.0 = std::ptr::null_mut();
            }
        }
    }

    pub(super) fn create_kill_on_close_job() -> Result<Win32JobGuard, String> {
        let job = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
        if job.is_null() {
            return Err(format!(
                "CreateJobObjectW 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        let guard = Win32JobGuard(job);

        let mut info = JobObjectExtendedLimitInformation::default();
        info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                guard.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION,
                (&info as *const JobObjectExtendedLimitInformation).cast::<c_void>(),
                size_of::<JobObjectExtendedLimitInformation>() as u32,
            )
        };
        if ok == 0 {
            return Err(format!(
                "SetInformationJobObject 失败: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(guard)
    }

    pub(super) fn assign_to_kill_on_close_job(process_handle: *mut c_void) -> Option<Win32JobGuard> {
        let guard = match create_kill_on_close_job() {
            Ok(g) => g,
            Err(e) => {
                log::warn!("创建 Win32 Job Object 失败，仅依赖子进程显式回收: {e}");
                return None;
            }
        };
        let ok = unsafe { AssignProcessToJobObject(guard.0, process_handle) };
        if ok == 0 {
            log::warn!(
                "AssignProcessToJobObject 失败: {}",
                std::io::Error::last_os_error()
            );
            return None;
        }
        Some(guard)
    }

    #[cfg(test)]
    pub(super) fn extended_limit_info_size() -> usize {
        size_of::<JobObjectExtendedLimitInformation>()
    }
}

#[cfg(windows)]
pub struct ManagedXServer {
    child: tokio::process::Child,
    display_num: u16,
    port: u16,
    real_cookie: [u8; 16],
    xauth_path: PathBuf,
    _job: Option<win32_job::Win32JobGuard>,
}

#[cfg(windows)]
impl ManagedXServer {
    pub fn is_running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn display_label(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    pub fn target(&self) -> X11Target {
        X11Target {
            endpoint: X11Endpoint::Tcp {
                host: "127.0.0.1".to_string(),
                port: self.port,
            },
            real_cookie: Some(self.real_cookie),
            display_label: self.display_label(),
        }
    }

    pub fn stop(&mut self) {
        let _ = self.child.start_kill();
        self._job = None;
        let _ = std::fs::remove_file(&self.xauth_path);
    }
}

#[cfg(windows)]
impl Drop for ManagedXServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
pub async fn spawn_managed_vcxsrv(
    exe_path: &Path,
    temp_dir: &Path,
    real_cookie: [u8; 16],
) -> Result<ManagedXServer, String> {
    let (port, display_num) = find_free_display_port()?;
    let display_str = display_num.to_string();
    let xauth_path = temp_dir.join(format!("glance-xauth-{}-{display_num}", std::process::id()));
    protocol::write_local_xauth_file(&xauth_path, &display_str, &real_cookie)?;

    let mut cmd = tokio::process::Command::new(exe_path);
    if let Some(dir) = exe_path.parent() {
        cmd.current_dir(dir);
    }
    cmd.arg(format!(":{display_num}"))
        .arg("-multiwindow")
        .arg("-clipboard")
        .arg("-wgl")
        .arg("-noreset")
        .arg("-silent-dup-error")
        .arg("-auth")
        .arg(&xauth_path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&xauth_path);
            return Err(format!("启动托管 VcXsrv 失败 ({}): {e}", exe_path.display()));
        }
    };

    let job = child
        .raw_handle()
        .and_then(|h| win32_job::assign_to_kill_on_close_job(h));

    let mut server = ManagedXServer {
        child,
        display_num,
        port,
        real_cookie,
        xauth_path,
        _job: job,
    };

    let endpoint = X11Endpoint::Tcp {
        host: "127.0.0.1".to_string(),
        port,
    };

    for _ in 0..50 {
        match server.child.try_wait() {
            Ok(Some(status)) => {
                server.stop();
                return Err(format!(
                    "托管 VcXsrv 启动后立即退出（退出码: {}）",
                    status
                        .code()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "未知".into())
                ));
            }
            Ok(None) => {}
            Err(e) => {
                server.stop();
                return Err(format!("检查托管 VcXsrv 状态失败: {e}"));
            }
        }

        if probe_endpoint(&endpoint, Duration::from_millis(80))
            .await
            .is_ok()
        {
            log::info!(
                "托管 VcXsrv 已就绪: display=:{}, port={}",
                server.display_num,
                server.port
            );
            return Ok(server);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    server.stop();
    Err(format!(
        "托管 VcXsrv 启动超时 (>5s)，端口 127.0.0.1:{port} 未就绪"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_x11_address_accepts_valid_variants() {
        let p1 = parse_x11_address_for_platform("127.0.0.1:6000", false, |_| false).unwrap();
        assert_eq!(
            p1.endpoint,
            X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6000
            }
        );
        assert_eq!(p1.display_num.as_deref(), Some("0"));

        let p2 = parse_x11_address_for_platform("localhost:0", false, |_| false).unwrap();
        assert_eq!(
            p2.endpoint,
            X11Endpoint::Tcp {
                host: "localhost".into(),
                port: 6000
            }
        );
        assert_eq!(p2.display_num.as_deref(), Some("0"));

        let p3 = parse_x11_address_for_platform("127.0.0.1:10.0", false, |_| false).unwrap();
        assert_eq!(
            p3.endpoint,
            X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6010
            }
        );
        assert_eq!(p3.display_num.as_deref(), Some("10"));

        // Windows 下 `:2` 解析为 TCP 127.0.0.1:6002
        let p4_win = parse_x11_address_for_platform(":2", false, |_| true).unwrap();
        assert_eq!(
            p4_win.endpoint,
            X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6002
            }
        );

        // Unix 下若 socket 存在则优先解析为 Unix Domain Socket，否则回退 TCP
        let p4_unix = parse_x11_address_for_platform(":2", true, |p| {
            p == Path::new("/tmp/.X11-unix/X2")
        })
        .unwrap();
        assert_eq!(
            p4_unix.endpoint,
            X11Endpoint::Unix(PathBuf::from("/tmp/.X11-unix/X2"))
        );
        assert_eq!(p4_unix.display_num.as_deref(), Some("2"));

        let p4_unix_fallback = parse_x11_address_for_platform(":2", true, |_| false).unwrap();
        assert_eq!(
            p4_unix_fallback.endpoint,
            X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6002
            }
        );

        // IPv6 括号地址
        let p5 = parse_x11_address_for_platform("[::1]:0", false, |_| false).unwrap();
        assert_eq!(
            p5.endpoint,
            X11Endpoint::Tcp {
                host: "::1".into(),
                port: 6000
            }
        );

        // macOS / Unix socket 绝对路径（含 launchd 路径）
        let p6 = parse_x11_address_for_platform(
            "/private/tmp/com.apple.launchd.abc/org.xquartz:0",
            true,
            |_| false,
        )
        .unwrap();
        assert_eq!(
            p6.endpoint,
            X11Endpoint::Unix(PathBuf::from(
                "/private/tmp/com.apple.launchd.abc/org.xquartz:0"
            ))
        );
        assert_eq!(p6.display_num.as_deref(), Some("0"));

        let p7 = parse_x11_address_for_platform("/tmp/.X11-unix/X1", true, |_| false).unwrap();
        assert_eq!(p7.display_num.as_deref(), Some("1"));
    }

    #[test]
    fn parse_x11_address_rejects_invalid_formats() {
        for bad in [
            "",
            "   ",
            "invalid",
            ":abc",
            ":99999",
            ":0.1.2",
            "127.0.0.1:",
            "127.0.0.1:6000.0",
            "127.0.0.1:10.abc",
            "::1:0",
            "host name:0",
        ] {
            assert!(
                parse_x11_address_for_platform(bad, false, |_| false).is_err(),
                "应当拒绝非法地址: {bad:?}"
            );
        }
    }

    #[test]
    fn find_free_display_port_skips_occupied_port() {
        let occupied = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port0 = occupied.local_addr().unwrap().port();
        if port0 >= 6000 && port0 < u16::MAX {
            let (found_port, found_disp) =
                find_free_display_port_in_range(port0, port0.saturating_add(10)).unwrap();
            assert_ne!(found_port, port0);
            assert_eq!(found_disp, found_port - 6000);
        }
        drop(occupied);
    }

    #[cfg(windows)]
    #[test]
    fn win32_job_object_creation_succeeds() {
        #[cfg(target_pointer_width = "64")]
        assert_eq!(win32_job::extended_limit_info_size(), 144);
        assert!(win32_job::create_kill_on_close_job().is_ok());
    }
}
