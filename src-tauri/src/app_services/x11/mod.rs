//! SSH X11 图形转发领域服务：
//! - 维护全局开关、自定义本地 X Server 地址与会话级 Cookie 路由注册表
//! - 按需拉起/回收 Windows 托管 VcXsrv 或探测 macOS XQuartz / 外部 X Server
//! - 在 russh `server_channel_open_x11` 回调中完成首包 Cookie 校验替换与双向流桥接

pub mod protocol;
pub mod server;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use self::server::{X11Endpoint, X11Target};

const X11_COPY_BUF_SIZE: usize = 64 * 1024;

static COOKIE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone)]
pub struct X11Config {
    pub enabled: bool,
    pub display_address: String,
}

impl Default for X11Config {
    fn default() -> Self {
        Self {
            enabled: true,
            display_address: String::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct X11StatusDto {
    pub enabled: bool,
    pub running: bool,
    pub mode: String,
    pub resolved_display: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct X11SessionRoute {
    pub spoofed_cookie: [u8; 16],
    pub target: X11Target,
}

/// 活跃 SSH 会话的 X11 转发路由表（供 `russh` 后台连接处理回调无阻塞查询）。
pub struct X11ForwardRegistry {
    enabled: AtomicBool,
    routes: StdMutex<HashMap<Uuid, X11SessionRoute>>,
}

impl Default for X11ForwardRegistry {
    fn default() -> Self {
        Self::new(true)
    }
}

impl X11ForwardRegistry {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            routes: StdMutex::new(HashMap::new()),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            self.clear_all();
        }
    }

    /// 为指定会话注册或刷新 X11 路由；同一会话复用其 `spoofed_cookie`，避免同会话多终端互相作废。
    pub fn register_or_update(&self, session_id: Uuid, target: X11Target) -> [u8; 16] {
        let mut guard = self.routes.lock().unwrap();
        if let Some(existing) = guard.get_mut(&session_id) {
            existing.target = target;
            return existing.spoofed_cookie;
        }
        let spoofed_cookie = generate_random_cookie();
        guard.insert(
            session_id,
            X11SessionRoute {
                spoofed_cookie,
                target,
            },
        );
        spoofed_cookie
    }

    pub fn lookup(&self, session_id: &Uuid) -> Option<X11SessionRoute> {
        if !self.is_enabled() {
            return None;
        }
        self.routes.lock().unwrap().get(session_id).cloned()
    }

    pub fn unregister(&self, session_id: &Uuid) {
        self.routes.lock().unwrap().remove(session_id);
    }

    pub fn clear_all(&self) {
        self.routes.lock().unwrap().clear();
    }
}

/// 生成 16 字节强随机 X11 Cookie（双 UUIDv4 + 进程熵 + 原子计数 + 时间戳经 SHA-256 派生）。
pub fn generate_random_cookie() -> [u8; 16] {
    let mut hasher = Sha256::new();
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(COOKIE_COUNTER.fetch_add(1, Ordering::Relaxed).to_le_bytes());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(nanos.to_le_bytes());
    let digest = hasher.finalize();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest[..16]);
    out
}

pub fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

pub struct X11Manager {
    config: StdMutex<X11Config>,
    registry: Arc<X11ForwardRegistry>,
    #[cfg(windows)]
    managed: StdMutex<Option<server::ManagedXServer>>,
    start_lock: AsyncMutex<()>,
    generation: AtomicU64,
    resource_dir: StdMutex<Option<PathBuf>>,
    temp_dir: StdMutex<PathBuf>,
}

impl Default for X11Manager {
    fn default() -> Self {
        Self::new()
    }
}

impl X11Manager {
    pub fn new() -> Self {
        let cfg = X11Config::default();
        Self {
            registry: Arc::new(X11ForwardRegistry::new(cfg.enabled)),
            config: StdMutex::new(cfg),
            #[cfg(windows)]
            managed: StdMutex::new(None),
            start_lock: AsyncMutex::new(()),
            generation: AtomicU64::new(0),
            resource_dir: StdMutex::new(None),
            temp_dir: StdMutex::new(std::env::temp_dir().join("glance-ide-x11")),
        }
    }

