//! 局域网设备发现。
//! 双通道：mDNS/DNS-SD + 受控 TCP 端口探测（并发上限、超时、可取消）。
//! 安全边界：扫描不输密码、不试默认账号、不建立信任；
//! 仅 TCP 可达 → 「端口开放，协议未确认」；读到 SSH banner 才标「确认 SSH」。

use std::collections::HashSet;
use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InterfaceInfo {
    pub name: String,
    pub ipv4: String,
    /// 建议扫描的 CIDR（/24）
    pub suggested_cidr: String,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DefaultRouteInfo {
    /// 默认出站 IPv4（仅限真实物理网卡，自动剔除 TUN/代理/VPN/虚拟机）
    pub local_ip: Option<String>,
}

/// 网卡候选内部信息（跨平台统一模型，便于纯函数排序与单元测试）
#[derive(Debug, Clone)]
pub(crate) struct AdapterCandidate {
    pub name: String,
    pub description: Option<String>,
    pub ipv4: Ipv4Addr,
    pub prefix_len: u8,
    pub is_up: bool,
    pub is_physical_media: bool,
    pub mac: Option<Vec<u8>>,
    pub is_wifi: bool,
    pub is_ethernet: bool,
    pub has_valid_gateway: bool,
    pub metric: u32,
}

/// 判断 IP 是否属于回环、未指定、链路本地、多播/保留、代理 TUN 或 CGNAT 网段
pub fn is_virtual_or_proxy_ip(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    // 回环 127.0.0.0/8 与 RFC 1122 未指定 0.0.0.0/8
    if ip.is_loopback() || ip.is_unspecified() || oct[0] == 0 {
        return true;
    }
    // 自动私有 IP (APIPA) / 链路本地 169.254.0.0/16（未连接物理网络或 DHCP 失败）
    if ip.is_link_local() || (oct[0] == 169 && oct[1] == 254) {
        return true;
    }
    // 多播 224.0.0.0/4、广播 255.255.255.255、保留段 240.0.0.0/4
    if ip.is_multicast() || ip.is_broadcast() || oct[0] >= 240 {
        return true;
    }
    // RFC 2544 基准测试专用网段 198.18.0.0/15（Clash / Mihomo / Sing-box / Xray / Surge TUN）
    if oct[0] == 198 && (oct[1] == 18 || oct[1] == 19) {
        return true;
    }
    // 运营商级 NAT (CGNAT) 100.64.0.0/10（Tailscale / Headscale / 代理 TUN / 云 VPN）
    if oct[0] == 100 && (64..=127).contains(&oct[1]) {
        return true;
    }
    // IETF 协议保留、文档测试段与 6to4 中继段
    if (oct[0] == 192 && oct[1] == 0 && (oct[2] == 0 || oct[2] == 2))
        || (oct[0] == 198 && oct[1] == 51 && oct[2] == 100)
        || (oct[0] == 203 && oct[1] == 0 && oct[2] == 113)
        || (oct[0] == 192 && oct[1] == 88 && oct[2] == 99)
    {
        return true;
    }
    false
}

/// 点对点隧道/主机路由掩码（/30 如 sing-tun 172.19.0.1/30，/31、/32 如 WireGuard/utun）不可能是可扫描的局域网
pub fn is_point_to_point_prefix(prefix_len: u8) -> bool {
    prefix_len == 0 || prefix_len >= 30
}

/// 检查硬件 MAC 地址是否缺失、全零或属于常见虚拟机/容器/TAP 虚拟 OUI 前缀
pub fn is_virtual_mac(mac: &[u8]) -> bool {
    if mac.len() != 6 || mac.iter().all(|&b| b == 0) {
        return true;
    }
    let oui3 = [mac[0], mac[1], mac[2]];
    if matches!(
        oui3,
        [0x00, 0x50, 0x56] // VMware
            | [0x00, 0x0C, 0x29] // VMware
            | [0x00, 0x05, 0x69] // VMware
            | [0x00, 0x1C, 0x14] // VMware
            | [0x00, 0x15, 0x5D] // Hyper-V / WSL vEthernet
            | [0x08, 0x00, 0x27] // VirtualBox
            | [0x0A, 0x00, 0x27] // VirtualBox Host-Only
            | [0x00, 0x1C, 0x42] // Parallels
            | [0x52, 0x54, 0x00] // QEMU / KVM / libvirt
            | [0x00, 0x16, 0x3E] // Xen
    ) {
        return true;
    }
    // Docker bridge (02:42:xx:xx:xx:xx) 与 OpenVPN TAP-Windows (00:FF:xx:xx:xx:xx)
    matches!((mac[0], mac[1]), (0x02, 0x42) | (0x00, 0xFF))
}

/// 匹配类似 `tun0`、`utun4`、`wg0`、`br-abc`、`lo0`、`ap1` 等接口前缀，避免误伤 `eth0` / `Broadcom` / `Apple` / `Local`
fn matches_iface_prefix(token: &str, prefix: &str) -> bool {
    let Some(rest) = token.strip_prefix(prefix) else {
        return false;
    };
    rest.is_empty()
        || rest.starts_with(|c: char| c.is_ascii_digit() || c == '-' || c == '_')
}

/// 判断网卡名称或硬件描述是否属于虚拟机、代理、TUN/VPN、容器、蓝牙或系统伪接口
pub fn is_virtual_or_proxy_name(name: &str) -> bool {
    let lower = name.trim().to_lowercase();
    if lower.is_empty() {
        return false;
    }

    // Windows Wi-Fi Direct 虚拟热点适配器固定命名格式（区别于真实“本地连接”）
    if lower.contains("本地连接*") || lower.contains("local area connection*") {
        return true;
    }

    const SUBSTRING_KEYWORDS: &[&str] = &[
        // 虚拟机与容器
        "vmnet", "vmenet", "vmware", "virtualbox", "vbox", "vethernet", "hyper-v",
        "virtual", "wsl", "docker", "podman", "container", "cni", "flannel",
        "calico", "cilium", "kube", "virbr", "veth", "parallels", "qemu", "kvm", "orbstack",
        // 代理、TUN 与 VPN
        "wintun", "sing-tun", "sing-box", "singbox", "clash", "mihomo", "v2ray", "xray",
        "hiddify", "flclash", "nekoray", "nekobox", "surge", "shadowsocks", "shadowrocket",
        "tailscale", "headscale", "zerotier", "easytier", "wireguard", "openvpn",
        "tap-win", "tap-windows", "tunnel", "vpn", "cloudflare", "nord", "proton",
        "mullvad", "surfshark", "expressvpn", "anyconnect", "cisco", "fortinet",
        "sangfor", "easyconnect", "globalprotect", "palo alto", "pulse", "softether",
        "hamachi", "radmin", "netbird", "nebula", "netch", "nyanpasu",
        // 系统伪接口、直连虚拟与蓝牙
        "bluetooth", "蓝牙", "wi-fi direct", "wifi direct", "pseudo", "loopback",
        "npcap", "km-test", "teredo", "isatap", "wan miniport", "kernel debug",
        "6to4", "pptp", "l2tp", "sstp", "ikev2", "ipsec",
    ];
    if SUBSTRING_KEYWORDS.iter().any(|&kw| lower.contains(kw)) {
        return true;
    }

    const PREFIX_TOKENS: &[&str] = &[
        "tun", "utun", "tap", "wg", "zt", "et", "lo", "awdl", "llw", "anpi", "ap",
        "bridge", "br", "gif", "stf", "feth", "ppp", "xen", "warp",
    ];
    const EXACT_TOKENS: &[&str] = &["meta", "ras"];

    for token in lower.split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_') {
        if token.is_empty() {
            continue;
        }
        if EXACT_TOKENS.contains(&token) {
            return true;
        }
        if PREFIX_TOKENS.iter().any(|&p| matches_iface_prefix(token, p)) {
            return true;
        }
    }

    false
}

