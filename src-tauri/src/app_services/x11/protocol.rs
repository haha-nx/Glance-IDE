//! X11 Connection Setup 协议解析/Cookie 重写与 `.Xauthority` 二进制编解码（纯函数）。

use std::path::Path;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};

pub const MIT_MAGIC_COOKIE_1: &[u8] = b"MIT-MAGIC-COOKIE-1";
pub const MAX_SETUP_LEN: usize = 4096;

pub const FAMILY_INTERNET: u16 = 0;
pub const FAMILY_INTERNET6: u16 = 6;
pub const FAMILY_LOCAL: u16 = 256;
pub const FAMILY_WILD: u16 = 65535;

pub fn pad4(n: usize) -> usize {
    (4 - (n & 3)) & 3
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn read_u16_with_order(byte_order: u8, bytes: [u8; 2]) -> Result<u16, String> {
    match byte_order {
        b'B' => Ok(u16::from_be_bytes(bytes)),
        b'l' => Ok(u16::from_le_bytes(bytes)),
        _ => Err("非法 X11 握手字节序".into()),
    }
}

fn write_u16_with_order(byte_order: u8, val: u16) -> Result<[u8; 2], String> {
    match byte_order {
        b'B' => Ok(val.to_be_bytes()),
        b'l' => Ok(val.to_le_bytes()),
        _ => Err("非法 X11 握手字节序".into()),
    }
}

/// 根据 X11 Connection Setup 固定 12 字节头部计算整包长度并校验 4096 字节上限。
pub fn parse_setup_total_len(header12: &[u8]) -> Result<usize, String> {
    if header12.len() < 12 {
        return Err("X11 握手头部不足 12 字节".into());
    }
    let byte_order = header12[0];
    let name_len = read_u16_with_order(byte_order, [header12[6], header12[7]])? as usize;
    let data_len = read_u16_with_order(byte_order, [header12[8], header12[9]])? as usize;

    let name_padded = name_len
        .checked_add(pad4(name_len))
        .ok_or_else(|| "X11 握手认证名长度溢出".to_string())?;
    let data_padded = data_len
        .checked_add(pad4(data_len))
        .ok_or_else(|| "X11 握手认证数据长度溢出".to_string())?;
    let total = 12usize
        .checked_add(name_padded)
        .and_then(|v| v.checked_add(data_padded))
        .ok_or_else(|| "X11 握手长度溢出".to_string())?;

    if total > MAX_SETUP_LEN {
        return Err(format!("X11 握手报文过长 ({total} > {MAX_SETUP_LEN})"));
    }
    Ok(total)
}

/// 校验首个 X11 Connection Setup 包内的 `MIT-MAGIC-COOKIE-1` 是否匹配 `expected_spoofed_cookie`，
/// 并将其认证段重写为 `real_cookie`（若为 `None` 则重写为空认证段），保留尾部余量字节。
pub fn rewrite_x11_setup(
    raw: &[u8],
    expected_spoofed_cookie: &[u8; 16],
    real_cookie: Option<&[u8; 16]>,
) -> Result<Vec<u8>, String> {
    let total_len = parse_setup_total_len(raw)?;
    if raw.len() < total_len {
        return Err("X11 握手报文不完整".into());
    }

    let byte_order = raw[0];
    let name_len = read_u16_with_order(byte_order, [raw[6], raw[7]])? as usize;
    let data_len = read_u16_with_order(byte_order, [raw[8], raw[9]])? as usize;

    let name_start = 12usize;
    let name_end = name_start + name_len;
    let data_start = name_end + pad4(name_len);
    let data_end = data_start + data_len;

    let auth_name = &raw[name_start..name_end];
    let auth_data = &raw[data_start..data_end];

    if auth_name != MIT_MAGIC_COOKIE_1 {
        return Err("X11 认证协议不是 MIT-MAGIC-COOKIE-1".into());
    }
    if !constant_time_eq(auth_data, expected_spoofed_cookie) {
        return Err("X11 伪造 Cookie 校验失败".into());
    }

    let trailing = &raw[total_len..];
    let mut out = Vec::with_capacity(64 + trailing.len());
    out.extend_from_slice(&raw[0..6]);

    match real_cookie {
        Some(real) => {
            let new_name_len = MIT_MAGIC_COOKIE_1.len() as u16;
            let new_data_len = real.len() as u16;
            out.extend_from_slice(&write_u16_with_order(byte_order, new_name_len)?);
            out.extend_from_slice(&write_u16_with_order(byte_order, new_data_len)?);
            out.extend_from_slice(&raw[10..12]);
            out.extend_from_slice(MIT_MAGIC_COOKIE_1);
            out.resize(out.len() + pad4(MIT_MAGIC_COOKIE_1.len()), 0);
            out.extend_from_slice(real);
            out.resize(out.len() + pad4(real.len()), 0);
        }
        None => {
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(&raw[10..12]);
        }
    }

    out.extend_from_slice(trailing);
    Ok(out)
}

/// 从异步流中读取完整的首个 X11 Connection Setup 包（设 5s 超时与 4096 字节上限），验证并重写 Cookie。
pub async fn read_and_rewrite_x11_setup<R: AsyncRead + Unpin>(
    reader: &mut R,
    expected_spoofed_cookie: &[u8; 16],
    real_cookie: Option<&[u8; 16]>,
) -> Result<Vec<u8>, String> {
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 1024];

    tokio::time::timeout(Duration::from_secs(5), async {
        while buf.len() < 12 {
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("读取 X11 握手头失败: {e}"))?;
            if n == 0 {
                return Err("X11 握手连接提前关闭".into());
            }
            buf.extend_from_slice(&tmp[..n]);
        }

        let total_len = parse_setup_total_len(&buf[..12])?;
        while buf.len() < total_len {
            let n = reader
                .read(&mut tmp)
                .await
                .map_err(|e| format!("读取 X11 握手认证数据失败: {e}"))?;
            if n == 0 {
                return Err("X11 握手认证数据未读完即断开".into());
            }
            buf.extend_from_slice(&tmp[..n]);
            if buf.len() > MAX_SETUP_LEN + 4096 {
                return Err("X11 握手首包余量过大".into());
            }
        }

        rewrite_x11_setup(&buf, expected_spoofed_cookie, real_cookie)
    })
    .await
    .map_err(|_| "读取 X11 握手超时 (5s)".to_string())?
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XauthEntry {
    pub family: u16,
    pub address: Vec<u8>,
    pub number: Vec<u8>,
    pub name: Vec<u8>,
    pub data: Vec<u8>,
}

