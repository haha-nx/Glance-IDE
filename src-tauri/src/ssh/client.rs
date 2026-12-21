//! russh 客户端集成。
//!
//! 连接编排（流程）：
//! 1. TCP + SSH 握手；`check_server_key` 中取得服务器 Host Key
//! 2. 计算指纹 → 与 Profile 设备池匹配；未命中 → 拒绝该密钥（握手终止），
//!    返回 UnknownIdentity / IdentityChanged（ConnectOutcome 三态）
//! 3. 命中 → 用户认证（密码 / 私钥）→ 会话建立
//!
//! 该模块不含数据库与 UI 依赖，可独立用于互操作测试。

use std::borrow::Cow;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use russh::client::{self, Handle};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyBase64};
use uuid::Uuid;

use crate::app_services::x11::{bridge_x11_channel, X11ForwardRegistry};
use super::device_pool::{match_fingerprint, TrustedDevice};
use super::host_key_verifier::fingerprint_from_blob;

pub use russh::client::Handle as SshHandle;

/// 连接与握手超时（M2 初始值，后续按实测网络调整）
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, Clone)]
pub struct ObservedServerKey {
    pub algorithm: String,
    /// 已规范化的 SHA256 指纹（SHA256:<unpadded>）
    pub fingerprint: String,
    /// 服务器公钥 wire blob（用于 device_identities.public_key_blob 持久化）
    pub blob: Vec<u8>,
}

type ObservedSlot = Arc<StdMutex<Option<ObservedServerKey>>>;