fn is_wifi_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("wlan")
        || lower.contains("wi-fi")
        || lower.contains("wifi")
        || lower.contains("wireless")
        || lower.contains("无线")
        || matches_iface_prefix(&lower, "wl")
        || matches_iface_prefix(&lower, "wlp")
}

fn is_ethernet_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower.contains("以太网")
        || lower.contains("ethernet")
        || lower.contains("本地连接")
        || lower.contains("local area connection")
        || lower.contains("gbe")
        || matches_iface_prefix(&lower, "eth")
        || matches_iface_prefix(&lower, "en")
        || matches_iface_prefix(&lower, "enp")
        || matches_iface_prefix(&lower, "ens")
        || matches_iface_prefix(&lower, "eno")
}

fn candidate_is_virtual(c: &AdapterCandidate) -> bool {
    !c.is_physical_media
        || c.mac.as_deref().is_some_and(is_virtual_mac)
        || is_virtual_or_proxy_name(&c.name)
        || c.description.as_deref().is_some_and(is_virtual_or_proxy_name)
        || is_point_to_point_prefix(c.prefix_len)
}

fn candidate_sort_key(c: &AdapterCandidate, is_virtual: bool) -> (u8, u8, u8, u32, u8) {
    let virt_rank = if is_virtual { 1 } else { 0 };
    let gw_rank = if c.has_valid_gateway { 0 } else { 1 };
    let priv_rank = if c.ipv4.is_private() { 0 } else { 1 };
    let media_rank = if c.is_ethernet {
        0
    } else if c.is_wifi {
        1
    } else {
        2
    };
    (virt_rank, gw_rank, priv_rank, c.metric, media_rank)
}

pub(crate) fn build_interface_list(candidates: &[AdapterCandidate]) -> Vec<InterfaceInfo> {
    let mut ranked: Vec<((u8, u8, u8, u32, u8), InterfaceInfo)> = Vec::new();
    let mut seen = HashSet::new();

    for c in candidates {
        if !c.is_up || is_virtual_or_proxy_ip(c.ipv4) {
            continue;
        }
        let is_virt = candidate_is_virtual(c);
        let net = u32::from(c.ipv4) & 0xFFFF_FF00;
        let cidr = format!("{}/24", Ipv4Addr::from(net));
        let key = (c.name.clone(), cidr.clone());
        if !seen.insert(key) {
            continue;
        }
        let rank = candidate_sort_key(c, is_virt);
        ranked.push((
            rank,
            InterfaceInfo {
                name: c.name.clone(),
                ipv4: c.ipv4.to_string(),
                suggested_cidr: cidr,
                is_virtual: is_virt,
            },
        ));
    }

    ranked.sort_by_key(|(rank, _)| *rank);
    ranked.into_iter().map(|(_, info)| info).collect()
}

