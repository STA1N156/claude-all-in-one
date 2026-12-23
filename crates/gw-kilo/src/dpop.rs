//! RFC 9449 DPoP（ES256 / P-256）密钥与证明签发（对齐 `kilo v7.9.0` × `uts.kiloapps.io`）。
//!
//! 实测基线（2026-12-21，62 次真实 DPoP 请求 + 官方 `acct_uts.ts:405-415`）：
//! - JWK 精确键序 `["crv", "kty", "x", "y"]`；
//! - Header 精确键序 `["typ", "alg", "jwk"]`（`typ="dpop+jwt"`, `alg="ES256"`）；
//! - Payload 精确键序 `["htu", "htm", "iat", "jti"]`（可选 `nonce` 放末尾，用于 `400 use_dpop_nonce` 重试）；
//! - `jti` 为 36 字符标准 UUIDv4（`crypto.randomUUID()`），使 `/token` DPoP 精确 460B、`/introspect` 精确 467B；
//! - 签名严格为 64 字节 IEEE P1363 (`R || S`)；
//! - 同一账号持久化同一把 EC P-256 私钥（`account.extra["dpop_key"]`，PKCS#8 DER base64）；
//! - `DPoP` 仅用于 `uts.kiloapps.io/token` 与 `/introspect`，绝不带到 `ai-gateway.kilo.ai`、`app.kilo.ai` 或 `/revoke`。

use anyhow::{anyhow, Context};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

/// 对齐 `acct_uts.ts:407`: `{ crv: pub.crv, kty: pub.kty, x: pub.x, y: pub.y }`。
#[derive(Serialize)]
struct DpopJwk<'a> {
    crv: &'static str,
    kty: &'static str,
    x: &'a str,
    y: &'a str,
}

/// 对齐 `acct_uts.ts:409`: `{ typ: "dpop+jwt", alg: "ES256", jwk }`。
#[derive(Serialize)]
struct DpopHeader<'a> {
    typ: &'static str,
    alg: &'static str,
    jwk: DpopJwk<'a>,
}

/// 对齐 `acct_uts.ts:414`: `{ htu: url, htm: "POST", iat, jti: randomUUID() }`。
#[derive(Serialize)]
struct DpopPayload<'a> {
    htu: &'a str,
    htm: &'a str,
    iat: i64,
    jti: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<&'a str>,
}

/// 内存中的 ES256 DPoP 密钥对。
pub struct DpopKey {
    pair: EcdsaKeyPair,
    x_b64: String,
    y_b64: String,
}

impl std::fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DpopKey")
            .field("jwk_fp", &self.jwk_fingerprint())
            .finish_non_exhaustive()
    }
}

impl DpopKey {
    /// 生成一把全新的 P-256 PKCS#8 密钥，返回 `(base64_pkcs8, DpopKey)`。
    pub fn generate() -> anyhow::Result<(String, Self)> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("生成 Kilo ES256 DPoP 密钥对失败"))?;
        let b64 = STANDARD.encode(pkcs8.as_ref());
        let key = Self::from_pkcs8_b64(&b64)?;
        Ok((b64, key))
    }

    /// 从 base64 编码的 PKCS#8 DER 字节加载密钥对（存在账号 `extra.dpop_key` 中）。
    pub fn from_pkcs8_b64(pkcs8_b64: &str) -> anyhow::Result<Self> {
        let trimmed = pkcs8_b64.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("dpop_key 为空"));
        }
        let der = STANDARD
            .decode(trimmed)
            .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
            .context("解码 dpop_key base64 失败")?;
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
            .map_err(|_| anyhow!("加载 ES256 PKCS#8 私钥失败"))?;
        let pub_bytes = pair.public_key().as_ref();
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            return Err(anyhow!("P-256 公钥格式异常: len={}", pub_bytes.len()));
        }
        let x_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        Ok(Self { pair, x_b64, y_b64 })
    }

    /// 导出最小公开 JWK（仅 `kty`/`crv`/`x`/`y`，严禁含私钥 `d`）。
    pub fn public_jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x_b64,
            "y": self.y_b64,
        })
    }

    /// 不可逆的 8 位 hex 公钥指纹（仅用于日志与状态核验，不泄露密钥材料）。
    pub fn jwk_fingerprint(&self) -> String {
        let canonical = format!(
            "{{\"crv\":\"P-256\",\"kty\":\"EC\",\"x\":\"{}\",\"y\":\"{}\"}}",
            self.x_b64, self.y_b64
        );
        let digest = Sha256::digest(canonical.as_bytes());
        format!(
            "{:02x}{:02x}{:02x}{:02x}",
            digest[0], digest[1], digest[2], digest[3]
        )
    }

    /// 为指定 `htm` / `htu` 签发 DPoP Proof JWT（自动剥离 query/fragment）。
    pub fn sign_proof(
        &self,
        htm: &str,
        htu: &str,
        jti: &str,
        iat: i64,
        nonce: Option<&str>,
    ) -> anyhow::Result<String> {
        let normalized_htm = htm.trim().to_ascii_uppercase();
        let normalized_htu = strip_query_and_fragment(htu);
        let header = DpopHeader {
            typ: "dpop+jwt",
            alg: "ES256",
            jwk: DpopJwk {
                crv: "P-256",
                kty: "EC",
                x: &self.x_b64,
                y: &self.y_b64,
            },
        };
        let clean_nonce = nonce.map(str::trim).filter(|s| !s.is_empty());
        let payload = DpopPayload {
            htu: &normalized_htu,
            htm: &normalized_htm,
            iat,
            jti,
            nonce: clean_nonce,
        };

        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        let signing_input = format!("{header_b64}.{payload_b64}");

        let rng = SystemRandom::new();
        let sig = self
            .pair
            .sign(&rng, signing_input.as_bytes())
            .map_err(|_| anyhow!("ES256 DPoP 签名失败"))?;
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("{signing_input}.{sig_b64}"))
    }

    /// 生成单次请求唯一的标准 36 字符 UUIDv4 `jti`（对齐官方 `acct_uts.ts:414` `randomUUID()`）。
    pub fn random_jti() -> String {
        uuid::Uuid::new_v4().to_string()
    }
}