    pub fn set_paths(&self, resource_dir: Option<PathBuf>, temp_dir: PathBuf) {
        *self.resource_dir.lock().unwrap() = resource_dir;
        *self.temp_dir.lock().unwrap() = temp_dir;
    }

    pub fn registry(&self) -> Arc<X11ForwardRegistry> {
        self.registry.clone()
    }

    pub fn is_enabled(&self) -> bool {
        self.config.lock().unwrap().enabled
    }

    pub fn unregister_session(&self, session_id: &Uuid) {
        self.registry.unregister(session_id);
    }

    pub fn set_config(&self, enabled: bool, display_address: String) {
        let next_addr = display_address.trim().to_string();
        let (addr_changed, enabled_changed) = {
            let mut guard = self.config.lock().unwrap();
            let addr_changed = guard.display_address != next_addr;
            let enabled_changed = guard.enabled != enabled;
            guard.enabled = enabled;
            guard.display_address = next_addr.clone();
            (addr_changed, enabled_changed)
        };

        // 幂等配置下发（例如多窗口启动同步）不重置活跃会话路由或重启托管进程
        if !enabled_changed && !addr_changed {
            return;
        }

        self.registry.set_enabled(enabled);
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.registry.clear_all();

        if !enabled || !next_addr.is_empty() {
            self.stop_managed_server();
        }
    }

