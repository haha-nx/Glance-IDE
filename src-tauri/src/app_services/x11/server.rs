//! 本地 X Server 地址解析、跨平台探测与 Windows 托管 VcXsrv 生命周期管理。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener};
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

/// 为 TCP X11 目标解析直连地址列表：
/// - 纯 IP 直接返回，绕过 DNS 解析与线程池开销；
/// - `localhost` 优先 `127.0.0.1` 再回退 `[::1]`，消除 Windows 下优先尝试 IPv6 导致的 200ms–1s 连接卡顿。
pub fn resolve_tcp_fast_addrs(host: &str, port: u16) -> Option<Vec<SocketAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Some(vec![SocketAddr::new(ip, port)]);
    }
    if host.eq_ignore_ascii_case("localhost") {
        return Some(vec![
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
        ]);
    }
    None
}

/// 低延迟建立本地 X11 TCP 连接并立即禁用 Nagle 算法。
pub async fn connect_tcp_fast(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<tokio::net::TcpStream, String> {
    let connect_fut = async {
        if let Some(addrs) = resolve_tcp_fast_addrs(host, port) {
            let mut last_err = None;
            for addr in addrs {
                match tokio::net::TcpStream::connect(addr).await {
                    Ok(stream) => return Ok(stream),
                    Err(e) => last_err = Some(e),
                }
            }
            return Err(last_err.unwrap_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "无可用本地地址")
            }));
        }
        tokio::net::TcpStream::connect((host, port)).await
    };

    let stream = tokio::time::timeout(timeout, connect_fut)
        .await
        .map_err(|_| format!("连接 {host}:{port} 超时"))?
        .map_err(|e| format!("无法连接 {host}:{port}: {e}"))?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// 探测本地 X11 端点是否可达。