fn strip_query_and_fragment(raw: &str) -> String {
    match url::Url::parse(raw) {
        Ok(mut u) => {
            u.set_query(None);
            u.set_fragment(None);
            u.to_string()
        }
        Err(_) => raw
            .split(['?', '#'])
            .next()
            .unwrap_or(raw)
            .to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{UnparsedPublicKey, ECDSA_P256_SHA256_FIXED};

    #[test]
    fn generates_signs_and_verifies_kilo_dpop_jwt_exact_claims() {
        let (b64, key) = DpopKey::generate().expect("generate");
        let reloaded = DpopKey::from_pkcs8_b64(&b64).expect("reload");
        assert_eq!(key.jwk_fingerprint(), reloaded.jwk_fingerprint());

        let jti = DpopKey::random_jti();
        let parsed_jti = uuid::Uuid::parse_str(&jti).expect("jti 必须是合法 UUIDv4");
        assert_eq!(parsed_jti.get_version_num(), 4);
        assert_eq!(jti.len(), 36);

        let jwt = reloaded
            .sign_proof(
                "post",
                "https://uts.kiloapps.io/token?foo=bar#frag",
                &jti,
                1_797_854_335,
                None,
            )
            .expect("sign");
        assert_eq!(jwt.len(), 460, "/token DPoP 长度必须与官方抓包精确一致 (460B)");

        let introspect_jwt = reloaded
            .sign_proof(
                "POST",
                "https://uts.kiloapps.io/introspect",
                &jti,
                1_797_854_335,
                None,
            )
            .expect("sign introspect");
        assert_eq!(
            introspect_jwt.len(),
            467,
            "/introspect DPoP 长度必须与官方抓包精确一致 (467B)"
        );

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        // 原始未反序列化字节序断言（绝不对键做 sort 后比较）
        let hdr_raw = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let pld_raw = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(
            hdr_raw,
            format!(
                r#"{{"typ":"dpop+jwt","alg":"ES256","jwk":{{"crv":"P-256","kty":"EC","x":"{}","y":"{}"}}}}"#,
                reloaded.x_b64, reloaded.y_b64
            ),
            "DPoP header/jwk 完整原始字节序必须精确对齐 acct_uts.ts"
        );
        assert_eq!(
            pld_raw,
            format!(r#"{{"htu":"https://uts.kiloapps.io/token","htm":"POST","iat":1797854335,"jti":"{jti}"}}"#),
            "DPoP payload 原始字节序必须对齐 acct_uts.ts"
        );

        let hdr: Value = serde_json::from_str(&hdr_raw).unwrap();
        let jwk = hdr["jwk"].as_object().unwrap();
        assert_eq!(jwk.len(), 4);
        assert!(!jwk.contains_key("d"));

        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64);

        let x = URL_SAFE_NO_PAD.decode(jwk["x"].as_str().unwrap()).unwrap();
        let y = URL_SAFE_NO_PAD.decode(jwk["y"].as_str().unwrap()).unwrap();
        let mut sec1 = Vec::with_capacity(65);
        sec1.push(0x04);
        sec1.extend_from_slice(&x);
        sec1.extend_from_slice(&y);
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &sec1)
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("ES256 P1363 验签必须通过");
    }

    #[test]
    fn sign_proof_includes_nonce_when_provided() {
        let (_b64, key) = DpopKey::generate().expect("generate");
        let jwt = key
            .sign_proof(
                "POST",
                "https://uts.kiloapps.io/token",
                "jti-1",
                1_797_854_335,
                Some("nonce-abc"),
            )
            .expect("sign");
        let parts: Vec<&str> = jwt.split('.').collect();
        let pld: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(pld["nonce"], "nonce-abc");
    }
}