    /// 后台非阻塞预热托管 X Server（Windows 自动模式），消除首次打开终端/GUI 窗口的冷启动卡顿。
    pub fn prewarm(self: &Arc<Self>) {
        #[cfg(windows)]
        {
            let should_prewarm = {
                let cfg = self.config.lock().unwrap();
                cfg.enabled && cfg.display_address.is_empty()
            };
            if !should_prewarm {
                return;
            }
            {
                let mut managed_guard = self.managed.lock().unwrap();
                if let Some(srv) = managed_guard.as_mut() {
                    if srv.is_running() {
                        return;
                    }
                }
            }
            let resource_dir = self.resource_dir.lock().unwrap().clone();
            if server::find_vcxsrv_binary(resource_dir.as_deref()).is_none() {
                return;
            }
            let mgr = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(err) = mgr.prepare_auto_target().await {
                    log::debug!("后台预热托管 VcXsrv 跳过或失败: {err}");
                }
            });
        }
    }

    fn stop_managed_server(&self) {
        #[cfg(windows)]
        {
            let taken = self.managed.lock().unwrap().take();
            if let Some(mut srv) = taken {
                srv.stop();
            }
        }
    }

    /// 为指定 SSH 会话准备本地 X Server 目标并返回 32 位小写十六进制 `spoofed_cookie`。
    pub async fn prepare_for_session(&self, session_id: Uuid) -> Result<String, String> {
        let cfg = self.config.lock().unwrap().clone();
        if !cfg.enabled {
            return Err("X11 图形转发已关闭".into());
        }

        let target = if !cfg.display_address.is_empty() {
            let parsed = server::parse_x11_address(&cfg.display_address)?;
            server::probe_endpoint(&parsed.endpoint, Duration::from_secs(2)).await?;
            let real_cookie =
                protocol::read_system_xauth_cookie(parsed.display_num.as_deref());
            X11Target {
                endpoint: parsed.endpoint,
                real_cookie,
                display_label: parsed.display_label,
            }
        } else {
            self.prepare_auto_target().await?
        };

        if !self.is_enabled() {
            return Err("X11 图形转发已关闭".into());
        }

        let spoofed = self.registry.register_or_update(session_id, target);
        Ok(encode_hex_lower(&spoofed))
    }

    async fn prepare_auto_target(&self) -> Result<X11Target, String> {
        #[cfg(windows)]
        {
            // 快速路径：若托管 VcXsrv 已在运行，直接复用而无需争抢异步启动锁
            let auto_enabled = {
                let cfg = self.config.lock().unwrap();
                if !cfg.enabled {
                    return Err("X11 图形转发已关闭".into());
                }
                cfg.display_address.is_empty()
            };
            if auto_enabled {
                let mut managed_guard = self.managed.lock().unwrap();
                if let Some(srv) = managed_guard.as_mut() {
                    if srv.is_running() {
                        return Ok(srv.target());
                    }
                }
            }

            let _start_guard = self.start_lock.lock().await;
            let cfg = self.config.lock().unwrap().clone();
            if !cfg.enabled {
                return Err("X11 图形转发已关闭".into());
            }
            if !cfg.display_address.is_empty() {
                let parsed = server::parse_x11_address(&cfg.display_address)?;
                server::probe_endpoint(&parsed.endpoint, Duration::from_secs(2)).await?;
                let real_cookie =
                    protocol::read_system_xauth_cookie(parsed.display_num.as_deref());
                return Ok(X11Target {
                    endpoint: parsed.endpoint,
                    real_cookie,
                    display_label: parsed.display_label,
                });
            }

            {
                let mut managed_guard = self.managed.lock().unwrap();
                if let Some(srv) = managed_guard.as_mut() {
                    if srv.is_running() {
                        return Ok(srv.target());
                    }
                    srv.stop();
                    *managed_guard = None;
                }
            }

            let gen_before = self.generation.load(Ordering::Acquire);
            let resource_dir = self.resource_dir.lock().unwrap().clone();
            let temp_dir = self.temp_dir.lock().unwrap().clone();

            if let Some((exe_path, _origin)) = server::find_vcxsrv_binary(resource_dir.as_deref())
            {
                let real_cookie = generate_random_cookie();
                let mut srv =
                    server::spawn_managed_vcxsrv(&exe_path, &temp_dir, real_cookie, || {
                        self.generation.load(Ordering::Acquire) != gen_before || !self.is_enabled()
                    })
                    .await?;

                let still_valid = self.generation.load(Ordering::Acquire) == gen_before
                    && self.is_enabled()
                    && self.config.lock().unwrap().display_address.is_empty();
                if !still_valid {
                    srv.stop();
                    return Err("X11 配置已变更，已取消启动托管 VcXsrv".into());
                }

                let target = srv.target();
                *self.managed.lock().unwrap() = Some(srv);
                return Ok(target);
            }

            let fallback = X11Endpoint::Tcp {
                host: "127.0.0.1".to_string(),
                port: 6000,
            };
            if server::probe_endpoint(&fallback, Duration::from_millis(500))
                .await
                .is_ok()
            {
                let real_cookie = protocol::read_system_xauth_cookie(Some("0"));
                return Ok(X11Target {
                    endpoint: fallback,
                    real_cookie,
                    display_label: "127.0.0.1:6000".to_string(),
                });
            }

            Err("未找到可用的本地 X Server，可在设置中检查 X11 状态".into())
        }

        #[cfg(unix)]
        {
            let _ = &self.start_lock;
            server::probe_unix_auto_target().await
        }

        #[cfg(not(any(windows, unix)))]
        {
            Err("当前平台暂不支持自动探测本地 X Server".into())
        }
    }

    /// 只读探测当前 X11 状态（绝不在设置页查看/检测时主动拉起子进程）。
    pub async fn get_status(&self) -> X11StatusDto {
        let cfg = self.config.lock().unwrap().clone();
        if !cfg.enabled {
            return X11StatusDto {
                enabled: false,
                running: false,
                mode: "disabled".to_string(),
                resolved_display: None,
                message: "X11 图形转发已关闭".to_string(),
            };
        }

        if !cfg.display_address.is_empty() {
            let parsed = match server::parse_x11_address(&cfg.display_address) {
                Ok(p) => p,
                Err(e) => {
                    return X11StatusDto {
                        enabled: true,
                        running: false,
                        mode: "unavailable".to_string(),
                        resolved_display: Some(cfg.display_address),
                        message: e,
                    };
                }
            };
            return match server::probe_endpoint(&parsed.endpoint, Duration::from_secs(1)).await {
                Ok(()) => X11StatusDto {
                    enabled: true,
                    running: true,
                    mode: "external".to_string(),
                    resolved_display: Some(parsed.display_label),
                    message: "已连接到自定义 X Server".to_string(),
                },
                Err(e) => X11StatusDto {
                    enabled: true,
                    running: false,
                    mode: "unavailable".to_string(),
                    resolved_display: Some(parsed.display_label),
                    message: format!("无法连接到自定义 X Server：{e}"),
                },
            };
        }

        #[cfg(windows)]
        {
            {
                let mut managed_guard = self.managed.lock().unwrap();
                if let Some(srv) = managed_guard.as_mut() {
                    if srv.is_running() {
                        return X11StatusDto {
                            enabled: true,
                            running: true,
                            mode: "managed_vcxsrv".to_string(),
                            resolved_display: Some(srv.display_label()),
                            message: "内置托管 VcXsrv 运行中".to_string(),
                        };
                    }
                    srv.stop();
                    *managed_guard = None;
                }
            }

            let resource_dir = self.resource_dir.lock().unwrap().clone();
            if let Some((_exe, origin)) = server::find_vcxsrv_binary(resource_dir.as_deref()) {
                let msg = match origin {
                    server::VcXsrvOrigin::Bundled => {
                        "内置 VcXsrv 已就绪（后台预热或连接时自动启动）"
                    }
                    server::VcXsrvOrigin::System => {
                        "已检测到本机 VcXsrv（后台预热或连接时自动启动）"
                    }
                };
                return X11StatusDto {
                    enabled: true,
                    running: false,
                    mode: "managed_vcxsrv".to_string(),
                    resolved_display: None,
                    message: msg.to_string(),
                };
            }

            let fallback = X11Endpoint::Tcp {
                host: "127.0.0.1".to_string(),
                port: 6000,
            };
            if server::probe_endpoint(&fallback, Duration::from_millis(500))
                .await
                .is_ok()
            {
                return X11StatusDto {
                    enabled: true,
                    running: true,
                    mode: "external".to_string(),
                    resolved_display: Some("127.0.0.1:6000".to_string()),
                    message: "已检测到本机外部 X Server".to_string(),
                };
            }

            X11StatusDto {
                enabled: true,
                running: false,
                mode: "unavailable".to_string(),
                resolved_display: None,
                message: "未检测到内置或本机 VcXsrv，也未发现 127.0.0.1:6000 监听".to_string(),
            }
        }

        #[cfg(unix)]
        {
            match server::probe_unix_status_readonly().await {
                server::UnixAutoStatus::Running(target) => X11StatusDto {
                    enabled: true,
                    running: true,
                    mode: "external".to_string(),
                    resolved_display: Some(target.display_label),
                    message: "已检测到运行中的本机 X Server / XQuartz".to_string(),
                },
                server::UnixAutoStatus::LaunchdReady(disp) => X11StatusDto {
                    enabled: true,
                    running: false,
                    mode: "external".to_string(),
                    resolved_display: Some(disp),
                    message: "XQuartz 已就绪（连接时由系统按需启动）".to_string(),
                },
                server::UnixAutoStatus::Unavailable(e) => X11StatusDto {
                    enabled: true,
                    running: false,
                    mode: "unavailable".to_string(),
                    resolved_display: None,
                    message: e,
                },
            }
        }

        #[cfg(not(any(windows, unix)))]
        {
            X11StatusDto {
                enabled: true,
                running: false,
                mode: "unavailable".to_string(),
                resolved_display: None,
                message: "当前平台暂不支持 X11 转发".to_string(),
            }
        }
    }

    pub fn shutdown(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.registry.clear_all();
        self.stop_managed_server();
    }
}