/// 从已收集的网卡候选中选出最可信的用户实际物理局域网 IPv4（绝不返回代理/TUN/虚拟机 IP）。
pub(crate) fn select_best_local_ip(
    candidates: &[AdapterCandidate],
    udp_probe_ip: Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    let mut physical: Vec<&AdapterCandidate> = candidates
        .iter()
        .filter(|c| c.is_up && !is_virtual_or_proxy_ip(c.ipv4) && !candidate_is_virtual(c))
        .collect();

    if physical.is_empty() {
        return None;
    }

    physical.sort_by_key(|c| candidate_sort_key(c, false));

    // 1. 优先从具备有效默认网关的物理网卡中选择；若 UDP 出站探测也命中其中之一，优先采信操作系统实际出站物理网卡
    let with_gw: Vec<&AdapterCandidate> = physical
        .iter()
        .copied()
        .filter(|c| c.has_valid_gateway)
        .collect();
    if !with_gw.is_empty() {
        if let Some(udp_ip) = udp_probe_ip {
            if with_gw.iter().any(|c| c.ipv4 == udp_ip) {
                return Some(udp_ip);
            }
        }
        return Some(with_gw[0].ipv4);
    }

    // 2. 若未能读取网关表（或直连静态网段无网关），仅当 UDP 探测命中的是物理网卡才采信
    if let Some(udp_ip) = udp_probe_ip {
        if physical.iter().any(|c| c.ipv4 == udp_ip) {
            return Some(udp_ip);
        }
    }

    // 3. 兜底取排序第一的真实物理网卡（如直连树莓派/Jetson 的有线/USB 静态 IP）
    Some(physical[0].ipv4)
}

fn probe_udp_outbound_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("223.5.5.5:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(v4) if !is_virtual_or_proxy_ip(v4) => Some(v4),
        _ => None,
    }
}

/// 解析 macOS `netstat -rn -f inet` 输出中的有效 IPv4 默认路由接口名列表（按出现顺序）
#[cfg(any(target_os = "macos", test))]
pub(crate) fn parse_macos_default_route_ifaces(stdout: &str) -> Vec<String> {
    let mut ifaces = Vec::new();
    for line in stdout.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 4 && parts[0] == "default" {
            if let Ok(gw) = parts[1].parse::<Ipv4Addr>() {
                if !is_virtual_or_proxy_ip(gw) {
                    let netif = parts[3].to_string();
                    if !ifaces.contains(&netif) {
                        ifaces.push(netif);
                    }
                }
            }
        }
    }
    ifaces
}

/// 解析 Linux `/proc/net/route` 中的有效 IPv4 默认路由 `(iface_name, metric)`
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_linux_default_route_ifaces(content: &str) -> Vec<(String, u32)> {
    let mut routes = Vec::new();
    for line in content.lines().skip(1) {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() < 7 || parts[1] != "00000000" {
            continue;
        }
        let Ok(gw_raw) = u32::from_str_radix(parts[2], 16) else {
            continue;
        };
        let gw = Ipv4Addr::from(gw_raw.to_ne_bytes());
        if is_virtual_or_proxy_ip(gw) {
            continue;
        }
        let metric = parts[6].parse::<u32>().unwrap_or(9999);
        routes.push((parts[0].to_string(), metric));
    }
    routes.sort_by_key(|(_, m)| *m);
    routes
}