/// SSH 客户端 Handler：记录观测到的服务器密钥、按设备池决策放行，并处理远端 X11 反向隧道。
pub struct ClientHandler {
    trusted: Arc<HashSet<String>>,
    observed: ObservedSlot,
    x11: Option<(Uuid, Arc<X11ForwardRegistry>)>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let key = server_public_key.public_key();
        let blob = key.public_key_bytes();
        // blob 指纹与 OpenSSH `ssh-keygen -lf` 一致（fingerprint_sha256）
        let Ok(fingerprint) = fingerprint_from_blob(&blob) else {
            return Err(russh::Error::UnknownKey);
        };
        *self.observed.lock().unwrap() = Some(ObservedServerKey {
            algorithm: key.algorithm().to_string(),
            fingerprint: fingerprint.clone(),
            blob,
        });
        Ok(self.trusted.contains(&fingerprint))
    }

    async fn server_channel_open_x11(
        &mut self,
        channel: russh::Channel<client::Msg>,
        originator_address: &str,
        originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        let route = self
            .x11
            .as_ref()
            .and_then(|(sid, reg)| reg.lookup(sid));

        let Some(route) = route else {
            log::debug!(
                "拒绝未启用或未注册的 X11 通道打开请求: {originator_address}:{originator_port}"
            );
            reply
                .reject(russh::ChannelOpenFailure::AdministrativelyProhibited)
                .await;
            return Ok(());
        };

        reply.accept().await;
        tokio::spawn(async move {
            if let Err(err) = bridge_x11_channel(channel, route).await {
                log::debug!("X11 通道桥接结束: {err}");
            }
        });
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub enum AuthKind {
    Password(String),
    PrivateKey { key_path: PathBuf, passphrase: Option<String> },
}

pub struct ConnectParams {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub auth: AuthKind,
    /// 当前 Profile 的已授权设备池（已规范化的指纹）
    pub pool: Vec<TrustedDevice>,
    /// X11 转发会话路由注册表（会话 ID + 注册表）
    pub x11: Option<(Uuid, Arc<X11ForwardRegistry>)>,
}

pub enum ConnectStep {
    Connected {
        handle: Handle<ClientHandler>,
        device_identity_id: Uuid,
        device_name: Option<String>,
    },
    /// 设备池为空时的首次新设备（「A 首次登记」）
    UnknownIdentity { observed: ObservedServerKey },
    /// 设备池非空但指纹未命中：设备轮换未登记或密钥变化（identityChanged）
    IdentityChanged {
        observed: ObservedServerKey,
        expected: Vec<String>,
    },
    AuthFailed { message: String },
    NetworkError { message: String },
}

/// 构造 SSH 传输协商算法优先级：
/// 当 X11 转发开启时优先协商认证后延迟压缩 `zlib@openssh.com`（OpenSSH 默认支持），
/// 显著压缩 X11 原始像素、字形与 GLX 扩展往返流量；服务端若禁用压缩则自动回退 `none`。
pub fn build_client_preferred(enable_compression: bool) -> russh::Preferred {
    let mut preferred = russh::Preferred::DEFAULT;
    if enable_compression {
        preferred.compression = Cow::Borrowed(&[
            russh::compression::ZLIB_LEGACY,
            russh::compression::ZLIB,
            russh::compression::NONE,
        ]);
    }
    preferred
}

/// 完整连接编排：握手 → 指纹判定 → 用户认证。
pub async fn connect_and_auth(params: ConnectParams) -> ConnectStep {
    let observed: ObservedSlot = Arc::new(StdMutex::new(None));
    let trusted: Arc<HashSet<String>> = Arc::new(
        params
            .pool
            .iter()
            .map(|d| d.fingerprint.clone())
            .collect(),
    );
    let pool_empty = params.pool.is_empty();
    let expected: Vec<String> = params.pool.iter().map(|d| d.fingerprint.clone()).collect();
    let enable_compression = params
        .x11
        .as_ref()
        .is_some_and(|(_, reg)| reg.is_enabled());

    let handler = ClientHandler {
        trusted,
        observed: observed.clone(),
        x11: params.x11,
    };
    let config = Arc::new(client::Config {
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        // 禁用 Nagle 避免 SFTP/X11 小包交互卡顿；扩大通道接收窗口与缓冲，并在 X11 开启时优先协商延迟压缩
        nodelay: true,
        window_size: 8 * 1024 * 1024,
        channel_buffer_size: 256,
        preferred: build_client_preferred(enable_compression),
        ..Default::default()
    });

    let connect_fut = client::connect(config, (params.host.as_str(), params.port), handler);
    let mut handle = match tokio::time::timeout(CONNECT_TIMEOUT, connect_fut).await {
        Err(_elapsed) => {
            return ConnectStep::NetworkError {
                message: format!("连接超时（{}秒）：{}", CONNECT_TIMEOUT.as_secs(), params.host),
            }
        }
        Ok(Err(e)) => {
            // 若 Host Key 已被观测到，说明握手进入过身份校验并被我们拒绝 → 身份流程而非网络错误
            if let Some(key) = observed.lock().unwrap().clone() {
                return if pool_empty {
                    ConnectStep::UnknownIdentity { observed: key }
                } else {
                    ConnectStep::IdentityChanged { observed: key, expected }
                };
            }
            let raw = e.to_string();
            let message = if raw.contains("No route to host") || raw.contains("os error 65") {
                format!(
                    "{raw} —— 可能被 macOS 本地网络权限拦截：系统设置 → 隐私与安全性 → 本地网络，允许 Glance IDE 后重试"
                )
            } else {
                raw
            };
            return ConnectStep::NetworkError { message };
        }
        Ok(Ok(h)) => h,
    };

    // 走到这里说明 check_server_key 放行 → 指纹必在池内；取回匹配的设备身份
    let matched = observed
        .lock()
        .unwrap()
        .clone()
        .and_then(|key| match match_fingerprint(&params.pool, &key.fingerprint) {
            super::device_pool::MatchOutcome::InPool { device_identity_id, display_name } => {
                Some((device_identity_id, Some(display_name)))
            }
            super::device_pool::MatchOutcome::NotInPool => None,
        });

    let Some((device_identity_id, device_name)) = matched else {
        let _ = handle
            .disconnect(russh::Disconnect::ByApplication, "identity mismatch", "en")
            .await;
        return ConnectStep::NetworkError {
            message: "内部状态错误：指纹匹配信息缺失".into(),
        };
    };

    match authenticate(&mut handle, &params.username, &params.auth).await {
        Ok(true) => ConnectStep::Connected { handle, device_identity_id, device_name },
        Ok(false) => ConnectStep::AuthFailed {
            message: "认证被服务器拒绝：用户名或凭据不正确".into(),
        },
        Err(e) => ConnectStep::AuthFailed { message: e },
    }
}

async fn authenticate(
    handle: &mut Handle<ClientHandler>,
    username: &str,
    auth: &AuthKind,
) -> Result<bool, String> {
    match auth {
        AuthKind::Password(password) => handle
            .authenticate_password(username, password.clone())
            .await
            .map_err(|e| format!("认证过程出错: {e}"))
            .map(|r| r.success()),
        AuthKind::PrivateKey { key_path, passphrase } => {
            let key = russh::keys::load_secret_key(key_path, passphrase.as_deref())
                .map_err(|e| format!("读取私钥失败: {e}"))?;
            let with_hash = PrivateKeyWithHashAlg::new(Arc::new(key), None);
            handle
                .authenticate_publickey(username, with_hash)
                .await
                .map_err(|e| format!("认证过程出错: {e}"))
                .map(|r| r.success())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_services::x11::protocol::{pad4, MIT_MAGIC_COOKIE_1};
    use crate::app_services::x11::server::{X11Endpoint, X11Target};
    use russh::keys::ssh_key::private::{Ed25519Keypair, KeypairData};
    use russh::keys::PrivateKey;
    use russh::server::{self, Auth, Server as _};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn build_client_preferred_prioritizes_delayed_zlib_when_enabled() {
        let compressed = build_client_preferred(true);
        assert_eq!(compressed.compression[0], russh::compression::ZLIB_LEGACY);
        assert_eq!(compressed.compression[1], russh::compression::ZLIB);
        assert_eq!(compressed.compression[2], russh::compression::NONE);

        let plain = build_client_preferred(false);
        assert_eq!(plain.compression[0], russh::compression::NONE);
    }

    fn build_x11_setup_packet(cookie: &[u8; 16], trailing: &[u8]) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.push(b'l');
        pkt.push(0);
        pkt.extend_from_slice(&11u16.to_le_bytes());
        pkt.extend_from_slice(&0u16.to_le_bytes());
        pkt.extend_from_slice(&(MIT_MAGIC_COOKIE_1.len() as u16).to_le_bytes());
        pkt.extend_from_slice(&(cookie.len() as u16).to_le_bytes());
        pkt.extend_from_slice(&[0, 0]);
        pkt.extend_from_slice(MIT_MAGIC_COOKIE_1);
        pkt.resize(pkt.len() + pad4(MIT_MAGIC_COOKIE_1.len()), 0);
        pkt.extend_from_slice(cookie);
        pkt.extend_from_slice(trailing);
        pkt
    }

    #[derive(Clone)]
    struct TestX11Server {
        handle_tx: Arc<StdMutex<Option<tokio::sync::oneshot::Sender<server::Handle>>>>,
    }

    impl server::Server for TestX11Server {
        type Handler = Self;

        fn new_client(&mut self, _: Option<std::net::SocketAddr>) -> Self::Handler {
            self.clone()
        }
    }

    impl server::Handler for TestX11Server {
        type Error = russh::Error;

        async fn auth_password(
            &mut self,
            user: &str,
            password: &str,
        ) -> Result<Auth, Self::Error> {
            if user == "dev" && password == "secret" {
                Ok(Auth::Accept)
            } else {
                Ok(Auth::Reject {
                    proceed_with_methods: None,
                    partial_success: false,
                })
            }
        }

        async fn auth_succeeded(
            &mut self,
            session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            if let Some(tx) = self.handle_tx.lock().unwrap().take() {
                let _ = tx.send(session.handle());
            }
            Ok(())
        }

        async fn channel_open_session(
            &mut self,
            _channel: russh::Channel<server::Msg>,
            reply: server::ChannelOpenHandle,
            _session: &mut server::Session,
        ) -> Result<(), Self::Error> {
            reply.accept().await;
            Ok(())
        }
    }

    /// 端到端验证：启用 `zlib@openssh.com` 延迟压缩后，真实 `russh` 服务端发起的
    /// `channel_open_x11` 经 `ClientHandler::server_channel_open_x11` + `bridge_x11_channel`
    /// 正确重写 Cookie、完整透传 128 KiB 双向大载荷，并拦截伪造 Cookie。
    #[tokio::test]
    async fn end_to_end_compressed_x11_channel_bridge_and_bad_cookie_rejection() {
        let host_key = PrivateKey::new(
            KeypairData::Ed25519(Ed25519Keypair::from_seed(&[0x42u8; 32])),
            "",
        )
        .unwrap();
        let fingerprint = fingerprint_from_blob(&host_key.public_key().public_key_bytes()).unwrap();

        let ssh_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let ssh_port = ssh_listener.local_addr().unwrap().port();
        drop(ssh_listener);

        let (handle_tx, handle_rx) = tokio::sync::oneshot::channel();
        let mut srv = TestX11Server {
            handle_tx: Arc::new(StdMutex::new(Some(handle_tx))),
        };
        let srv_cfg = Arc::new(server::Config {
            keys: vec![host_key],
            preferred: build_client_preferred(true),
            ..Default::default()
        });
        let srv_task = tokio::spawn(async move {
            let _ = srv.run_on_address(srv_cfg, ("127.0.0.1", ssh_port)).await;
        });

        // 等待测试 SSH 服务端就绪
        for _ in 0..50 {
            if tokio::net::TcpStream::connect(("127.0.0.1", ssh_port))
                .await
                .is_ok()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 启动本地模拟 X Server
        let x11_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let x11_port = x11_listener.local_addr().unwrap().port();
        let real_cookie = [0x88u8; 16];
        let payload_len = 128 * 1024;
        // 模拟高度可压缩的 X11 窗口像素载荷
        let remote_body: Vec<u8> = (0..payload_len).map(|i| ((i / 64) % 251) as u8).collect();
        let local_reply: Vec<u8> = (0..payload_len).map(|i| ((i / 32 + 7) % 251) as u8).collect();

        let expected_body = remote_body.clone();
        let reply_bytes = local_reply.clone();
        let x11_srv_task = tokio::spawn(async move {
            let (mut sock, _) = x11_listener.accept().await.unwrap();
            let mut setup = vec![0u8; 48];
            sock.read_exact(&mut setup).await.unwrap();
            assert_eq!(&setup[32..48], &real_cookie);

            let (mut r, mut w) = sock.into_split();
            let w_task = tokio::spawn(async move {
                w.write_all(&reply_bytes).await.unwrap();
                w.shutdown().await.unwrap();
            });
            let mut got = vec![0u8; expected_body.len()];
            r.read_exact(&mut got).await.unwrap();
            assert_eq!(got, expected_body);
            w_task.await.unwrap();
            x11_listener
        });

        let session_id = Uuid::new_v4();
        let registry = Arc::new(X11ForwardRegistry::new(true));
        let spoofed_cookie = registry.register_or_update(
            session_id,
            X11Target {
                endpoint: X11Endpoint::Tcp {
                    host: "127.0.0.1".into(),
                    port: x11_port,
                },
                real_cookie: Some(real_cookie),
                display_label: format!("127.0.0.1:{x11_port}"),
            },
        );

        let step = connect_and_auth(ConnectParams {
            host: "127.0.0.1".into(),
            port: ssh_port,
            username: "dev".into(),
            auth: AuthKind::Password("secret".into()),
            pool: vec![TrustedDevice {
                device_identity_id: Uuid::new_v4(),
                fingerprint,
                display_name: "x11-test".into(),
            }],
            x11: Some((session_id, registry.clone())),
        })
        .await;

        let ConnectStep::Connected { handle: client_handle, .. } = step else {
            panic!("预期连接并认证成功");
        };

        let server_handle = tokio::time::timeout(Duration::from_secs(3), handle_rx)
            .await
            .unwrap()
            .unwrap();

        // 模拟真实流程：客户端先打开会话通道（同时激活服务端 zlib@openssh.com 延迟压缩），再由服务端反向发起 X11 通道
        let _session_ch = client_handle.channel_open_session().await.unwrap();

        // 1. 合法伪造 Cookie：双向透传 128 KiB 压缩通道流量
        let x11_ch = server_handle
            .channel_open_x11("127.0.0.1", 54321)
            .await
            .unwrap();
        let (mut ch_rx, ch_tx) = x11_ch.split();
        let first_pkt = build_x11_setup_packet(&spoofed_cookie, &remote_body[..2048]);
        let rest_body = remote_body[2048..].to_vec();
        let send_task = tokio::spawn(async move {
            ch_tx.data_bytes(first_pkt).await.unwrap();
            ch_tx.data_bytes(rest_body).await.unwrap();
            ch_tx.eof().await.unwrap();
        });

        let mut received_reply = Vec::with_capacity(local_reply.len());
        while let Some(msg) = ch_rx.wait().await {
            match msg {
                russh::ChannelMsg::Data { data } => received_reply.extend_from_slice(&data),
                russh::ChannelMsg::Eof | russh::ChannelMsg::Close => break,
                _ => {}
            }
        }
        send_task.await.unwrap();
        assert_eq!(received_reply, local_reply);

        let x11_listener = x11_srv_task.await.unwrap();

        // 2. 错误 Cookie：服务端收到关闭/EOF，且本地模拟 X Server 绝不被连接
        let bad_ch = server_handle
            .channel_open_x11("127.0.0.1", 54322)
            .await
            .unwrap();
        let bad_pkt = build_x11_setup_packet(&[0x99u8; 16], b"");
        let _ = bad_ch.data_bytes(bad_pkt).await;
        let _ = bad_ch.eof().await;

        let unexpected =
            tokio::time::timeout(Duration::from_millis(120), x11_listener.accept()).await;
        assert!(unexpected.is_err(), "伪造 Cookie 不应触发本地 X Server 连接");

        let _ = client_handle
            .disconnect(russh::Disconnect::ByApplication, "done", "en")
            .await;
        srv_task.abort();
    }
}