/// 校验远端 X11 Connection Setup Cookie、重写为本地真实 Cookie 后双向透传流量（64 KiB 大缓冲）。
pub async fn bridge_x11_streams<S>(mut remote: S, route: X11SessionRoute) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let rewritten = protocol::read_and_rewrite_x11_setup(
        &mut remote,
        &route.spoofed_cookie,
        route.target.real_cookie.as_ref(),
    )
    .await?;

    match &route.target.endpoint {
        X11Endpoint::Tcp { host, port } => {
            let mut local = server::connect_tcp_fast(host, *port, Duration::from_secs(5))
                .await
                .map_err(|e| format!("连接本地 X Server 失败: {e}"))?;
            local
                .write_all(&rewritten)
                .await
                .map_err(|e| format!("写入本地 X11 握手包失败: {e}"))?;
            local
                .flush()
                .await
                .map_err(|e| format!("刷新本地 X11 握手包失败: {e}"))?;
            tokio::io::copy_bidirectional_with_sizes(
                &mut remote,
                &mut local,
                X11_COPY_BUF_SIZE,
                X11_COPY_BUF_SIZE,
            )
            .await
            .map_err(|e| format!("X11 双向转发结束异常: {e}"))?;
            Ok(())
        }
        X11Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let mut local = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::UnixStream::connect(path),
                )
                .await
                .map_err(|_| format!("连接本地 Unix Socket ({}) 超时", path.display()))?
                .map_err(|e| format!("连接本地 Unix Socket ({}) 失败: {e}", path.display()))?;
                local
                    .write_all(&rewritten)
                    .await
                    .map_err(|e| format!("写入本地 X11 握手包失败: {e}"))?;
                local
                    .flush()
                    .await
                    .map_err(|e| format!("刷新本地 X11 握手包失败: {e}"))?;
                tokio::io::copy_bidirectional_with_sizes(
                    &mut remote,
                    &mut local,
                    X11_COPY_BUF_SIZE,
                    X11_COPY_BUF_SIZE,
                )
                .await
                .map_err(|e| format!("X11 双向转发结束异常: {e}"))?;
                Ok(())
            }
            #[cfg(not(unix))]
            {
                Err(format!(
                    "当前系统不支持连接到 Unix Domain Socket: {}",
                    path.display()
                ))
            }
        }
    }
}