#[cfg(windows)]
fn collect_adapter_candidates() -> Vec<AdapterCandidate> {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_INCLUDE_PREFIX,
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::{IfOperStatusUp, TUNNEL_TYPE_NONE};
    use windows_sys::Win32::Networking::WinSock::{
        IpDadStatePreferred, AF_INET, SOCKADDR_IN, SOCKET_ADDRESS,
    };

    unsafe fn pwstr_to_string(ptr: *const u16) -> String {
        if ptr.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    unsafe fn sockaddr_ipv4(sa: &SOCKET_ADDRESS) -> Option<Ipv4Addr> {
        if sa.lpSockaddr.is_null()
            || (sa.iSockaddrLength as usize) < std::mem::size_of::<SOCKADDR_IN>()
        {
            return None;
        }
        if (*sa.lpSockaddr).sa_family != AF_INET {
            return None;
        }
        let sin = &*(sa.lpSockaddr as *const SOCKADDR_IN);
        let b = sin.sin_addr.S_un.S_un_b;
        Some(Ipv4Addr::new(b.s_b1, b.s_b2, b.s_b3, b.s_b4))
    }

    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_INCLUDE_PREFIX
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;

    let mut buf = vec![0u64; 2048];
    let mut buf_len = (buf.len() * std::mem::size_of::<u64>()) as u32;

    for _ in 0..4 {
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut buf_len,
            )
        };
        if ret == ERROR_SUCCESS {
            break;
        }
        if ret == ERROR_BUFFER_OVERFLOW {
            buf.resize((buf_len as usize).div_ceil(8).max(buf.len() * 2), 0);
            buf_len = (buf.len() * std::mem::size_of::<u64>()) as u32;
            continue;
        }
        return Vec::new();
    }

    let mut out = Vec::new();
    let mut ptr = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !ptr.is_null() {
        let adapter = unsafe { &*ptr };
        ptr = adapter.Next;

        let is_up = adapter.OperStatus == IfOperStatusUp;
        let name = unsafe { pwstr_to_string(adapter.FriendlyName) };
        let desc = unsafe { pwstr_to_string(adapter.Description) };
        let mac_len = (adapter.PhysicalAddressLength as usize).min(adapter.PhysicalAddress.len());
        let mac = adapter.PhysicalAddress[..mac_len].to_vec();

        let is_ethernet = adapter.IfType == IF_TYPE_ETHERNET_CSMACD;
        let is_wifi = adapter.IfType == IF_TYPE_IEEE80211;
        let is_physical_media =
            (is_ethernet || is_wifi) && adapter.TunnelType == TUNNEL_TYPE_NONE;

        let mut has_valid_gateway = false;
        let mut gw_ptr = adapter.FirstGatewayAddress;
        while !gw_ptr.is_null() {
            let gw = unsafe { &*gw_ptr };
            if let Some(gw_ip) = unsafe { sockaddr_ipv4(&gw.Address) } {
                if !is_virtual_or_proxy_ip(gw_ip) {
                    has_valid_gateway = true;
                    break;
                }
            }
            gw_ptr = gw.Next;
        }

        let mut unicast_ptr = adapter.FirstUnicastAddress;
        while !unicast_ptr.is_null() {
            let unicast = unsafe { &*unicast_ptr };
            unicast_ptr = unicast.Next;
            if unicast.DadState != IpDadStatePreferred {
                continue;
            }
            let Some(ipv4) = (unsafe { sockaddr_ipv4(&unicast.Address) }) else {
                continue;
            };
            out.push(AdapterCandidate {
                name: name.clone(),
                description: if desc.is_empty() {
                    None
                } else {
                    Some(desc.clone())
                },
                ipv4,
                prefix_len: unicast.OnLinkPrefixLength,
                is_up,
                is_physical_media,
                mac: Some(mac.clone()),
                is_wifi: is_wifi || is_wifi_name(&name) || is_wifi_name(&desc),
                is_ethernet: is_ethernet || is_ethernet_name(&name) || is_ethernet_name(&desc),
                has_valid_gateway,
                metric: adapter.Ipv4Metric,
            });
        }
    }
    out
}

