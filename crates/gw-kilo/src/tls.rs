//! 纯 Rust Bun 1.4.4 BoringSSL TLS 指纹画像（复用 `rustls-aws` + `aws-lc-rs` 后量子栈）。
//!
//! 对齐 2026-12-21 三轮 130+ 次实测抓包基线（全域名 100% 恒定）：
//! - JA4：`t13d1713h1_5b57614c22b0_7f527383e249`
//! - ALPN：仅 `["http/1.1"]`（无 `h2`）
//! - Record / ClientHello Version：`0x0301` / `0x0303`
//! - Supported Versions：`[0x0304 (TLS 1.3), 0x0303 (TLS 1.2)]`
//! - 17 非 GREASE Cipher Suites（顺序严格一致）
//! - 13 Extensions（顺序严格一致）
//! - 4 Supported Groups：`0x11ec` (`X25519MLKEM768`), `0x001d`, `0x0017`, `0x0018`
//! - 11 Signature Algorithms（顺序严格一致）

use std::path::Path;
use std::sync::{Arc, OnceLock};

use rustls_aws as rustls;
use rustls::client::ClientHelloProfile;
use rustls::{
    CipherSuite, ClientConfig, ExtensionType, NamedGroup, ProtocolVersion, RootCertStore,
    SignatureScheme,
};

/// 实测官方 `kilo v7.9.0`（Bun 1.4.4 BoringSSL）JA4 基线值。
pub const EXPECTED_BUN144_JA4: &str = "t13d1713h1_5b57614c22b0_7f527383e249";

/// Bun 1.4.4 ALPN 列表：仅通告 `http/1.1`。
pub const BUN144_ALPN: &[&[u8]] = &[b"http/1.1"];

/// 构造严格对齐 Bun 1.4.4 BoringSSL 实测抓包的 `ClientHelloProfile`。
pub fn bun144_client_hello_profile() -> ClientHelloProfile {
    ClientHelloProfile {
        initial_record_version: ProtocolVersion::TLSv1_0, // 0x0301
        cipher_suites: [
            0x1301, 0x1302, 0x1303, 0xc02b, 0xc02f, 0xc02c, 0xc030, 0xcca9, 0xcca8, 0xc009,
            0xc013, 0xc00a, 0xc014, 0x009c, 0x009d, 0x002f, 0x0035,
        ]
        .into_iter()
        .map(CipherSuite::from)
        .collect(),
        named_groups: [0x11ec, 0x001d, 0x0017, 0x0018]
            .into_iter()
            .map(NamedGroup::from)
            .collect(),
        signature_schemes: [
            0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0807, 0x0603,
            0x0201,
        ]
        .into_iter()
        .map(SignatureScheme::from)
        .collect(),
        extension_order: vec![
            ExtensionType::ServerName,            // 0x0000
            ExtensionType::ExtendedMasterSecret,  // 0x0017
            ExtensionType::RenegotiationInfo,     // 0xff01
            ExtensionType::EllipticCurves,        // 0x000a
            ExtensionType::ECPointFormats,        // 0x000b
            ExtensionType::SessionTicket,         // 0x0023
            ExtensionType::ALProtocolNegotiation, // 0x0010
            ExtensionType::StatusRequest,         // 0x0005
            ExtensionType::SignatureAlgorithms,   // 0x000d
            ExtensionType::SCT,                   // 0x0012
            ExtensionType::KeyShare,              // 0x0033
            ExtensionType::PSKKeyExchangeModes,   // 0x002d
            ExtensionType::SupportedVersions,     // 0x002b
        ],
        omit_supported_versions_on_tls12: false,
        include_status_request: true,
        include_renegotiation_info: true,
        include_encrypt_then_mac: false,
        include_sct: true,
        include_empty_session_ticket: true,
    }
}

fn base_root_certs() -> Result<RootCertStore, String> {
    static BASE: OnceLock<Result<RootCertStore, String>> = OnceLock::new();
    BASE.get_or_init(|| {
        let native = rustls_native_certs::load_native_certs();
        let mut roots = RootCertStore::empty();
        for cert in native.certs {
            let _ = roots.add(cert);
        }
        if roots.is_empty() {
            if let Some(first_err) = native.errors.first() {
                return Err(format!("加载系统根证书失败: {first_err}"));
            }
            return Err("系统未提供任何可用 TLS 根证书".to_owned());
        }
        Ok(roots)
    })
    .clone()
}