/// 直接从 `russh::ChannelReadHalf` 读取完整的首个 X11 Connection Setup 包并校验/重写 Cookie，
/// 完整保留同包内的尾部流水线字节，绝不丢字节、绝不在校验前触碰本地 X Server。
async fn read_x11_setup_from_channel(
    rx: &mut russh::ChannelReadHalf,
    expected_spoofed_cookie: &[u8; 16],
    real_cookie: Option<&[u8; 16]>,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(128);
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut total_len: Option<usize> = None;
        loop {
            match rx.wait().await {
                Some(russh::ChannelMsg::Data { data }) => {
                    buf.extend_from_slice(&data);
                    if total_len.is_none() && buf.len() >= 12 {
                        total_len = Some(protocol::parse_setup_total_len(&buf[..12])?);
                    }
                    if let Some(need) = total_len {
                        if buf.len() >= need {
                            return protocol::rewrite_x11_setup(
                                &buf,
                                expected_spoofed_cookie,
                                real_cookie,
                            );
                        }
                        if buf.len() > protocol::MAX_SETUP_LEN + X11_COPY_BUF_SIZE {
                            return Err("X11 握手首包余量过大".into());
                        }
                    } else if buf.len() > protocol::MAX_SETUP_LEN {
                        return Err("X11 握手报文过长".into());
                    }
                }
                Some(russh::ChannelMsg::Eof) | Some(russh::ChannelMsg::Close) | None => {
                    return Err("X11 握手连接提前关闭".into());
                }
                Some(_) => {}
            }
        }
    })
    .await
    .map_err(|_| "读取 X11 握手超时 (5s)".to_string())?
}