fn push_xauth_field(out: &mut Vec<u8>, field: &[u8]) {
    let len = u16::try_from(field.len()).unwrap_or(u16::MAX);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(&field[..len as usize]);
}

/// 编码 `.Xauthority` 二进制内容（大端 u16 长度前缀）。
pub fn encode_xauthority(entries: &[XauthEntry]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        out.extend_from_slice(&entry.family.to_be_bytes());
        push_xauth_field(&mut out, &entry.address);
        push_xauth_field(&mut out, &entry.number);
        push_xauth_field(&mut out, &entry.name);
        push_xauth_field(&mut out, &entry.data);
    }
    out
}

fn read_be_u16(bytes: &[u8], cursor: &mut usize) -> Option<u16> {
    let slice = bytes.get(*cursor..*cursor + 2)?;
    *cursor += 2;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn read_xauth_field(bytes: &[u8], cursor: &mut usize) -> Option<Vec<u8>> {
    let len = read_be_u16(bytes, cursor)? as usize;
    let slice = bytes.get(*cursor..*cursor + len)?;
    *cursor += len;
    Some(slice.to_vec())
}

/// 解析 `.Xauthority` 二进制记录；遇到截断尾部安全停止，不 panic。
pub fn parse_xauthority(bytes: &[u8]) -> Vec<XauthEntry> {
    let mut entries = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let Some(family) = read_be_u16(bytes, &mut cursor) else {
            break;
        };
        let Some(address) = read_xauth_field(bytes, &mut cursor) else {
            break;
        };
        let Some(number) = read_xauth_field(bytes, &mut cursor) else {
            break;
        };
        let Some(name) = read_xauth_field(bytes, &mut cursor) else {
            break;
        };
        let Some(data) = read_xauth_field(bytes, &mut cursor) else {
            break;
        };
        entries.push(XauthEntry {
            family,
            address,
            number,
            name,
            data,
        });
    }
    entries
}

/// 构造 Windows 托管 VcXsrv 使用的 `.Xauthority` 内容（同时写入 `FamilyInternet(0)` 与 `FamilyWild(65535)`）。
pub fn build_local_xauth_bytes(display_num: &str, cookie: &[u8; 16]) -> Vec<u8> {
    let num = display_num.as_bytes().to_vec();
    let name = MIT_MAGIC_COOKIE_1.to_vec();
    let data = cookie.to_vec();
    let entries = [
        XauthEntry {
            family: FAMILY_INTERNET,
            address: vec![127, 0, 0, 1],
            number: num.clone(),
            name: name.clone(),
            data: data.clone(),
        },
        XauthEntry {
            family: FAMILY_WILD,
            address: Vec::new(),
            number: num,
            name,
            data,
        },
    ];
    encode_xauthority(&entries)
}