#[cfg(not(windows))]
fn collect_unix_default_routes() -> std::collections::HashMap<String, u32> {
    let mut map: std::collections::HashMap<String, u32> = std::collections::HashMap::new();

    #[cfg(target_os = "macos")]
    {
        if let Ok(output) = std::process::Command::new("netstat")
            .args(["-rn", "-f", "inet"])
            .output()
        {
            if output.status.success() {
                let stdout = String::from_utf8_lossy(&output.stdout);
                for (idx, iface) in parse_macos_default_route_ifaces(&stdout)
                    .into_iter()
                    .enumerate()
                {
                    map.entry(iface).or_insert(idx as u32);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/proc/net/route") {
            for (iface, metric) in parse_linux_default_route_ifaces(&content) {
                map.entry(iface)
                    .and_modify(|m: &mut u32| *m = (*m).min(metric))
                    .or_insert(metric);
            }
        }
    }

    map
}

#[cfg(not(windows))]
fn collect_adapter_candidates() -> Vec<AdapterCandidate> {
    let default_routes = collect_unix_default_routes();
    let mut out = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return out;
    };

    for iface in ifaces {
        if let if_addrs::IfAddr::V4(v4) = iface.addr {
            let route_metric = default_routes.get(&iface.name).copied();
            out.push(AdapterCandidate {
                is_wifi: is_wifi_name(&iface.name),
                is_ethernet: is_ethernet_name(&iface.name),
                name: iface.name,
                description: None,
                ipv4: v4.ip,
                prefix_len: v4.prefixlen,
                is_up: true,
                // Unix 上点对点接口（TUN/PPP/WireGuard）无 IFF_BROADCAST，broadcast 为 None
                is_physical_media: v4.broadcast.is_some(),
                mac: None,
                has_valid_gateway: route_metric.is_some(),
                metric: route_metric.unwrap_or(100),
            });
        }
    }
    out
}

/// 枚举本机 IPv4 网卡并推算建议扫描范围（真实物理网卡严格排在最前）
pub fn list_interfaces() -> Vec<InterfaceInfo> {
    let candidates = collect_adapter_candidates();
    build_interface_list(&candidates)
}

/// 探测本机真实物理出站 IPv4（自动过滤 TUN/代理/VPN/虚拟机/离线网卡）
pub fn detect_default_route() -> DefaultRouteInfo {
    let candidates = collect_adapter_candidates();
    let udp_ip = probe_udp_outbound_ipv4();
    let local_ip = select_best_local_ip(&candidates, udp_ip).map(|ip| ip.to_string());
    DefaultRouteInfo { local_ip }
}

/// 扫描并发上限（初始值经实测确定，避免打满网络）
const SCAN_CONCURRENCY: usize = 128;
/// 单目标 TCP 连接超时
const TCP_TIMEOUT: Duration = Duration::from_millis(600);
/// SSH banner 读取超时
const BANNER_TIMEOUT: Duration = Duration::from_millis(1200);
/// banner 读取上限
const BANNER_MAX: usize = 64;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveryCandidate {
    pub ip: String,
    pub port: u16,
    /// open（端口开放未确认）| ssh（已确认 SSH banner）
    pub kind: String,
    /// SSH banner（如 SSH-2.0-OpenSSH_9.6）
    pub banner: Option<String>,
    /// mDNS 主机名（来自 mDNS 通道时存在）
    pub hostname: Option<String>,
    pub source: String, // mdns | tcp
}

// ---------- CIDR ----------

/// 解析 IPv4 CIDR（如 192.168.1.0/24）→ (网络地址, 主机数)。
/// 非 /24 也支持；主机位全 0（网络地址）与全 1（广播）跳过。
pub fn parse_cidr(cidr: &str) -> Result<(Ipv4Addr, u32), String> {
    let (addr_part, len_part) = cidr
        .split_once('/')
        .ok_or_else(|| format!("CIDR 格式无效: {cidr}"))?;
    let addr: Ipv4Addr = addr_part
        .trim()
        .parse()
        .map_err(|e| format!("IP 无效: {e}"))?;
    let len: u32 = len_part
        .trim()
        .parse()
        .map_err(|e| format!("前缀长度无效: {e}"))?;
    if len > 32 {
        return Err(format!("前缀长度超出范围: {len}"));
    }
    Ok((addr, len))
}

/// 枚举 CIDR 内的主机地址（跳过网络地址与广播地址）。
pub fn cidr_hosts(cidr: &str) -> Result<Vec<Ipv4Addr>, String> {
    let (addr, len) = parse_cidr(cidr)?;
    let bits = u32::from(addr);
    let host_bits = 32 - len;
    let count = 1u64 << host_bits.min(16); // 上限保护：最多枚举 65536
    let mask = if host_bits == 0 {
        0u32
    } else if host_bits >= 32 {
        u32::MAX
    } else {
        (1u32 << host_bits) - 1
    };
    let network = bits & !mask;

    let mut hosts = Vec::new();
    for i in 0..count {
        if i == 0 && host_bits > 0 {
            continue; // 网络地址
        }
        if host_bits > 0 && i == count - 1 {
            continue; // 广播地址
        }
        if hosts.len() >= 65534 {
            break;
        }
        hosts.push(Ipv4Addr::from(network | (i as u32 & mask)));
    }
    Ok(hosts)
}

// ---------- TCP 探测 ----------

/// 读 SSH banner（带超时；非 SSH 服务返回 None）
async fn read_ssh_banner(addr: SocketAddr) -> Option<String> {
    let mut stream = tokio::time::timeout(TCP_TIMEOUT, tokio::net::TcpStream::connect(addr))
        .await
        .ok()?
        .ok()?;
    let mut buf = vec![0u8; BANNER_MAX];
    let n = tokio::time::timeout(BANNER_TIMEOUT, {
        use tokio::io::AsyncReadExt;
        stream.read(&mut buf)
    })
    .await
    .ok()?
    .ok()?;
    if n == 0 {
        return None;
    }
    let text = String::from_utf8_lossy(&buf[..n]).into_owned();
    if text.starts_with("SSH-") {
        Some(text.lines().next().unwrap_or("").to_string())
    } else {
        None
    }
}

/// TCP 连接探测（不开 banner）
async fn tcp_probe(addr: SocketAddr) -> bool {
    tokio::time::timeout(TCP_TIMEOUT, tokio::net::TcpStream::connect(addr))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}

/// 扫描 CIDR 的指定端口。结果经 sink 实时推送；cancel 置 true 即中止。
pub async fn scan_cidr(
    cidr: &str,
    ports: &[u16],
    cancel: Arc<AtomicBool>,
    mut sink: impl FnMut(DiscoveryCandidate) + Send,
) -> Result<usize, String> {
    let hosts = cidr_hosts(cidr)?;
    let mut scanned: usize = 0;

    for chunk in hosts.chunks(SCAN_CONCURRENCY) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let mut joins = Vec::with_capacity(chunk.len() * ports.len());
        for host in chunk {
            for port in ports {
                let addr = SocketAddr::new((*host).into(), *port);
                joins.push(tokio::spawn(async move {
                    if !tcp_probe(addr).await {
                        return None;
                    }
                    // 端口开放：尝试识别 SSH banner
                    let banner = read_ssh_banner(addr).await;
                    let kind = if banner.is_some() { "ssh" } else { "open" };
                    Some(DiscoveryCandidate {
                        ip: addr.ip().to_string(),
                        port: addr.port(),
                        kind: kind.to_string(),
                        banner,
                        hostname: None,
                        source: "tcp".to_string(),
                    })
                }));
            }
        }
        for join in joins {
            if let Ok(Some(candidate)) = join.await {
                scanned += 1;
                sink(candidate);
            }
        }
    }
    Ok(scanned)
}