async fn pump_channel_and_local<R, W>(
    mut rx: russh::ChannelReadHalf,
    tx: russh::ChannelWriteHalf<russh::client::Msg>,
    mut local_read: R,
    mut local_write: W,
) -> Result<(), String>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let remote_to_local = async {
        loop {
            match rx.wait().await {
                Some(russh::ChannelMsg::Data { data }) => {
                    local_write
                        .write_all(&data)
                        .await
                        .map_err(|e| format!("写入本地 X Server 失败: {e}"))?;
                }
                Some(russh::ChannelMsg::Eof) | Some(russh::ChannelMsg::Close) | None => {
                    let _ = local_write.shutdown().await;
                    return Ok(());
                }
                Some(_) => {}
            }
        }
    };

    let local_to_remote = async {
        let mut buf = vec![0u8; X11_COPY_BUF_SIZE];
        loop {
            let n = local_read
                .read(&mut buf)
                .await
                .map_err(|e| format!("读取本地 X Server 失败: {e}"))?;
            if n == 0 {
                let _ = tx.eof().await;
                return Ok(());
            }
            tx.data_bytes(buf[..n].to_vec())
                .await
                .map_err(|e| format!("回传 X11 通道数据失败: {e}"))?;
        }
    };

    let res = tokio::try_join!(remote_to_local, local_to_remote).map(|_| ());
    let _ = tx.close().await;
    res
}

