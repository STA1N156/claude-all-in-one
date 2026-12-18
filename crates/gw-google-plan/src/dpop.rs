//! RFC 9449 DPoP（ES256 / P-256）密钥与证明签发。
//!
//! Google AI Ultra 第三方客户端 OAuth 端点 (`oauth2.googleapis.com/token`) 强制要求
//! `DPoP` 请求头：
//! - 密钥算法固定 ES256（ECDSA P-256 + SHA-256）；
//! - 签名编码必须是 64 字节 IEEE P1363 (`R || S`)，不能是 ASN.1 DER；
//! - JWK 头部严格只包含 `kty` / `crv` / `x` / `y` 四个字段；
//! - `DPoP` 仅用于 `oauth2.googleapis.com/token`，绝不带到推理接口或 `/revoke`。

use anyhow::{anyhow, Context};
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

#[derive(Serialize)]
struct DpopJwk<'a> {
    kty: &'static str,
    crv: &'static str,
    x: &'a str,
    y: &'a str,
}

#[derive(Serialize)]
struct DpopHeader<'a> {
    typ: &'static str,
    alg: &'static str,
    jwk: DpopJwk<'a>,
}

#[derive(Serialize)]
struct DpopPayload<'a> {
    jti: &'a str,
    htm: &'a str,
    htu: &'a str,
    iat: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    nonce: Option<&'a str>,
}

/// 内存中的 ES256 DPoP 密钥对。
pub struct DpopKey {
    pair: EcdsaKeyPair,
    x_b64: String,
    y_b64: String,
}

impl DpopKey {
    /// 生成一把全新的 P-256 PKCS#8 密钥，返回 `(base64_pkcs8, DpopKey)`。
    pub fn generate() -> anyhow::Result<(String, Self)> {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng)
            .map_err(|_| anyhow!("生成 ES256 DPoP 密钥对失败"))?;
        let b64 = STANDARD.encode(pkcs8.as_ref());
        let key = Self::from_pkcs8_b64(&b64)?;
        Ok((b64, key))
    }

    /// 从 base64 编码的 PKCS#8 DER 字节加载密钥对（存在账号 `extra.dpop_key` 中）。
    pub fn from_pkcs8_b64(pkcs8_b64: &str) -> anyhow::Result<Self> {
        let trimmed = pkcs8_b64.trim();
        let der = STANDARD
            .decode(trimmed)
            .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
            .context("解码 dpop_key base64 失败")?;
        let rng = SystemRandom::new();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &rng)
            .map_err(|_| anyhow!("加载 ES256 PKCS#8 私钥失败"))?;
        let pub_bytes = pair.public_key().as_ref();
        // SEC1 未压缩公钥: 0x04 || X(32) || Y(32)
        if pub_bytes.len() != 65 || pub_bytes[0] != 0x04 {
            return Err(anyhow!("P-256 公钥格式异常: len={}", pub_bytes.len()));
        }
        let x_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[1..33]);
        let y_b64 = URL_SAFE_NO_PAD.encode(&pub_bytes[33..65]);
        Ok(Self { pair, x_b64, y_b64 })
    }

    /// 导出严格符合 Google 要求的最小公开 JWK（不含 d / ext / key_ops）。
    pub fn public_jwk(&self) -> Value {
        json!({
            "kty": "EC",
            "crv": "P-256",
            "x": self.x_b64,
            "y": self.y_b64,
        })
    }

    /// 为指定 `htm` / `htu` 签发 DPoP JWT。
    ///
    /// `htu` 会自动剥除 query 与 fragment（RFC 9449 §4.2）。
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
                kty: "EC",
                crv: "P-256",
                x: &self.x_b64,
                y: &self.y_b64,
            },
        };
        let clean_nonce = nonce.map(str::trim).filter(|s| !s.is_empty());
        let payload = DpopPayload {
            jti,
            htm: &normalized_htm,
            htu: &normalized_htu,
            iat,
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
        // ECDSA_P256_SHA256_FIXED_SIGNING 输出严格 64 字节 R || S
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("{signing_input}.{sig_b64}"))
    }

    /// `grant_type=authorization_code` 要求的确定性 `jti = base64url(SHA-256(code))`。
    pub fn code_jti(code: &str) -> String {
        URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
    }

    /// `grant_type=refresh_token` 使用的随机 `jti`（24 字节真 CSPRNG base64url，无 UUIDv4 位掩码水印）。
    pub fn random_jti() -> String {
        let mut buf = [0u8; 24];
        SystemRandom::new()
            .fill(&mut buf)
            .expect("OS CSPRNG unavailable");
        URL_SAFE_NO_PAD.encode(buf)
    }
}

