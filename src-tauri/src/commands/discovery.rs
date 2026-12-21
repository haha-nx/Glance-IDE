//! 局域网发现 Commands（M5）。
//! 薄命令层：参数转发、取消句柄与 Channel 推送；网卡过滤与扫描引擎位于 `app_services::discovery`。

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use tauri::State;

pub use crate::app_services::discovery::{
    is_virtual_or_proxy_ip, is_virtual_or_proxy_name, DefaultRouteInfo, DiscoveryCandidate,
    InterfaceInfo,
};
use crate::app_services::discovery;

/// 枚举本机 IPv4 网卡并推算建议扫描范围（第 1 步：用户确认后才开始）
#[tauri::command]
pub fn discovery_interfaces() -> Vec<InterfaceInfo> {
    discovery::list_interfaces()
}

/// 探测本机真实物理默认出站 IPv4（自动排除 TUN/代理/VPN/虚拟机）
#[tauri::command]
pub fn discovery_default_route() -> DefaultRouteInfo {
    discovery::detect_default_route()
}

#[derive(Default)]
pub struct DiscoveryState {
    scan_cancel: StdMutex<Option<Arc<AtomicBool>>>,
    mdns_cancel: StdMutex<Option<Arc<AtomicBool>>>,
    dedup: Arc<StdMutex<std::collections::HashSet<String>>>,
}

fn dedup_key(c: &DiscoveryCandidate) -> String {
    format!("{}:{}:{}", c.ip, c.port, c.source)
}

fn cancel_previous(slot: &StdMutex<Option<Arc<AtomicBool>>>, new: Arc<AtomicBool>) {
    let mut guard = slot.lock().unwrap();
    if let Some(old) = guard.take() {
        old.store(true, Ordering::Relaxed);
    }
    *guard = Some(new);
}

#[tauri::command]
pub async fn discovery_scan(
    state: State<'_, DiscoveryState>,
    cidr: String,
    ports: Vec<u16>,
    on_result: tauri::ipc::Channel<DiscoveryCandidate>,
) -> Result<usize, String> {
    let cancel = Arc::new(AtomicBool::new(false));
    cancel_previous(&state.scan_cancel, cancel.clone());
    state.dedup.lock().unwrap().clear();

    let dedup = state.dedup.clone();
    discovery::scan_cidr(&cidr, &ports, cancel, move |c| {
        let key = dedup_key(&c);
        let mut seen = dedup.lock().unwrap();
        if seen.insert(key) {
            let _ = on_result.send(c);
        }
    })
    .await
}

#[tauri::command]
pub async fn discovery_cancel(state: State<'_, DiscoveryState>) -> Result<(), String> {
    if let Some(c) = state.scan_cancel.lock().unwrap().as_ref() {
        c.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[tauri::command]
pub async fn discovery_mdns_start(
    state: State<'_, DiscoveryState>,
    on_result: tauri::ipc::Channel<DiscoveryCandidate>,
) -> Result<(), String> {
    let cancel = Arc::new(AtomicBool::new(false));
    cancel_previous(&state.mdns_cancel, cancel.clone());
    let dedup = state.dedup.clone();
    discovery::browse_mdns(cancel, move |c| {
        let key = dedup_key(&c);
        let mut seen = dedup.lock().unwrap();
        if seen.insert(key) {
            let _ = on_result.send(c);
        }
    })
    .await
}

#[tauri::command]
pub async fn discovery_mdns_cancel(state: State<'_, DiscoveryState>) -> Result<(), String> {
    if let Some(c) = state.mdns_cancel.lock().unwrap().as_ref() {
        c.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn test_is_virtual_or_proxy_ip() {
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("127.0.0.1").unwrap()));
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("169.254.106.168").unwrap()));
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("198.18.0.1").unwrap()));
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("198.19.255.1").unwrap()));
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("100.64.0.1").unwrap()));
        assert!(is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("0.0.0.0").unwrap()));

        // 真实物理局域网 IP
        assert!(!is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("192.168.1.195").unwrap()));
        assert!(!is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("192.168.0.1").unwrap()));
        assert!(!is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("10.0.0.1").unwrap()));
        assert!(!is_virtual_or_proxy_ip(std::net::Ipv4Addr::from_str("172.20.10.2").unwrap()));
    }

    #[test]
    fn test_is_virtual_or_proxy_name() {
        assert!(is_virtual_or_proxy_name("Meta"));
        assert!(is_virtual_or_proxy_name("Meta Tunnel"));
        assert!(is_virtual_or_proxy_name("VMware Network Adapter VMnet1"));
        assert!(is_virtual_or_proxy_name("VMware Network Adapter VMnet8"));
        assert!(is_virtual_or_proxy_name("vEthernet (WSL)"));
        assert!(is_virtual_or_proxy_name("vEthernet (Default Switch)"));
        assert!(is_virtual_or_proxy_name("蓝牙网络连接 2"));
        assert!(is_virtual_or_proxy_name("Tailscale"));
        assert!(is_virtual_or_proxy_name("wintun"));
        assert!(is_virtual_or_proxy_name("tun0"));
        assert!(is_virtual_or_proxy_name("sing-tun Tunnel"));

        // 物理网卡名称
        assert!(!is_virtual_or_proxy_name("WLAN"));
        assert!(!is_virtual_or_proxy_name("以太网"));
        assert!(!is_virtual_or_proxy_name("Wi-Fi"));
        assert!(!is_virtual_or_proxy_name("Ethernet"));
        assert!(!is_virtual_or_proxy_name("Intel(R) Wireless-AC 9461"));
        assert!(!is_virtual_or_proxy_name("Realtek Gaming 2.5GbE Family Controller"));
    }
}