/// 高速双向桥接 `russh` X11 通道与本地 X Server：
/// - 直接操作 `Channel::split()`，绕过 `ChannelStream` 的 8 KiB 分片拷贝与逐包 `Box::pin` 堆分配；
/// - 远端 `CHANNEL_DATA` 整块零切片直写本地套接字，本地读采用 64 KiB 复用缓冲满包回传。
pub async fn bridge_x11_channel(
    channel: russh::Channel<russh::client::Msg>,
    route: X11SessionRoute,
) -> Result<(), String> {
    let (mut rx, tx) = channel.split();
    let rewritten = read_x11_setup_from_channel(
        &mut rx,
        &route.spoofed_cookie,
        route.target.real_cookie.as_ref(),
    )
    .await?;

    match &route.target.endpoint {
        X11Endpoint::Tcp { host, port } => {
            let mut local = server::connect_tcp_fast(host, *port, Duration::from_secs(5))
                .await
                .map_err(|e| format!("连接本地 X Server 失败: {e}"))?;
            local
                .write_all(&rewritten)
                .await
                .map_err(|e| format!("写入本地 X11 握手包失败: {e}"))?;
            local
                .flush()
                .await
                .map_err(|e| format!("刷新本地 X11 握手包失败: {e}"))?;
            let (local_read, local_write) = local.into_split();
            pump_channel_and_local(rx, tx, local_read, local_write).await
        }
        X11Endpoint::Unix(path) => {
            #[cfg(unix)]
            {
                let mut local = tokio::time::timeout(
                    Duration::from_secs(5),
                    tokio::net::UnixStream::connect(path),
                )
                .await
                .map_err(|_| format!("连接本地 Unix Socket ({}) 超时", path.display()))?
                .map_err(|e| format!("连接本地 Unix Socket ({}) 失败: {e}", path.display()))?;
                local
                    .write_all(&rewritten)
                    .await
                    .map_err(|e| format!("写入本地 X11 握手包失败: {e}"))?;
                local
                    .flush()
                    .await
                    .map_err(|e| format!("刷新本地 X11 握手包失败: {e}"))?;
                let (local_read, local_write) = local.into_split();
                pump_channel_and_local(rx, tx, local_read, local_write).await
            }
            #[cfg(not(unix))]
            {
                let _ = tx.close().await;
                Err(format!(
                    "当前系统不支持连接到 Unix Domain Socket: {}",
                    path.display()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_client_setup(cookie: &[u8; 16], trailing: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.push(b'l');
        pkt.push(0);
        pkt.extend_from_slice(&11u16.to_le_bytes());
        pkt.extend_from_slice(&0u16.to_le_bytes());
        pkt.extend_from_slice(&(protocol::MIT_MAGIC_COOKIE_1.len() as u16).to_le_bytes());
        pkt.extend_from_slice(&(cookie.len() as u16).to_le_bytes());
        pkt.extend_from_slice(&[0, 0]);
        pkt.extend_from_slice(protocol::MIT_MAGIC_COOKIE_1);
        pkt.resize(pkt.len() + protocol::pad4(protocol::MIT_MAGIC_COOKIE_1.len()), 0);
        pkt.extend_from_slice(cookie);
        pkt.extend_from_slice(trailing);
        pkt
    }

    #[test]
    fn spoofed_cookie_hex_and_registry_lifecycle() {
        let c1 = generate_random_cookie();
        let c2 = generate_random_cookie();
        assert_ne!(c1, c2);
        let hex = encode_hex_lower(&c1);
        assert_eq!(hex.len(), 32);
        assert!(hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));

        let reg = X11ForwardRegistry::new(true);
        let sid = Uuid::new_v4();
        let target = X11Target {
            endpoint: X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6010,
            },
            real_cookie: Some([0x77u8; 16]),
            display_label: "127.0.0.1:6010".into(),
        };

        let first = reg.register_or_update(sid, target.clone());
        let second = reg.register_or_update(sid, target);
        assert_eq!(first, second);
        assert!(reg.lookup(&sid).is_some());

        reg.unregister(&sid);
        assert!(reg.lookup(&sid).is_none());

        reg.register_or_update(
            sid,
            X11Target {
                endpoint: X11Endpoint::Tcp {
                    host: "127.0.0.1".into(),
                    port: 6010,
                },
                real_cookie: None,
                display_label: "127.0.0.1:6010".into(),
            },
        );
        reg.set_enabled(false);
        assert!(reg.lookup(&sid).is_none());
    }

    #[tokio::test]
    async fn bridge_x11_streams_rewrites_cookie_and_forwards_bidirectional() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let spoofed = [0x11u8; 16];
        let real = [0x99u8; 16];
        let trailing = b"PING_BODY";

        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 48 + trailing.len()];
            sock.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf[32..48], &real);
            assert_eq!(&buf[48..], trailing);
            sock.write_all(b"X11_REPLY_OK").await.unwrap();
            sock.shutdown().await.unwrap();
        });

        let (mut remote_peer, bridge_side) = tokio::io::duplex(1024);
        let route = X11SessionRoute {
            spoofed_cookie: spoofed,
            target: X11Target {
                endpoint: X11Endpoint::Tcp {
                    host: "127.0.0.1".into(),
                    port,
                },
                real_cookie: Some(real),
                display_label: format!("127.0.0.1:{port}"),
            },
        };

        let bridge_task = tokio::spawn(async move { bridge_x11_streams(bridge_side, route).await });

        let pkt = make_client_setup(&spoofed, trailing);
        remote_peer.write_all(&pkt).await.unwrap();
        remote_peer.flush().await.unwrap();

        let mut reply = vec![0u8; 12];
        remote_peer.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"X11_REPLY_OK");
        drop(remote_peer);

        let _ = bridge_task.await.unwrap();
        server_task.await.unwrap();
    }

    #[tokio::test]
    async fn bridge_x11_streams_rejects_bad_cookie_before_touching_local_server() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let (mut remote_peer, bridge_side) = tokio::io::duplex(1024);
        let route = X11SessionRoute {
            spoofed_cookie: [0x11u8; 16],
            target: X11Target {
                endpoint: X11Endpoint::Tcp {
                    host: "127.0.0.1".into(),
                    port,
                },
                real_cookie: Some([0x99u8; 16]),
                display_label: format!("127.0.0.1:{port}"),
            },
        };

        let pkt = make_client_setup(&[0x22u8; 16], b"");
        remote_peer.write_all(&pkt).await.unwrap();
        drop(remote_peer);

        let err = bridge_x11_streams(bridge_side, route).await.unwrap_err();
        assert!(err.contains("Cookie"), "实际错误: {err}");

        let accept_res =
            tokio::time::timeout(Duration::from_millis(80), listener.accept()).await;
        assert!(accept_res.is_err(), "伪造 Cookie 不应触发连接本地 X Server");
    }

    #[test]
    fn set_config_is_idempotent_and_preserves_active_routes() {
        let mgr = X11Manager::new();
        let sid = Uuid::new_v4();
        let target = X11Target {
            endpoint: X11Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port: 6000,
            },
            real_cookie: Some([0x42u8; 16]),
            display_label: "127.0.0.1:6000".into(),
        };

        mgr.set_config(true, "127.0.0.1:6000".into());
        mgr.registry().register_or_update(sid, target);
        assert!(mgr.registry().lookup(&sid).is_some());

        // 多窗口重复同步相同配置不应清空已注册会话路由
        mgr.set_config(true, "  127.0.0.1:6000 ".into());
        assert!(mgr.registry().lookup(&sid).is_some());

        // 真正变更配置时才清空路由
        mgr.set_config(true, "127.0.0.1:6001".into());
        assert!(mgr.registry().lookup(&sid).is_none());
    }

    #[tokio::test]
    async fn bridge_x11_streams_handles_large_bidirectional_payload() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let spoofed = [0x12u8; 16];
        let real = [0x34u8; 16];
        let payload_len = 160 * 1024;
        let client_payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        let server_payload: Vec<u8> = (0..payload_len).map(|i| ((i * 7) % 251) as u8).collect();

        let expected_client = client_payload.clone();
        let reply_server = server_payload.clone();
        let server_task = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut setup_hdr = vec![0u8; 48];
            sock.read_exact(&mut setup_hdr).await.unwrap();
            assert_eq!(&setup_hdr[32..48], &real);

            let (mut s_read, mut s_write) = sock.into_split();
            let write_task = tokio::spawn(async move {
                s_write.write_all(&reply_server).await.unwrap();
                s_write.shutdown().await.unwrap();
            });
            let mut received = vec![0u8; expected_client.len()];
            s_read.read_exact(&mut received).await.unwrap();
            assert_eq!(received, expected_client);
            write_task.await.unwrap();
        });

        let (remote_peer, bridge_side) = tokio::io::duplex(256 * 1024);
        let route = X11SessionRoute {
            spoofed_cookie: spoofed,
            target: X11Target {
                endpoint: X11Endpoint::Tcp {
                    host: "localhost".into(),
                    port,
                },
                real_cookie: Some(real),
                display_label: format!("localhost:{port}"),
            },
        };

        let bridge_task = tokio::spawn(async move { bridge_x11_streams(bridge_side, route).await });

        let pkt = make_client_setup(&spoofed, &client_payload[..1024]);
        let rest = client_payload[1024..].to_vec();
        let (mut peer_read, mut peer_write) = tokio::io::split(remote_peer);
        let send_task = tokio::spawn(async move {
            peer_write.write_all(&pkt).await.unwrap();
            peer_write.write_all(&rest).await.unwrap();
            peer_write.shutdown().await.unwrap();
        });

        let mut got = vec![0u8; server_payload.len()];
        peer_read.read_exact(&mut got).await.unwrap();
        assert_eq!(got, server_payload);

        send_task.await.unwrap();
        bridge_task.await.unwrap().unwrap();
        server_task.await.unwrap();
    }
}