fn strip_query_and_fragment(raw: &str) -> String {
    match reqwest::Url::parse(raw) {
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
    fn generate_sign_and_verify_p1363_dpop_jwt() {
        let (b64, _key) = DpopKey::generate().expect("generate");
        let reloaded = DpopKey::from_pkcs8_b64(&b64).expect("reload");

        let jwt = reloaded
            .sign_proof(
                "POST",
                "https://oauth2.googleapis.com/token?foo=bar#frag",
                &DpopKey::code_jti("test-auth-code"),
                1_765_456_000,
                Some("nonce-xyz"),
            )
            .expect("sign");

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);

        let hdr: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(hdr["typ"], "dpop+jwt");
        assert_eq!(hdr["alg"], "ES256");
        let jwk = hdr["jwk"].as_object().unwrap();
        assert_eq!(jwk.len(), 4, "JWK 只能有 kty/crv/x/y 四个字段");
        assert_eq!(jwk["kty"], "EC");
        assert_eq!(jwk["crv"], "P-256");
        assert!(!jwk.contains_key("d"));

        let body: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(body["htm"], "POST");
        assert_eq!(body["htu"], "https://oauth2.googleapis.com/token");
        assert_eq!(body["iat"], 1_765_456_000);
        assert_eq!(body["nonce"], "nonce-xyz");
        assert_eq!(body["jti"], DpopKey::code_jti("test-auth-code"));

        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64, "ES256 必须是 64 字节 IEEE P1363");

        let x = URL_SAFE_NO_PAD.decode(jwk["x"].as_str().unwrap()).unwrap();
        let y = URL_SAFE_NO_PAD.decode(jwk["y"].as_str().unwrap()).unwrap();
        let mut pub_sec1 = Vec::with_capacity(65);
        pub_sec1.push(0x04);
        pub_sec1.extend_from_slice(&x);
        pub_sec1.extend_from_slice(&y);

        let signing_input = format!("{}.{}", parts[0], parts[1]);
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, &pub_sec1)
            .verify(signing_input.as_bytes(), &sig_bytes)
            .expect("P-256 固定长度签名必须验签通过");
    }

    #[test]
    fn sign_proof_normalizes_htm_uppercase_and_trimmed() {
        let (_b64, key) = DpopKey::generate().expect("generate");
        let jwt = key
            .sign_proof("  post ", "https://oauth2.googleapis.com/token", "jti-1", 100, None)
            .expect("sign");
        let parts: Vec<&str> = jwt.split('.').collect();
        let body: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(body["htm"], "POST");
    }

    #[test]
    fn from_pkcs8_accepts_windows_cng_138_byte_p256_der_format() {
        // 校验与 get-rt.ps1 导出的 138 字节 RFC 5958 PKCS#8 v1 DER（不含内层重复 curve OID）完全兼容
        let (ring_b64, ring_key) = DpopKey::generate().expect("generate");
        let ring_der = STANDARD.decode(&ring_b64).expect("decode ring pkcs8");
        assert_eq!(ring_der.len(), 138, "ring generate_pkcs8 outputs 138-byte DER");
        let expected_prefix: [u8; 36] = [
            0x30, 0x81, 0x87,
            0x02, 0x01, 0x00,
            0x30, 0x13,
            0x06, 0x07, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x02, 0x01,
            0x06, 0x08, 0x2A, 0x86, 0x48, 0xCE, 0x3D, 0x03, 0x01, 0x07,
            0x04, 0x6D,
            0x30, 0x6B,
            0x02, 0x01, 0x01,
            0x04, 0x20,
        ];
        let expected_mid: [u8; 6] = [0xA1, 0x44, 0x03, 0x42, 0x00, 0x04];
        assert_eq!(&ring_der[..36], &expected_prefix);
        assert_eq!(&ring_der[68..74], &expected_mid);

        let rebuilt_b64 = STANDARD.encode(&ring_der);
        let reloaded = DpopKey::from_pkcs8_b64(&rebuilt_b64).expect("reload 138-byte DER");
        assert_eq!(reloaded.public_jwk(), ring_key.public_jwk());
    }

    #[test]
    fn dpop_jwt_preserves_official_insertion_order_not_alphabetical() {
        let (_b64, key) = DpopKey::generate().expect("generate");
        let jwt = key
            .sign_proof(
                "POST",
                "https://oauth2.googleapis.com/token",
                "jti-order-test",
                1_765_456_000,
                Some("nonce-order"),
            )
            .expect("sign");
        let parts: Vec<&str> = jwt.split('.').collect();
        let hdr_str = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        let body_str = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();

        let p_typ = hdr_str.find("\"typ\"").unwrap();
        let p_alg = hdr_str.find("\"alg\"").unwrap();
        let p_jwk = hdr_str.find("\"jwk\"").unwrap();
        let p_kty = hdr_str.find("\"kty\"").unwrap();
        let p_crv = hdr_str.find("\"crv\"").unwrap();
        let p_x = hdr_str.find("\"x\"").unwrap();
        let p_y = hdr_str.find("\"y\"").unwrap();
        assert!(p_typ < p_alg && p_alg < p_jwk, "header order must be typ->alg->jwk: {hdr_str}");
        assert!(
            p_kty < p_crv && p_crv < p_x && p_x < p_y,
            "jwk order must be kty->crv->x->y: {hdr_str}"
        );

        let p_jti = body_str.find("\"jti\"").unwrap();
        let p_htm = body_str.find("\"htm\"").unwrap();
        let p_htu = body_str.find("\"htu\"").unwrap();
        let p_iat = body_str.find("\"iat\"").unwrap();
        let p_nonce = body_str.find("\"nonce\"").unwrap();
        assert!(
            p_jti < p_htm && p_htm < p_htu && p_htu < p_iat && p_iat < p_nonce,
            "payload order must be jti->htm->htu->iat->nonce: {body_str}"
        );
    }

    #[test]
    fn random_jti_uses_csprng_without_uuidv4_bit_watermark() {
        let mut saw_non_v4_byte6 = false;
        let mut saw_non_variant_byte8 = false;
        for _ in 0..256 {
            let jti = DpopKey::random_jti();
            assert_eq!(jti.len(), 32);
            let raw = URL_SAFE_NO_PAD.decode(&jti).expect("valid b64url");
            assert_eq!(raw.len(), 24);
            if (raw[6] & 0xF0) != 0x40 {
                saw_non_v4_byte6 = true;
            }
            if (raw[8] & 0xC0) != 0x80 {
                saw_non_variant_byte8 = true;
            }
        }
        assert!(saw_non_v4_byte6, "byte[6] must not have fixed RFC 4122 version 4 nibble");
        assert!(saw_non_variant_byte8, "byte[8] must not have fixed RFC 4122 variant bits");
    }
}