pub async fn probe_endpoint(endpoint: &X11Endpoint, timeout: Duration) -> Result<(), String> {
    match endpoint {
        X11Endpoint::Tcp { host, port } => {
            let _ = connect_tcp_fast(host, *port, timeout).await?;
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

/// 判断 Unix Socket 路径是否为 macOS XQuartz 的 launchd 按需拉起套接字。
pub fn is_macos_launchd_xquartz_socket(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    raw.contains("com.apple.launchd") && raw.contains("org.xquartz")
}

#[cfg(unix)]
pub enum UnixAutoStatus {
    Running(X11Target),
    LaunchdReady(String),
    Unavailable(String),
}

/// 只读探测 Unix/macOS 本机 X Server 状态（绝不主动连接 launchd socket 触发弹窗拉起 XQuartz）。
#[cfg(unix)]
pub async fn probe_unix_status_readonly() -> UnixAutoStatus {
    let mut launchd_display: Option<String> = None;
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(disp) = std::env::var("DISPLAY") {
        let trimmed = disp.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if trimmed.starts_with('/') && is_macos_launchd_xquartz_socket(p) && p.exists() {
                launchd_display = Some(trimmed.to_string());
            } else {
                candidates.push(trimmed.to_string());
            }
        }
    }
    candidates.push("/tmp/.X11-unix/X0".to_string());
    candidates.push("127.0.0.1:6000".to_string());

    for raw in candidates {
        let Ok(parsed) = parse_x11_address(&raw) else {
            continue;
        };
        if probe_endpoint(&parsed.endpoint, Duration::from_millis(400))
            .await
            .is_ok()
        {
            let real_cookie =
                super::protocol::read_system_xauth_cookie(parsed.display_num.as_deref());
            return UnixAutoStatus::Running(X11Target {
                endpoint: parsed.endpoint,
                real_cookie,
                display_label: parsed.display_label,
            });
        }
    }

    if let Some(disp) = launchd_display {
        return UnixAutoStatus::LaunchdReady(disp);
    }

    #[cfg(target_os = "macos")]
    {
        if Path::new("/Applications/Utilities/XQuartz.app").exists() {
            UnixAutoStatus::Unavailable(
                "未检测到运行中的 XQuartz，请先启动 XQuartz 或重新登录系统激活 DISPLAY".into(),
            )
        } else {
            UnixAutoStatus::Unavailable("未检测到 XQuartz，请先安装并启动 XQuartz".into())
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        UnixAutoStatus::Unavailable(
            "未检测到可用的本地 X Server（请检查 DISPLAY 或启动 X11 服务）".into(),
        )
    }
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
        // macOS launchd socket 首次建连会按需冷启动 XQuartz（约 1.5–3s），需给予足够超时避免误判失败
        let timeout = match &parsed.endpoint {
            X11Endpoint::Unix(p) if is_macos_launchd_xquartz_socket(p) => {
                Duration::from_millis(3500)
            }
            _ => Duration::from_millis(600),
        };
        if probe_endpoint(&parsed.endpoint, timeout).await.is_ok() {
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

/// 构造托管 VcXsrv 的优化启动参数：
/// - `+bs`：启用 Backing Store，本地缓存遮挡窗口像素，减少远端 Expose 重绘往返；
/// - `-dpi auto`：自适应 Windows 原生 DPI，保证高分屏清晰渲染；
/// - `-notrayicon`：隐藏冗余系统托盘图标，实现 IDE 内无感集成；
/// - `-nolisten inet6` / `-nolisten hyperv`：仅监听 IPv4 回环，消除无效监听开销与报错；
/// - `-noreset`：最后一个窗口关闭时保持热态，后续弹窗毫秒级响应；
/// - `-auth <xauth_path>`：强制 Cookie 鉴权，严禁 `-ac`。
pub fn build_vcxsrv_args(display_num: u16, xauth_path: &Path) -> Vec<std::ffi::OsString> {
    vec![
        format!(":{display_num}").into(),
        "-multiwindow".into(),
        "-clipboard".into(),
        "-wgl".into(),
        "+bs".into(),
        "-dpi".into(),
        "auto".into(),
        "-notrayicon".into(),
        "-nolisten".into(),
        "inet6".into(),
        "-nolisten".into(),
        "hyperv".into(),
        "-noreset".into(),
        "-silent-dup-error".into(),
        "-auth".into(),
        xauth_path.as_os_str().to_os_string(),
    ]
}

#[cfg(windows)]
pub const SILENT_COMSPEC_ENV: &str = "GLANCE_X11_SILENT_COMSPEC";
#[cfg(windows)]
pub const REAL_COMSPEC_ENV: &str = "GLANCE_X11_REAL_COMSPEC";

/// 从 Windows 原始命令行（`GetCommandLineW`）中剥离前导可执行文件路径，提取以 `/c` 开头的参数尾部。
/// 兼容 UCRT `_popen` 在 `COMSPEC` 路径含空格时不加引号（如 `D:\Program Files\Glance IDE\glance-ide.exe /c ...`）
/// 以及 8.3 短路径名（如 `ADMINI~1`）场景。
pub fn extract_silent_cmd_tail<'a>(raw_cmdline: &'a str, exe_hint: Option<&str>) -> Option<&'a str> {
    let trimmed = raw_cmdline.trim_start();
    if let Some(after_open) = trimmed.strip_prefix('"') {
        if let Some(close_idx) = after_open.find('"') {
            let tail = after_open[close_idx + 1..].trim_start();
            if is_cmd_c_tail(tail) {
                return Some(tail);
            }
        }
    }

    if let Some(exe) = exe_hint.map(str::trim).filter(|s| !s.is_empty()) {
        if trimmed.len() >= exe.len() && trimmed.is_char_boundary(exe.len()) {
            let (prefix, rest) = trimmed.split_at(exe.len());
            if prefix.eq_ignore_ascii_case(exe) {
                let tail = rest.trim_start();
                if is_cmd_c_tail(tail) {
                    return Some(tail);
                }
            }
        }
    }

    let bytes = trimmed.as_bytes();
    for i in 0..bytes.len().saturating_sub(3) {
        if bytes[i].is_ascii_whitespace()
            && bytes[i + 1] == b'/'
            && (bytes[i + 2] == b'c' || bytes[i + 2] == b'C')
            && bytes[i + 3].is_ascii_whitespace()
        {
            return Some(&trimmed[i + 1..]);
        }
    }
    None
}

fn is_cmd_c_tail(tail: &str) -> bool {
    let bytes = tail.as_bytes();
    bytes.len() >= 3
        && bytes[0] == b'/'
        && (bytes[1] == b'c' || bytes[1] == b'C')
        && bytes[2].is_ascii_whitespace()
}

/// 检查 PE 可执行文件是否为 `IMAGE_SUBSYSTEM_WINDOWS_GUI`（2），确保作为 `COMSPEC` 代理启动时不分配控制台窗口。
pub fn is_windows_gui_pe_bytes(bytes: &[u8]) -> bool {
    const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
    if bytes.len() < 0x40 || &bytes[0..2] != b"MZ" {
        return false;
    }
    let pe_off = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let sig_end = match pe_off.checked_add(4) {
        Some(v) => v,
        None => return false,
    };
    if bytes.get(pe_off..sig_end) != Some(b"PE\0\0") {
        return false;
    }
    let subsys_off = match pe_off.checked_add(24 + 68) {
        Some(v) => v,
        None => return false,
    };
    let Some(slice) = bytes.get(subsys_off..subsys_off + 2) else {
        return false;
    };
    u16::from_le_bytes([slice[0], slice[1]]) == IMAGE_SUBSYSTEM_WINDOWS_GUI
}

#[cfg(windows)]
fn is_windows_gui_exe(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut header = vec![0u8; 4096];
    let Ok(n) = file.read(&mut header) else {
        return false;
    };
    is_windows_gui_pe_bytes(&header[..n])
}

#[cfg(windows)]
fn default_system_cmd_path() -> std::ffi::OsString {
    std::env::var_os("SystemRoot")
        .map(|root| PathBuf::from(root).join("System32").join("cmd.exe").into_os_string())
        .unwrap_or_else(|| std::ffi::OsString::from(r"C:\Windows\System32\cmd.exe"))
}

#[cfg(windows)]
fn resolve_silent_comspec_proxy() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    if exe.is_file() && is_windows_gui_exe(&exe) {
        Some(exe)
    } else {
        None
    }
}

#[cfg(windows)]
mod win32_console {
    const ATTACH_PARENT_PROCESS: u32 = u32::MAX;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCommandLineW() -> *const u16;
        fn AttachConsole(dw_process_id: u32) -> i32;
    }

    pub(super) fn raw_command_line() -> Option<String> {
        let ptr = unsafe { GetCommandLineW() };
        if ptr.is_null() {
            return None;
        }
        let mut len = 0usize;
        unsafe {
            while *ptr.add(len) != 0 && len < 32_768 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(ptr, len);
            Some(String::from_utf16_lossy(slice))
        }
    }

    pub(super) fn attach_parent_console() {
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

/// 若当前进程由托管 VcXsrv 经 `COMSPEC` 拉起（用于静默执行 `xkbcomp`），则以 `CREATE_NO_WINDOW`
/// 转发给真实 `cmd.exe` 并返回子进程退出码；普通启动直接返回 `None`。
#[cfg(windows)]
pub fn maybe_run_silent_comspec_proxy() -> Option<i32> {
    use std::os::windows::process::CommandExt;

    if std::env::var_os(SILENT_COMSPEC_ENV).is_none() {
        return None;
    }

    let raw = win32_console::raw_command_line()?;
    let exe_hint = std::env::current_exe()
        .ok()
        .map(|p| p.to_string_lossy().into_owned());
    let Some(tail) = extract_silent_cmd_tail(&raw, exe_hint.as_deref()) else {
        return Some(1);
    };

    let real_cmd = std::env::var_os(REAL_COMSPEC_ENV)
        .filter(|v| !v.is_empty())
        .unwrap_or_else(default_system_cmd_path);

    let status = std::process::Command::new(&real_cmd)
        .raw_arg(tail)
        .env("COMSPEC", &real_cmd)
        .env_remove(SILENT_COMSPEC_ENV)
        .env_remove(REAL_COMSPEC_ENV)
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .status();

    match status {
        Ok(s) => Some(s.code().unwrap_or(0)),
        Err(_) => Some(1),
    }
}

/// Debug 构建在 Windows GUI 子系统下运行时附加父控制台，保留 `npm run tauri dev` 终端日志输出。
#[cfg(windows)]
pub fn attach_parent_console_for_debug() {
    win32_console::attach_parent_console();
}

#[cfg(windows)]
pub async fn spawn_managed_vcxsrv(
    exe_path: &Path,
    temp_dir: &Path,
    real_cookie: [u8; 16],
    should_cancel: impl Fn() -> bool,
) -> Result<ManagedXServer, String> {
    let (port, display_num) = find_free_display_port()?;
    let display_str = display_num.to_string();
    let xauth_path = temp_dir.join(format!("glance-xauth-{}-{display_num}", std::process::id()));
    protocol::write_local_xauth_file(&xauth_path, &display_str, &real_cookie)?;

    let mut cmd = tokio::process::Command::new(exe_path);
    if let Some(dir) = exe_path.parent() {
        cmd.current_dir(dir);
    }
    if let Some(proxy_exe) = resolve_silent_comspec_proxy() {
        let real_comspec = std::env::var_os("COMSPEC")
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_system_cmd_path);
        cmd.env("COMSPEC", proxy_exe)
            .env(SILENT_COMSPEC_ENV, "1")
            .env(REAL_COMSPEC_ENV, real_comspec);
    }
    cmd.args(build_vcxsrv_args(display_num, &xauth_path))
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

    // 高频短步长轮询（25ms），就绪即刻返回且可在配置变更/退出时毫秒级中止
    for _ in 0..200 {
        if should_cancel() {
            server.stop();
            return Err("X11 配置已变更，已取消启动托管 VcXsrv".into());
        }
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

        if probe_endpoint(&endpoint, Duration::from_millis(50))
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
        tokio::time::sleep(Duration::from_millis(25)).await;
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

    #[test]
    fn build_vcxsrv_args_includes_perf_and_security_flags() {
        let auth_path = Path::new("/tmp/test-xauth");
        let args: Vec<String> = build_vcxsrv_args(12, auth_path)
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(args[0], ":12");
        assert!(args.contains(&"-multiwindow".to_string()));
        assert!(args.contains(&"+bs".to_string()));
        assert!(args.contains(&"-notrayicon".to_string()));
        assert!(args.contains(&"-noreset".to_string()));
        assert!(args.windows(2).any(|w| w == ["-dpi", "auto"]));
        assert!(args.windows(2).any(|w| w == ["-nolisten", "inet6"]));
        assert!(args.windows(2).any(|w| w == ["-nolisten", "hyperv"]));
        assert!(args.windows(2).any(|w| w == ["-auth", "/tmp/test-xauth"]));
        assert!(!args.contains(&"-ac".to_string()), "绝不允许传入 -ac");
    }

    #[test]
    fn resolve_tcp_fast_addrs_prefers_ipv4_for_localhost_and_skips_dns_for_ip() {
        let lo = resolve_tcp_fast_addrs("localhost", 6000).unwrap();
        assert_eq!(lo.len(), 2);
        assert_eq!(lo[0], SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 6000));
        assert_eq!(lo[1], SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 6000));

        let ip4 = resolve_tcp_fast_addrs("127.0.0.1", 6010).unwrap();
        assert_eq!(ip4, vec![SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 6010)]);

        let ip6 = resolve_tcp_fast_addrs("::1", 6000).unwrap();
        assert_eq!(ip6, vec![SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 6000)]);

        assert!(resolve_tcp_fast_addrs("xserver.internal", 6000).is_none());
    }

    #[test]
    fn is_macos_launchd_xquartz_socket_detects_launchd_paths() {
        assert!(is_macos_launchd_xquartz_socket(Path::new(
            "/private/tmp/com.apple.launchd.abc123/org.xquartz:0"
        )));
        assert!(!is_macos_launchd_xquartz_socket(Path::new("/tmp/.X11-unix/X0")));
    }

    #[test]
    fn extract_silent_cmd_tail_handles_quoted_spaced_and_short_paths() {
        // UCRT _popen 在 COMSPEC 含空格且不加引号时的真实格式
        let raw_spaced = r#"D:\Program Files\Glance IDE\glance-ide.exe /c ""e:\xkbcomp" -w 1 "a.xkm"""#;
        assert_eq!(
            extract_silent_cmd_tail(raw_spaced, Some(r"D:\Program Files\Glance IDE\glance-ide.exe")),
            Some(r#"/c ""e:\xkbcomp" -w 1 "a.xkm"""#)
        );

        // 带引号的 argv0
        let raw_quoted = r#""D:\Program Files\Glance IDE\glance-ide.exe" /C ""xkbcomp" -xkm""#;
        assert_eq!(
            extract_silent_cmd_tail(raw_quoted, None),
            Some(r#"/C ""xkbcomp" -xkm""#)
        );

        // 8.3 短路径名（与 current_exe 不完全一致时的兜底扫描）
        let raw_short = r#"C:\Users\ADMINI~1\Glance IDE\glance-ide.exe /c ""xkbcomp" -w 1""#;
        assert_eq!(
            extract_silent_cmd_tail(raw_short, Some(r"C:\Users\Administrator\Glance IDE\glance-ide.exe")),
            Some(r#"/c ""xkbcomp" -w 1""#)
        );

        // 非 /c 命令应被拒绝
        assert!(extract_silent_cmd_tail(r#"D:\Glance\glance-ide.exe --version"#, None).is_none());
    }

    #[test]
    fn is_windows_gui_pe_bytes_distinguishes_gui_and_console() {
        let mut pe = vec![0u8; 256];
        pe[0..2].copy_from_slice(b"MZ");
        pe[0x3c..0x40].copy_from_slice(&0x80u32.to_le_bytes());
        pe[0x80..0x84].copy_from_slice(b"PE\0\0");
        // GUI subsystem = 2
        pe[0x80 + 24 + 68..0x80 + 24 + 70].copy_from_slice(&2u16.to_le_bytes());
        assert!(is_windows_gui_pe_bytes(&pe));

        // CUI/Console subsystem = 3
        pe[0x80 + 24 + 68..0x80 + 24 + 70].copy_from_slice(&3u16.to_le_bytes());
        assert!(!is_windows_gui_pe_bytes(&pe));
    }
}
