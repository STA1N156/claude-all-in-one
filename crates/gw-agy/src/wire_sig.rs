//! 协议模式(`agy_driver=wire`)的思考签名往返。
//!
//! 谷歌每个模型步给一个 `thoughtSignature`;工具步还要记住 agy 注入的 `toolSummary` 和谷歌的调用 id,
//! 才能在「无记录接手」时把历史逐字节还原。网关把这些包进 Anthropic thinking 块的 `signature`
//! 发给客户端,客户端(Claude Code 等)原样存进历史、下一轮带回来。
//!
//! 格式:`agyw1.<base64url(JSON 载荷)>.<base64url(HMAC-SHA256 前 16 字节)>`。
//! HMAC 密钥由该号的 refresh_token 派生:不用另存密钥,别的号验不过(跨号不回填,真 agy
//! 不会把 A 号的签名拿到 B 号上用),RT 一换旧签名自动作废、回落到 agy-wire 的落盘记录。
//! 前缀 `agyw1.` 也用来在别的上游(dario 直通 Anthropic 等)剥掉这类 thinking 块。

use std::collections::BTreeMap;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const PREFIX: &str = "agyw1.";

/// 每个 tool_use 的还原信息。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CallMeta {
    #[serde(rename = "s", default, skip_serializing_if = "String::is_empty")]
    pub summary: String,
    #[serde(rename = "g", default, skip_serializing_if = "String::is_empty")]
    pub gem_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Payload {
    /// 谷歌的 thoughtSignature(可为空)。
    #[serde(rename = "s", default, skip_serializing_if = "String::is_empty")]
    pub sig: String,
    /// tool_use id → 还原信息。
    #[serde(rename = "m", default, skip_serializing_if = "BTreeMap::is_empty")]
    pub calls: BTreeMap<String, CallMeta>,
}

/// 由号的 refresh_token 派生 HMAC 密钥。
pub fn key_for_refresh_token(refresh_token: &str) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"caio-agy-wire-sig-v1\0");
    h.update(refresh_token.as_bytes());
    h.finalize().into()
}

fn hmac_sha256(key: &[u8; 32], msg: &[u8]) -> [u8; 32] {
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for (i, k) in key.iter().enumerate() {
        ipad[i] ^= k;
        opad[i] ^= k;
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(msg);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner);
    outer.finalize().into()
}

pub fn wrap(key: &[u8; 32], payload: &Payload) -> String {
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(payload).unwrap_or_default());
    let mac = hmac_sha256(key, body.as_bytes());
    format!("{PREFIX}{body}.{}", URL_SAFE_NO_PAD.encode(&mac[..16]))
}

/// 校验并解包;不是本格式、HMAC 不对(篡改 / 别的号签的)一律 `None`。
pub fn unwrap(key: &[u8; 32], s: &str) -> Option<Payload> {
    let rest = s.strip_prefix(PREFIX)?;
    let (body, mac) = rest.rsplit_once('.')?;
    let want = hmac_sha256(key, body.as_bytes());
    let got = URL_SAFE_NO_PAD.decode(mac).ok()?;
    if got.len() != 16 || !constant_eq(&got, &want[..16]) {
        return None;
    }
    serde_json::from_slice(&URL_SAFE_NO_PAD.decode(body).ok()?).ok()
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn is_wire_signature(s: &str) -> bool {
    s.starts_with(PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 包装解包往返_篡改与跨号都拒() {
        let k = key_for_refresh_token("rt-a");
        let mut p = Payload { sig: "SIG".into(), ..Default::default() };
        p.calls.insert("toolu_1".into(), CallMeta { summary: "List".into(), gem_id: "call_7".into() });
        let w = wrap(&k, &p);
        assert!(is_wire_signature(&w));
        assert_eq!(unwrap(&k, &w), Some(p));
        assert_eq!(unwrap(&key_for_refresh_token("rt-b"), &w), None, "别的号的签名不认");
        let mut bad = w.clone();
        bad.insert(10, 'x');
        assert_eq!(unwrap(&k, &bad), None, "篡改不认");
        assert_eq!(unwrap(&k, "ErUBCkYICBgCIkD_ANTHROPIC"), None, "别家签名不认");
    }

    #[test]
    fn hmac_sha256_rfc4231_用例2() {
        // HMAC 对短密钥补零到块长,与 "Jefe" 原样做密钥等价
        let mut k = [0u8; 32];
        k[..4].copy_from_slice(b"Jefe");
        let mac = hmac_sha256(&k, b"what do ya want for nothing?");
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843");
    }
}