/// 写入本地临时 `.Xauthority` 文件。
pub fn write_local_xauth_file(path: &Path, display_num: &str, cookie: &[u8; 16]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("创建临时 Xauthority 目录失败: {e}"))?;
    }
    let bytes = build_local_xauth_bytes(display_num, cookie);
    std::fs::write(path, bytes).map_err(|e| format!("写入临时 Xauthority 文件失败: {e}"))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }

    Ok(())
}

/// 按显示号从 `.Xauthority` 记录中匹配 16 字节 `MIT-MAGIC-COOKIE-1`。
pub fn find_xauth_cookie(entries: &[XauthEntry], display_num: Option<&str>) -> Option<[u8; 16]> {
    let valid: Vec<&XauthEntry> = entries
        .iter()
        .filter(|e| e.name == MIT_MAGIC_COOKIE_1 && e.data.len() == 16)
        .collect();
    if valid.is_empty() {
        return None;
    }

    let family_priority = [FAMILY_LOCAL, FAMILY_INTERNET, FAMILY_INTERNET6, FAMILY_WILD];

    if let Some(num) = display_num {
        let num_bytes = num.as_bytes();
        for family in family_priority {
            if let Some(found) = valid
                .iter()
                .find(|e| e.family == family && e.number.as_slice() == num_bytes)
            {
                return found.data.as_slice().try_into().ok();
            }
        }
        if let Some(found) = valid.iter().find(|e| e.number.as_slice() == num_bytes) {
            return found.data.as_slice().try_into().ok();
        }
    }

    for family in family_priority {
        if let Some(found) = valid
            .iter()
            .find(|e| e.family == family && e.number.is_empty())
        {
            return found.data.as_slice().try_into().ok();
        }
    }

    if display_num.is_none() {
        return valid[0].data.as_slice().try_into().ok();
    }

    None
}