fn add_pem_ca(roots: &mut RootCertStore, path: &Path) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("读取自定义 CA 失败: {e}"))?;
    let mut reader = std::io::BufReader::new(bytes.as_slice());
    for cert in rustls_pemfile::certs(&mut reader) {
        let cert = cert.map_err(|e| format!("解析自定义 CA 证书失败: {e}"))?;
        roots
            .add(cert)
            .map_err(|e| format!("载入自定义 CA 证书失败: {e}"))?;
    }
    Ok(())
}

/// 构造带 Bun 1.4.4 BoringSSL `ClientHelloProfile` 的 `rustls_aws::ClientConfig`。
pub fn build_bun144_tls_config(ca_certificate: Option<&Path>) -> Result<Arc<ClientConfig>, String> {
    let mut roots = base_root_certs()?;
    if let Some(path) = ca_certificate {
        add_pem_ca(&mut roots, path)?;
    }
    build_bun144_tls_config_with_roots(roots)
}

/// 使用指定根证书集构造 Bun 1.4.4 TLS 配置（供测试挂载本地 `rcgen` 自签 CA）。
pub fn build_bun144_tls_config_with_roots(roots: RootCertStore) -> Result<Arc<ClientConfig>, String> {
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let mut config = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(|e| format!("配置 TLS 协议版本失败: {e}"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = BUN144_ALPN.iter().map(|p| p.to_vec()).collect();
    // 对齐实测 130+ 次 Bun 1.4.4 握手：同进程多次重连恒定 13 扩展（不发送 0x0029 pre_shared_key），
    // 禁用客户端会话票据缓存以确保每次重连的 JA4 恒定为 `t13d1713h1_5b57614c22b0_7f527383e249`。
    config.resumption = rustls::client::Resumption::disabled();
    config.client_hello_profile = Some(bun144_client_hello_profile());
    Ok(Arc::new(config))
}

/// 解析后的原始 TLS ClientHello 全字段明细（保留未排序原始线缆顺序，供逐字节黄金测试硬断言）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientHelloDetails {
    pub raw_len: usize,
    pub record_version: u16,
    pub client_hello_version: u16,
    pub session_id_len: usize,
    pub sni: Option<String>,
    pub alpn: Vec<String>,
    pub supported_versions: Vec<u16>,
    pub ciphers: Vec<u16>,
    pub extensions: Vec<u16>,
    pub supported_groups: Vec<u16>,
    pub key_share_groups: Vec<u16>,
    pub signature_algorithms: Vec<u16>,
    pub has_psk_extension: bool,
    pub ja4: String,
}

/// 解析原始 TLS ClientHello 记录，提取全部未排序字段明细与 JA4 指纹。
pub fn parse_client_hello_details(buf: &[u8]) -> Result<ClientHelloDetails, String> {
    use sha2::{Digest, Sha256};

    const GREASE: &[u16] = &[
        0x0a0a, 0x1a1a, 0x2a2a, 0x3a3a, 0x4a4a, 0x5a5a, 0x6a6a, 0x7a7a, 0x8a8a, 0x9a9a, 0xaaaa,
        0xbaba, 0xcaca, 0xdada, 0xeaea, 0xfafa,
    ];
    if buf.len() < 44 || buf[0] != 0x16 || buf[5] != 0x01 {
        return Err("不是有效的 TLS ClientHello 记录".to_owned());
    }
    let record_version = u16::from_be_bytes([buf[1], buf[2]]);
    let record_payload_len = u16::from_be_bytes([buf[3], buf[4]]) as usize;
    let raw_len = 5 + record_payload_len;
    if raw_len < 44 || raw_len > buf.len() {
        return Err(format!(
            "ClientHello 记录长度非法或截断 (declared={raw_len}, actual={})",
            buf.len()
        ));
    }
    let rec = &buf[..raw_len];
    let mut pos = 9;
    let ch_ver = u16::from_be_bytes([rec[pos], rec[pos + 1]]);
    pos += 2 + 32; // version + random
    let sid_len = rec[pos] as usize;
    pos += 1 + sid_len;
    if pos + 2 > raw_len {
        return Err("ClientHello 截断(cipher suites)".to_owned());
    }
    let cs_len = u16::from_be_bytes([rec[pos], rec[pos + 1]]) as usize;
    pos += 2;
    if pos + cs_len > raw_len {
        return Err("ClientHello 截断(cipher suites 数据)".to_owned());
    }
    let mut ciphers: Vec<u16> = Vec::new();
    for chunk in rec[pos..pos + cs_len].as_chunks::<2>().0 {
        let c = u16::from_be_bytes([chunk[0], chunk[1]]);
        if !GREASE.contains(&c) {
            ciphers.push(c);
        }
    }
    pos += cs_len;
    if pos >= raw_len {
        return Err("ClientHello 截断(compression)".to_owned());
    }
    let comp_len = rec[pos] as usize;
    pos += 1 + comp_len;
    if pos + 2 > raw_len {
        return Err("ClientHello 截断(extensions)".to_owned());
    }
    let ext_total = u16::from_be_bytes([rec[pos], rec[pos + 1]]) as usize;
    pos += 2;
    let ext_end = (pos + ext_total).min(raw_len);

    let mut exts: Vec<u16> = Vec::new();
    let mut sni: Option<String> = None;
    let mut alpn: Vec<String> = Vec::new();
    let mut supported_versions: Vec<u16> = Vec::new();
    let mut supported_groups: Vec<u16> = Vec::new();
    let mut key_share_groups: Vec<u16> = Vec::new();
    let mut sig_algs: Vec<u16> = Vec::new();
    let mut has_psk_extension = false;

    while pos + 4 <= ext_end {
        let et = u16::from_be_bytes([rec[pos], rec[pos + 1]]);
        let el = u16::from_be_bytes([rec[pos + 2], rec[pos + 3]]) as usize;
        pos += 4;
        if pos + el > ext_end {
            break;
        }
        let ed = &rec[pos..pos + el];
        pos += el;
        if et == 0x0029 {
            has_psk_extension = true;
        }
        if !GREASE.contains(&et) {
            exts.push(et);
        }
        match et {
            0x0000 if ed.len() >= 5 => {
                // server_name list: 2B list_len + 1B name_type(0=host_name) + 2B name_len + name
                let list_len = u16::from_be_bytes([ed[0], ed[1]]) as usize;
                let list_end = (2 + list_len).min(ed.len());
                if ed[2] == 0x00 && list_end >= 5 {
                    let name_len = u16::from_be_bytes([ed[3], ed[4]]) as usize;
                    if 5 + name_len <= list_end {
                        sni = Some(String::from_utf8_lossy(&ed[5..5 + name_len]).into_owned());
                    }
                }
            }
            0x000a if ed.len() >= 2 => {
                let gl = u16::from_be_bytes([ed[0], ed[1]]) as usize;
                for chunk in ed[2..2 + gl.min(ed.len() - 2)].as_chunks::<2>().0 {
                    let g = u16::from_be_bytes([chunk[0], chunk[1]]);
                    if !GREASE.contains(&g) {
                        supported_groups.push(g);
                    }
                }
            }
            0x0010 if ed.len() >= 2 => {
                let list_len = u16::from_be_bytes([ed[0], ed[1]]) as usize;
                let end = (2 + list_len).min(ed.len());
                let mut ap = 2;
                while ap < end {
                    let pl = ed[ap] as usize;
                    ap += 1;
                    if ap + pl <= end {
                        alpn.push(String::from_utf8_lossy(&ed[ap..ap + pl]).into_owned());
                        ap += pl;
                    } else {
                        break;
                    }
                }
            }
            0x002b if ed.len() >= 3 => {
                let vl = ed[0] as usize;
                for chunk in ed[1..1 + vl.min(ed.len() - 1)].as_chunks::<2>().0 {
                    let v = u16::from_be_bytes([chunk[0], chunk[1]]);
                    if !GREASE.contains(&v) {
                        supported_versions.push(v);
                    }
                }
            }
            0x000d if ed.len() >= 4 => {
                let sl = u16::from_be_bytes([ed[0], ed[1]]) as usize;
                for chunk in ed[2..2 + sl.min(ed.len() - 2)].as_chunks::<2>().0 {
                    let s = u16::from_be_bytes([chunk[0], chunk[1]]);
                    if !GREASE.contains(&s) {
                        sig_algs.push(s);
                    }
                }
            }
            0x0033 if ed.len() >= 2 => {
                let ks_len = u16::from_be_bytes([ed[0], ed[1]]) as usize;
                let ks_end = (2 + ks_len).min(ed.len());
                let mut kp = 2;
                while kp + 4 <= ks_end {
                    let grp = u16::from_be_bytes([ed[kp], ed[kp + 1]]);
                    let klen = u16::from_be_bytes([ed[kp + 2], ed[kp + 3]]) as usize;
                    kp += 4;
                    if kp + klen > ks_end {
                        break;
                    }
                    if !GREASE.contains(&grp) {
                        key_share_groups.push(grp);
                    }
                    kp += klen;
                }
            }
            _ => {}
        }
    }

    let max_ver = supported_versions.iter().copied().max().unwrap_or(ch_ver);
    let ver_str = match max_ver {
        0x0304 => "13",
        0x0303 => "12",
        0x0302 => "11",
        0x0301 => "10",
        _ => "00",
    };
    let sni_char = if sni.is_some() { 'd' } else { 'i' };
    let alpn_code = match alpn.first().map(String::as_str) {
        Some(a) if a.len() >= 2 => {
            let bs = a.as_bytes();
            format!("{}{}", bs[0] as char, bs[bs.len() - 1] as char)
        }
        _ => "00".to_owned(),
    };
    let ja4_a = format!(
        "t{ver_str}{sni_char}{:02}{:02}{alpn_code}",
        ciphers.len().min(99),
        exts.len().min(99)
    );

    let mut sorted_ciphers = ciphers.clone();
    sorted_ciphers.sort_unstable();
    let cipher_csv: String = sorted_ciphers
        .iter()
        .map(|c| format!("{c:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let ja4_b = hex_prefix_6(&Sha256::digest(cipher_csv.as_bytes()));

    let mut filtered_exts: Vec<u16> = exts
        .iter()
        .copied()
        .filter(|&e| e != 0x0000 && e != 0x0010)
        .collect();
    filtered_exts.sort_unstable();
    let ext_csv: String = filtered_exts
        .iter()
        .map(|e| format!("{e:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let sig_csv: String = sig_algs
        .iter()
        .map(|s| format!("{s:04x}"))
        .collect::<Vec<_>>()
        .join(",");
    let ext_sig_input = if sig_csv.is_empty() {
        ext_csv
    } else {
        format!("{ext_csv}_{sig_csv}")
    };
    let ja4_c = hex_prefix_6(&Sha256::digest(ext_sig_input.as_bytes()));
    let ja4 = format!("{ja4_a}_{ja4_b}_{ja4_c}");

    Ok(ClientHelloDetails {
        raw_len,
        record_version,
        client_hello_version: ch_ver,
        session_id_len: sid_len,
        sni,
        alpn,
        supported_versions,
        ciphers,
        extensions: exts,
        supported_groups,
        key_share_groups,
        signature_algorithms: sig_algs,
        has_psk_extension,
        ja4,
    })
}

/// 解析原始 TLS ClientHello 记录并计算 JA4 指纹（用于离线契约测试字节级断言）。
pub fn compute_ja4_from_client_hello(buf: &[u8]) -> Result<String, String> {
    parse_client_hello_details(buf).map(|d| d.ja4)
}

fn hex_prefix_6(digest: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::ServerName;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn emitted_client_hello_matches_live_bun144_ja4_exact() {
        let cfg = build_bun144_tls_config_with_roots(RootCertStore::empty()).unwrap();
        let (client_io, mut server_io) = tokio::io::duplex(8192);
        let connector = tokio_rustls_aws::TlsConnector::from(cfg);

        let client_task = tokio::spawn(async move {
            let sni = ServerName::try_from("ai-gateway.kilo.ai".to_owned()).unwrap();
            let _ = connector.connect(sni, client_io).await;
        });

        let mut buf = vec![0u8; 4096];
        let n = server_io.read(&mut buf).await.expect("read ClientHello");
        drop(server_io);
        let _ = client_task.await;

        let ja4 = compute_ja4_from_client_hello(&buf[..n]).expect("parse ClientHello");
        assert_eq!(
            ja4, EXPECTED_BUN144_JA4,
            "Bun 1.4.4 ClientHello JA4 必须与实测抓包字节级一致"
        );
    }

    #[test]
    fn truncated_43b_or_short_record_client_hello_returns_err_without_panic() {
        // 精确 43B 边界（过去会在 buf[43] 越界 panic）
        let mut b43 = vec![0x16, 0x03, 0x01, 0x00, 0x26, 0x01, 0x00, 0x00, 0x22];
        b43.extend_from_slice(&[0x03, 0x03]);
        b43.extend_from_slice(&[0u8; 32]);
        assert_eq!(b43.len(), 43);
        assert!(parse_client_hello_details(&b43).is_err());

        // raw_len < 44 但 buf 含后续垃圾记录（绝不能越界读过 raw_len）
        let mut short_rec = vec![0x16, 0x03, 0x01, 0x00, 0x05, 0x01, 0x00, 0x00, 0x01, 0x00];
        short_rec.extend_from_slice(&[0xffu8; 64]);
        assert!(parse_client_hello_details(&short_rec).is_err());
    }
}