// ---------- mDNS ----------

/// mDNS 浏览 SSH 服务（_ssh._tcp.local.）。
/// 事件经 sink 推送；cancel 置 true 即及时响应停止并关闭 mDNS 守护。
pub async fn browse_mdns(
    cancel: Arc<AtomicBool>,
    mut sink: impl FnMut(DiscoveryCandidate) + Send,
) -> Result<(), String> {
    let mdns = mdns_sd::ServiceDaemon::new().map_err(|e| format!("mDNS 启动失败: {e}"))?;
    let receiver = mdns
        .browse("_ssh._tcp.local.")
        .map_err(|e| {
            let _ = mdns.shutdown();
            format!("mDNS 浏览失败: {e}")
        })?;

    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(recv_res) = tokio::time::timeout(
            std::time::Duration::from_millis(250),
            receiver.recv_async(),
        )
        .await
        else {
            continue;
        };
        let Ok(event) = recv_res else {
            break;
        };
        if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
            let resolved = info.as_resolved_service();
            let port = resolved.port;
            let hostname = resolved.host.clone();
            for ip in &resolved.addresses {
                if ip.is_ipv4() {
                    sink(DiscoveryCandidate {
                        ip: ip.to_string(),
                        port,
                        kind: "mdns".to_string(),
                        banner: None,
                        hostname: Some(hostname.clone()),
                        source: "mdns".to_string(),
                    });
                }
            }
        }
    }
    let _ = mdns.stop_browse("_ssh._tcp.local.");
    let _ = mdns.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cidr_parsing_and_hosts() {
        assert!(parse_cidr("192.168.1.0/24").is_ok());
        assert!(parse_cidr("192.168.1.0").is_err());
        assert!(parse_cidr("10.0.0.0/33").is_err());
        assert!(parse_cidr("not-an-ip/24").is_err());

        let hosts = cidr_hosts("10.0.0.4/30").unwrap();
        // /30：4 个地址 - 网络 - 广播 = 2 个主机
        assert_eq!(hosts.len(), 2);
        assert_eq!(hosts[0], "10.0.0.5".parse::<Ipv4Addr>().unwrap());
        assert_eq!(hosts[1], "10.0.0.6".parse::<Ipv4Addr>().unwrap());
    }

    #[test]
    fn cidr_host_count_is_capped() {
        // 大网段不会生成爆炸列表（上限 65534）
        let hosts = cidr_hosts("10.0.0.0/8").unwrap();
        assert_eq!(hosts.len(), 65534);
    }

    #[test]
    fn cidr_zero_prefix_does_not_overflow() {
        let hosts = cidr_hosts("0.0.0.0/0").unwrap();
        assert_eq!(hosts.len(), 65534);
    }

    #[test]
    fn virtual_ip_and_mac_and_prefix_filters_work() {
        // 代理/回环/APIPA/保留段全部过滤
        for bad in [
            "0.0.0.0",
            "0.1.2.3",
            "127.0.0.1",
            "169.254.106.168",
            "198.18.0.1",
            "198.19.255.1",
            "100.64.0.1",
            "100.127.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(
                is_virtual_or_proxy_ip(bad.parse().unwrap()),
                "应过滤非真实局域网 IP: {bad}"
            );
        }
        // 真实局域网 IP 放行
        for ok in ["192.168.1.195", "192.168.0.1", "10.0.0.1", "172.20.10.2"] {
            assert!(
                !is_virtual_or_proxy_ip(ok.parse().unwrap()),
                "不应误杀真实局域网 IP: {ok}"
            );
        }

        // 点对点前缀过滤（sing-tun /30、WireGuard /32）
        assert!(is_point_to_point_prefix(0));
        assert!(is_point_to_point_prefix(30));
        assert!(is_point_to_point_prefix(31));
        assert!(is_point_to_point_prefix(32));
        assert!(!is_point_to_point_prefix(28)); // iPhone 热点 /28
        assert!(!is_point_to_point_prefix(24));
        assert!(!is_point_to_point_prefix(16));

        // 虚拟 MAC OUI 与空 MAC 过滤
        assert!(is_virtual_mac(&[]));
        assert!(is_virtual_mac(&[0, 0, 0, 0, 0, 0]));
        assert!(is_virtual_mac(&[0x00, 0x50, 0x56, 0xC0, 0x00, 0x01])); // VMware
        assert!(is_virtual_mac(&[0x00, 0x15, 0x5D, 0x67, 0x82, 0x33])); // Hyper-V
        assert!(is_virtual_mac(&[0x08, 0x00, 0x27, 0x11, 0x22, 0x33])); // VirtualBox
        assert!(is_virtual_mac(&[0x02, 0x42, 0xAC, 0x11, 0x00, 0x01])); // Docker
        assert!(is_virtual_mac(&[0x00, 0xFF, 0x12, 0x34, 0x56, 0x78])); // OpenVPN TAP
        // 真实硬件 MAC（含 Windows/macOS 随机 Wi-Fi MAC 含 LAA 位）不误杀
        assert!(!is_virtual_mac(&[0x30, 0xF6, 0xEF, 0x75, 0xDE, 0x74]));
        assert!(!is_virtual_mac(&[0x10, 0xFF, 0xE0, 0x01, 0x5C, 0x3A]));
        assert!(!is_virtual_mac(&[0x32, 0xF6, 0xEF, 0x75, 0xDE, 0x74]));
    }

    #[test]
    fn virtual_name_filters_proxies_tunnels_vms_without_false_positives() {
        for virt in [
            "tun0",
            "utun4",
            "sing-tun Tunnel",
            "Wintun Userspace Tunnel",
            "Meta",
            "Meta Tunnel",
            "Clash Verge",
            "Mihomo",
            "FlClash",
            "Hiddify",
            "VMware Network Adapter VMnet1",
            "VMware Virtual Ethernet Adapter for VMnet8",
            "vEthernet (WSL)",
            "vEthernet (FSE HostVnic)",
            "Hyper-V Virtual Ethernet Container Adapter",
            "Microsoft Wi-Fi Direct Virtual Adapter",
            "本地连接* 1",
            "Local Area Connection* 2",
            "蓝牙网络连接 3",
            "Bluetooth Device (Personal Area Network) #3",
            "Tailscale",
            "wg0",
            "zt3k4j2",
            "awdl0",
            "llw0",
            "anpi0",
            "ap1",
            "bridge0",
            "br-9f8e7d6c",
            "vmenet0",
            "feth0",
            "docker0",
            "lo0",
            "Npcap Loopback Adapter",
        ] {
            assert!(
                is_virtual_or_proxy_name(virt),
                "应识别为虚拟/代理网卡: {virt}"
            );
        }

        for real in [
            "WLAN",
            "Wi-Fi",
            "以太网",
            "以太网 2",
            "本地连接",
            "Local Area Connection",
            "Ethernet",
            "en0",
            "en1",
            "eth0",
            "wlan0",
            "wlp3s0",
            "enp0s3",
            "Intel(R) Wireless-AC 9461",
            "Realtek Gaming 2.5GbE Family Controller",
            "MediaTek Wi-Fi 6E MT7922",
            "Broadcom NetXtreme Gigabit Ethernet",
            "Apple Mobile Device Ethernet",
            "Remote NDIS based Internet Sharing Device",
            "Linux USB Ethernet/RNDIS Gadget",
        ] {
            assert!(
                !is_virtual_or_proxy_name(real),
                "不应误杀真实物理网卡: {real}"
            );
        }
    }

    #[test]
    fn select_best_local_ip_rejects_sing_tun_metric_zero_and_picks_real_lan() {
        let candidates = vec![
            // sing-tun 代理虚拟网卡：跃点数为 0 且抢占默认路由，必须被过滤
            AdapterCandidate {
                name: "tun0".into(),
                description: Some("sing-tun Tunnel".into()),
                ipv4: "172.19.0.1".parse().unwrap(),
                prefix_len: 30,
                is_up: true,
                is_physical_media: false,
                mac: Some(vec![]),
                is_wifi: false,
                is_ethernet: false,
                has_valid_gateway: true,
                metric: 0,
            },
            // VMware 虚拟网卡
            AdapterCandidate {
                name: "VMware Network Adapter VMnet8".into(),
                description: Some("VMware Virtual Ethernet Adapter for VMnet8".into()),
                ipv4: "192.168.89.1".parse().unwrap(),
                prefix_len: 24,
                is_up: true,
                is_physical_media: true,
                mac: Some(vec![0x00, 0x50, 0x56, 0xC0, 0x00, 0x08]),
                is_wifi: false,
                is_ethernet: true,
                has_valid_gateway: false,
                metric: 35,
            },
            // 被用户重命名但底层 MAC 为 Hyper-V、描述为 Virtual 的虚拟网卡
            AdapterCandidate {
                name: "自定义网卡".into(),
                description: Some("Hyper-V Virtual Ethernet Adapter".into()),
                ipv4: "172.25.16.1".parse().unwrap(),
                prefix_len: 20,
                is_up: true,
                is_physical_media: true,
                mac: Some(vec![0x00, 0x15, 0x5D, 0x12, 0x34, 0x56]),
                is_wifi: false,
                is_ethernet: true,
                has_valid_gateway: true,
                metric: 5,
            },
            // 未插网线的 APIPA 物理网卡
            AdapterCandidate {
                name: "以太网".into(),
                description: Some("Realtek Gaming 2.5GbE Family Controller".into()),
                ipv4: "169.254.106.168".parse().unwrap(),
                prefix_len: 16,
                is_up: true,
                is_physical_media: true,
                mac: Some(vec![0x10, 0xFF, 0xE0, 0x01, 0x5C, 0x3A]),
                is_wifi: false,
                is_ethernet: true,
                has_valid_gateway: false,
                metric: 25,
            },
            // 真实 Wi-Fi 物理网卡
            AdapterCandidate {
                name: "WLAN".into(),
                description: Some("Intel(R) Wireless-AC 9461".into()),
                ipv4: "192.168.1.195".parse().unwrap(),
                prefix_len: 24,
                is_up: true,
                is_physical_media: true,
                mac: Some(vec![0x30, 0xF6, 0xEF, 0x75, 0xDE, 0x74]),
                is_wifi: true,
                is_ethernet: false,
                has_valid_gateway: true,
                metric: 40,
            },
        ];

        // 即使 UDP 探测被 TUN 劫持到 172.19.0.1，也必须忽略并返回真实物理 IP 192.168.1.195
        let best = select_best_local_ip(&candidates, Some("172.19.0.1".parse().unwrap()));
        assert_eq!(best, Some("192.168.1.195".parse().unwrap()));

        let list = build_interface_list(&candidates);
        assert_eq!(list[0].ipv4, "192.168.1.195");
        assert!(!list[0].is_virtual);
        assert!(list.iter().skip(1).all(|i| i.is_virtual));
    }

    #[test]
    fn select_best_local_ip_returns_none_when_only_virtual_adapters_exist() {
        let only_virtual = vec![
            AdapterCandidate {
                name: "tun0".into(),
                description: Some("sing-tun Tunnel".into()),
                ipv4: "172.19.0.1".parse().unwrap(),
                prefix_len: 30,
                is_up: true,
                is_physical_media: false,
                mac: Some(vec![]),
                is_wifi: false,
                is_ethernet: false,
                has_valid_gateway: true,
                metric: 0,
            },
            AdapterCandidate {
                name: "VMnet1".into(),
                description: None,
                ipv4: "192.168.145.1".parse().unwrap(),
                prefix_len: 24,
                is_up: true,
                is_physical_media: true,
                mac: Some(vec![0x00, 0x50, 0x56, 0xC0, 0x00, 0x01]),
                is_wifi: false,
                is_ethernet: true,
                has_valid_gateway: false,
                metric: 35,
            },
        ];
        assert_eq!(
            select_best_local_ip(&only_virtual, Some("172.19.0.1".parse().unwrap())),
            None
        );
    }

    #[test]
    fn select_best_local_ip_supports_direct_static_ethernet_without_gateway() {
        let candidates = vec![AdapterCandidate {
            name: "以太网 2".into(),
            description: Some("Linux USB Ethernet/RNDIS Gadget".into()),
            ipv4: "192.168.55.100".parse().unwrap(),
            prefix_len: 24,
            is_up: true,
            is_physical_media: true,
            mac: Some(vec![0x32, 0xAB, 0xCD, 0x11, 0x22, 0x33]),
            is_wifi: false,
            is_ethernet: true,
            has_valid_gateway: false,
            metric: 25,
        }];
        assert_eq!(
            select_best_local_ip(&candidates, None),
            Some("192.168.55.100".parse().unwrap())
        );
    }

    #[test]
    fn parses_macos_and_linux_default_routes() {
        let macos = "\
Routing tables\n\
Internet:\n\
Destination        Gateway            Flags               Netif Expire\n\
default            198.18.0.2         UGScg               utun4\n\
default            192.168.1.1        UGScg                 en0\n\
127                127.0.0.1          UCS                   lo0\n";
        assert_eq!(parse_macos_default_route_ifaces(macos), vec!["en0"]);

        let linux = "\
Iface\tDestination\tGateway\tFlags\tRefCnt\tUse\tMetric\tMask\n\
tun0\t00000000\t020012C6\t0003\t0\t0\t0\t00000000\n\
eth0\t00000000\t0101A8C0\t0003\t0\t0\t100\t00000000\n";
        // 0x020012C6 小端为 198.18.0.2（代理段，应跳过）；0x0101A8C0 小端为 192.168.1.1（应保留）
        #[cfg(target_endian = "little")]
        assert_eq!(
            parse_linux_default_route_ifaces(linux),
            vec![("eth0".to_string(), 100)]
        );
    }

    #[test]
    fn host_detected_default_route_is_never_virtual_or_proxy() {
        let ifaces = list_interfaces();
        let def = detect_default_route();
        if let Some(ip_str) = def.local_ip {
            let ip: Ipv4Addr = ip_str.parse().expect("应返回合法 IPv4");
            assert!(
                !is_virtual_or_proxy_ip(ip),
                "默认出站 IP 不得为代理或保留段: {ip}"
            );
            assert!(
                !ifaces.iter().any(|i| i.is_virtual && i.ipv4 == ip_str),
                "默认出站 IP 不得属于虚拟/代理网卡: {ip_str}, ifaces={ifaces:?}"
            );
        }
    }

    #[tokio::test]
    async fn scan_reports_ssh_banner_on_test_server() {
        // 若互操作测试服务器在跑，验证扫描能发现它并读出 banner
        let port: u16 = match std::env::var("GLANCE_SSH_TEST_PORT") {
            Ok(p) => p.parse().unwrap_or(0),
            Err(_) => return,
        };
        let candidates = Arc::new(std::sync::Mutex::new(Vec::new()));
        let cancel = Arc::new(AtomicBool::new(false));
        let cl = candidates.clone();
        // 只扫回环 /32 段内的 127.0.0.1
        let _ = scan_cidr("127.0.0.1/32", &[port], cancel, move |c| {
            cl.lock().unwrap().push(c);
        })
        .await;
        let found = candidates.lock().unwrap();
        assert!(
            found.iter().any(|c| c.port == port && c.kind == "ssh"),
            "应发现 SSH 服务: {found:?}"
        );
    }
}