/// 从 `$XAUTHORITY` 或 `~/.Xauthority` 读取对应显示号的 `MIT-MAGIC-COOKIE-1`。
pub fn read_system_xauth_cookie(display_num: Option<&str>) -> Option<[u8; 16]> {
    let path = std::env::var_os("XAUTHORITY")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".Xauthority")))?;
    let bytes = std::fs::read(path).ok()?;
    let entries = parse_xauthority(&bytes);
    find_xauth_cookie(&entries, display_num)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_setup_packet(
        byte_order: u8,
        auth_name: &[u8],
        auth_data: &[u8],
        trailing: &[u8],
    ) -> Vec<u8> {
        let mut pkt = Vec::new();
        pkt.push(byte_order);
        pkt.push(0);
        let major = write_u16_with_order(byte_order, 11).unwrap();
        let minor = write_u16_with_order(byte_order, 0).unwrap();
        let nlen = write_u16_with_order(byte_order, auth_name.len() as u16).unwrap();
        let dlen = write_u16_with_order(byte_order, auth_data.len() as u16).unwrap();
        pkt.extend_from_slice(&major);
        pkt.extend_from_slice(&minor);
        pkt.extend_from_slice(&nlen);
        pkt.extend_from_slice(&dlen);
        pkt.extend_from_slice(&[0x12, 0x34]);
        pkt.extend_from_slice(auth_name);
        pkt.resize(pkt.len() + pad4(auth_name.len()), 0);
        pkt.extend_from_slice(auth_data);
        pkt.resize(pkt.len() + pad4(auth_data.len()), 0);
        pkt.extend_from_slice(trailing);
        pkt
    }

    #[test]
    fn rewrite_x11_setup_little_and_big_endian_with_trailing() {
        let spoofed = [0x11u8; 16];
        let real = [0x22u8; 16];
        let trailing = b"TRAILING_X11_REQ";

        for order in [b'l', b'B'] {
            let raw = build_setup_packet(order, MIT_MAGIC_COOKIE_1, &spoofed, trailing);
            let rewritten = rewrite_x11_setup(&raw, &spoofed, Some(&real)).unwrap();
            assert_eq!(rewritten.len(), raw.len());
            assert_eq!(rewritten[0], order);
            let name_len = read_u16_with_order(order, [rewritten[6], rewritten[7]]).unwrap();
            let data_len = read_u16_with_order(order, [rewritten[8], rewritten[9]]).unwrap();
            assert_eq!(name_len, 18);
            assert_eq!(data_len, 16);
            assert_eq!(&rewritten[12..30], MIT_MAGIC_COOKIE_1);
            assert_eq!(&rewritten[32..48], &real);
            assert_eq!(&rewritten[48..], trailing);
        }
    }

    #[test]
    fn rewrite_x11_setup_strips_auth_when_no_real_cookie() {
        let spoofed = [0xAAu8; 16];
        let trailing = b"NEXT";
        let raw = build_setup_packet(b'l', MIT_MAGIC_COOKIE_1, &spoofed, trailing);
        let rewritten = rewrite_x11_setup(&raw, &spoofed, None).unwrap();
        assert_eq!(rewritten.len(), 12 + trailing.len());
        assert_eq!(&rewritten[6..10], &[0, 0, 0, 0]);
        assert_eq!(&rewritten[12..], trailing);
    }

    #[test]
    fn rewrite_x11_setup_rejects_invalid_packets() {
        let spoofed = [0x33u8; 16];
        let wrong = [0x44u8; 16];

        // 伪造 Cookie 不匹配
        let bad_cookie = build_setup_packet(b'l', MIT_MAGIC_COOKIE_1, &wrong, b"");
        assert!(rewrite_x11_setup(&bad_cookie, &spoofed, None).is_err());

        // 非 MIT-MAGIC-COOKIE-1 协议名
        let bad_proto = build_setup_packet(b'l', b"XDM-AUTHORIZATION-1", &spoofed, b"");
        assert!(rewrite_x11_setup(&bad_proto, &spoofed, None).is_err());

        // 非法字节序
        let mut bad_order = build_setup_packet(b'l', MIT_MAGIC_COOKIE_1, &spoofed, b"");
        bad_order[0] = b'X';
        assert!(rewrite_x11_setup(&bad_order, &spoofed, None).is_err());

        // 截断头部 / 截断报文
        assert!(parse_setup_total_len(&[b'l', 0, 11]).is_err());
        let full = build_setup_packet(b'l', MIT_MAGIC_COOKIE_1, &spoofed, b"");
        assert!(rewrite_x11_setup(&full[..full.len() - 1], &spoofed, None).is_err());

        // 超长报文拒绝（> 4096）
        let mut oversized = [0u8; 12];
        oversized[0] = b'l';
        oversized[6..8].copy_from_slice(&4096u16.to_le_bytes());
        assert!(parse_setup_total_len(&oversized).is_err());
    }

    #[tokio::test]
    async fn read_and_rewrite_handles_fragmented_stream_and_trailing_bytes() {
        let spoofed = [0x55u8; 16];
        let real = [0x66u8; 16];
        let raw = build_setup_packet(b'B', MIT_MAGIC_COOKIE_1, &spoofed, b"EXTRA");

        let (mut client, mut server) = tokio::io::duplex(64);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            for chunk in raw.chunks(5) {
                client.write_all(chunk).await.unwrap();
            }
        });

        let rewritten = read_and_rewrite_x11_setup(&mut server, &spoofed, Some(&real))
            .await
            .unwrap();
        assert_eq!(&rewritten[32..48], &real);
        assert_eq!(&rewritten[48..], b"EXTRA");
    }

    #[test]
    fn xauthority_roundtrip_and_matching() {
        let cookie_inet = [0x01u8; 16];
        let cookie_local = [0x02u8; 16];
        let cookie_wild = [0x03u8; 16];

        let encoded = build_local_xauth_bytes("10", &cookie_inet);
        let parsed = parse_xauthority(&encoded);
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].family, FAMILY_INTERNET);
        assert_eq!(parsed[0].address, vec![127, 0, 0, 1]);
        assert_eq!(parsed[1].family, FAMILY_WILD);
        assert_eq!(find_xauth_cookie(&parsed, Some("10")), Some(cookie_inet));

        let entries = vec![
            XauthEntry {
                family: FAMILY_WILD,
                address: vec![],
                number: b"".to_vec(),
                name: MIT_MAGIC_COOKIE_1.to_vec(),
                data: cookie_wild.to_vec(),
            },
            XauthEntry {
                family: FAMILY_LOCAL,
                address: b"macbook".to_vec(),
                number: b"0".to_vec(),
                name: MIT_MAGIC_COOKIE_1.to_vec(),
                data: cookie_local.to_vec(),
            },
        ];
        let raw = encode_xauthority(&entries);
        let roundtrip = parse_xauthority(&raw);
        assert_eq!(roundtrip, entries);
        assert_eq!(find_xauth_cookie(&roundtrip, Some("0")), Some(cookie_local));
        assert_eq!(find_xauth_cookie(&roundtrip, Some("9")), Some(cookie_wild));

        // 截断尾部安全忽略
        let mut truncated = raw.clone();
        truncated.extend_from_slice(&[0x00, 0x01, 0x00, 0x05]);
        let safe = parse_xauthority(&truncated);
        assert_eq!(safe, entries);
    }
}
