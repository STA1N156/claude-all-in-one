//! Kilo Gateway `v7.9.0` 逐字节线缆黄金夹具测试。
//!
//! 严禁使用 `serde_json::Value`（`BTreeMap`）或 `.sort()` 吞掉键序：
//! - 所有出站 JSON 与 DPoP JWT 均用 `gw_core::wire_assert` 词法级保序解析器递归硬断言键序、数组长度、
//!   节点类型骨架，并辅以关键不变标量值断言；
//! - 所有 TLS ClientHello 均对真实发出的原始字节流硬断言总长、版本、未排序 17 套件、未排序 13 扩展、
//!   双 KeyShare（`0x11ec` + `0x001d`）、未排序 11 签名算法与重连零 `0x0029` PSK；
//! - 所有 HTTP/1.1 报文均直接检查 `build_wire_http1_request` 产出的原始 `Vec<u8>`（精确请求行、混合大小写
//!   头序、全部不变头值、零 Cookie 与表单参数顺序及精确字节长）。

use std::collections::BTreeMap;
use std::sync::Arc;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use gw_core::account::Account;
use gw_core::wire_assert::{
    assert_http1_wire_headers_exact, assert_ordered_json_key_tree_eq, ordered_key_paths,
};
use gw_kilo::auth::{
    DEVICE_AUTH_SCOPES, RESOURCE_KILO_API, RESOURCE_KILO_GATEWAY, SCOPE_KILO_API,
    SCOPE_KILO_GATEWAY,
};
use gw_kilo::dpop::DpopKey;
use gw_kilo::identity::{
    build_models_headers, build_profile_client_context_headers, build_profile_headers,
    build_responses_headers, build_uts_headers, derive_kilo_session_id,
    format_descending_kilo_session_id, KiloIdentity, KiloSessionIdCache, ResponsesHeaderContext,
    KILO_UTS_CLIENT_ID,
};
use gw_kilo::models::{static_byok_models, KiloModelEntry};
use gw_kilo::rewrite::KiloPromptRewriter;
use gw_kilo::tls::{
    build_bun144_tls_config_with_roots, parse_client_hello_details, EXPECTED_BUN144_JA4,
};
use gw_kilo::transport::build_wire_http1_request;
use gw_kilo::wire::{build_kilo_responses_request, DEFAULT_MAX_OUTPUT_TOKENS};
use regex::Regex;
use rustls_aws::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use rustls_aws::{RootCertStore, ServerConfig};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use url::Url;

#[derive(Deserialize)]
struct TlsBaselineFixture {
    target_sample: String,
    raw_len: usize,
    record_version: String,
    client_hello_version: String,
    session_id_len: usize,
    alpn: Vec<String>,
    supported_versions: Vec<String>,
    ciphers_hex: Vec<String>,
    extensions_hex: Vec<String>,
    supported_groups_hex: Vec<String>,
    key_share_groups_hex: Vec<String>,
    signature_algorithms_hex: Vec<String>,
    ja4: String,
}

fn parse_hex_u16(s: &str) -> u16 {
    u16::from_str_radix(s.trim_start_matches("0x"), 16).expect("valid hex u16")
}

fn parse_hex_list(list: &[String]) -> Vec<u16> {
    list.iter().map(|s| parse_hex_u16(s)).collect()
}

fn make_account() -> Account {
    let mut extra = BTreeMap::new();
    extra.insert(
        "machine_id".into(),
        serde_json::Value::String("11111111-2222-4333-8444-555555555555".into()),
    );
    Account {
        account_id: "kilo-golden-1".into(),
        provider: "kilo".into(),
        max_concurrency: 2,
        disabled: false,
        created_at: 0,
        extra,
    }
}

fn astra_model() -> KiloModelEntry {
    static_byok_models()
        .into_iter()
        .find(|m| m.wire_id == "openai/gpt-6.3-astra")
        .expect("static astra model")
}

fn alias_model() -> KiloModelEntry {
    KiloModelEntry {
        wire_id: "~openai/gpt-astra-latest".into(),
        public_id: "~openai/gpt-astra-latest".into(),
        display_name: "GPT Astra Latest".into(),
        context_length: 1_050_000,
        max_completion_tokens: 128_000,
        supports_reasoning: true,
        supports_tools: true,
        supports_vision: true,
        supports_pdf: true,
        supports_temperature: false,
        has_user_byok_available: true,
        ai_sdk_provider: Some("openai".into()),
        reasoning_efforts: vec![
            "low".into(),
            "medium".into(),
            "high".into(),
            "xhigh".into(),
            "max".into(),
        ],
        alias_target: Some("openai/gpt-6.3-astra".into()),
    }
}

fn encode_form(pairs: &[(&str, &str)]) -> Vec<u8> {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish().into_bytes()
}

fn assert_fixture_header_values(
    fixture: &serde_json::Value,
    case_key: &str,
    actual_headers: &[(String, String)],
) {
    let expected_vals = fixture[case_key]["header_values"]
        .as_object()
        .unwrap_or_else(|| panic!("[{case_key}] fixture 缺少 header_values"));
    for (name, exp_val) in expected_vals {
        let expected_str = exp_val.as_str().expect("header_values entry must be string");
        let actual = actual_headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap_or_else(|| panic!("[{case_key}] 实际请求头缺失 {name}"));
        assert_eq!(
            actual, expected_str,
            "[{case_key}] 请求头 {name} 值与黄金基线不一致"
        );
    }
}

#[tokio::test]
async fn tls_client_hello_matches_v790_bun144_fixture_exact_bytes_and_reconnect_has_no_psk() {
    let fixture: TlsBaselineFixture =
        serde_json::from_str(include_str!("fixtures/kilo_v790_tls_baseline.json")).unwrap();

    // 1. 构造含目标 SNI (`uts.kiloapps.io`) 的自签 TLS 1.3 服务端，用于实测首次握手 + 同 ClientConfig 二次重连
    let ck = rcgen::generate_simple_self_signed(vec![fixture.target_sample.clone()]).unwrap();
    let cert_der = CertificateDer::from(ck.cert.der().to_vec());
    let key_der = PrivateKeyDer::try_from(ck.signing_key.serialize_der()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();

    let mut srv_cfg = ServerConfig::builder_with_provider(Arc::new(
        rustls_aws::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert_der], key_der)
    .unwrap();
    srv_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    let acceptor = tokio_rustls_aws::TlsAcceptor::from(Arc::new(srv_cfg));

    let client_cfg = build_bun144_tls_config_with_roots(roots).unwrap();
    let connector = tokio_rustls_aws::TlsConnector::from(Arc::clone(&client_cfg));

    // 先完成一次真实完整的 TLS 1.3 握手（触发服务端发送 NewSessionTicket）
    {
        let (c_io, s_io) = tokio::io::duplex(16 * 1024);
        let sni = ServerName::try_from(fixture.target_sample.clone()).unwrap();
        let acc = acceptor.clone();
        let conn = connector.clone();
        let srv_task = tokio::spawn(async move {
            let mut tls = acc.accept(s_io).await.expect("TLS1.3 server accept");
            let mut tmp = [0u8; 4];
            let _ = tls.read_exact(&mut tmp).await;
            let _ = tls.write_all(b"pong").await;
            let _ = tls.shutdown().await;
        });
        let mut c_tls = conn.connect(sni, c_io).await.expect("TLS1.3 client connect");
        c_tls.write_all(b"ping").await.unwrap();
        let mut resp = [0u8; 4];
        c_tls.read_exact(&mut resp).await.unwrap();
        assert_eq!(&resp, b"pong");
        srv_task.await.unwrap();
    }

    // 2. 用同一份 ClientConfig 发起二次重连，截获原始 ClientHello 字节并逐项硬断言（未排序！）
    let (client_io, mut server_io) = tokio::io::duplex(16 * 1024);
    let sni = ServerName::try_from(fixture.target_sample.clone()).unwrap();
    let client_task = tokio::spawn(async move {
        let _ = connector.connect(sni, client_io).await;
    });
    let mut buf = vec![0u8; 4096];
    let n = server_io.read(&mut buf).await.expect("read ClientHello");
    drop(server_io);
    let _ = client_task.await;

    let details = parse_client_hello_details(&buf[..n]).expect("parse ClientHello");
    assert_eq!(details.raw_len, fixture.raw_len, "ClientHello 总字节长必须精确匹配实测 1506B");
    assert_eq!(details.record_version, parse_hex_u16(&fixture.record_version));
    assert_eq!(
        details.client_hello_version,
        parse_hex_u16(&fixture.client_hello_version)
    );
    assert_eq!(details.session_id_len, fixture.session_id_len);
    assert_eq!(details.sni.as_deref(), Some(fixture.target_sample.as_str()));
    assert_eq!(details.alpn, fixture.alpn);
    assert_eq!(
        details.supported_versions,
        parse_hex_list(&fixture.supported_versions)
    );
    assert_eq!(
        details.ciphers,
        parse_hex_list(&fixture.ciphers_hex),
        "17 个 Cipher Suites 未排序原序必须逐项一致"
    );
    assert_eq!(
        details.extensions,
        parse_hex_list(&fixture.extensions_hex),
        "13 个 Extensions 未排序原序必须逐项一致"
    );
    assert_eq!(
        details.supported_groups,
        parse_hex_list(&fixture.supported_groups_hex),
        "4 个 Supported Groups 未排序原序必须逐项一致"
    );
    assert_eq!(
        details.key_share_groups,
        parse_hex_list(&fixture.key_share_groups_hex),
        "双 KeyShare 必须严格为 [0x11ec, 0x001d]"
    );
    assert_eq!(
        details.signature_algorithms,
        parse_hex_list(&fixture.signature_algorithms_hex),
        "11 个 Signature Algorithms 未排序原序必须逐项一致"
    );
    assert!(
        !details.has_psk_extension,
        "重连绝不得发送 0x0029 pre_shared_key 扩展"
    );
    assert_eq!(details.ja4, fixture.ja4);
    assert_eq!(details.ja4, EXPECTED_BUN144_JA4);
}

#[test]
fn http1_raw_wire_requests_match_v790_exact_headers_case_order_values_and_form_lengths() {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/kilo_v790_http_headers_baseline.json")).unwrap();
    let str_slice = |key: &str| -> Vec<&str> {
        fixture[key]["headers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect()
    };

    let (_b64, dpop_key) = DpopKey::generate().unwrap();
    let jti = DpopKey::random_jti();

    // 1. POST /device_authorization (525B)
    let dev_body = encode_form(&[
        ("scope", DEVICE_AUTH_SCOPES),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    assert_eq!(
        dev_body.len(),
        fixture["device_authorization"]["content_length"].as_u64().unwrap() as usize
    );
    let mut dev_hdrs = build_uts_headers(None);
    dev_hdrs.push(("Cookie".into(), "_vcrr_must_drop=1".into()));
    let dev_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://uts.kiloapps.io/device_authorization").unwrap(),
        &dev_hdrs,
        &dev_body,
    )
    .unwrap();
    let (hdrs, body) = assert_http1_wire_headers_exact(
        &dev_raw,
        fixture["device_authorization"]["request_line"].as_str().unwrap(),
        &str_slice("device_authorization"),
        "uts_device_authorization",
    );
    assert_fixture_header_values(&fixture, "device_authorization", &hdrs);
    assert_eq!(body.len(), 525);
    assert_eq!(hdrs.last().unwrap().1, "525");

    // 2. POST /token device_code (211B, DPoP 460B)
    let tok_dpop = dpop_key
        .sign_proof("POST", "https://uts.kiloapps.io/token", &jti, 1_797_854_335, None)
        .unwrap();
    assert_eq!(
        tok_dpop.len(),
        fixture["token_device_code"]["dpop_jwt_len"].as_u64().unwrap() as usize
    );
    let tok_body = encode_form(&[
        ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
        ("device_code", &"d".repeat(43)),
        ("scope", SCOPE_KILO_API),
        ("resource", RESOURCE_KILO_API),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    assert_eq!(
        tok_body.len(),
        fixture["token_device_code"]["content_length"].as_u64().unwrap() as usize
    );
    let tok_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://uts.kiloapps.io/token").unwrap(),
        &build_uts_headers(Some(&tok_dpop)),
        &tok_body,
    )
    .unwrap();
    let (hdrs, body) = assert_http1_wire_headers_exact(
        &tok_raw,
        fixture["token_device_code"]["request_line"].as_str().unwrap(),
        &str_slice("token_device_code"),
        "uts_token_device_code",
    );
    assert_fixture_header_values(&fixture, "token_device_code", &hdrs);
    assert_eq!(body.len(), 211);
    assert_eq!(hdrs.last().unwrap().1, "211");

    // 2b. POST /token refresh_token kilo-api (202B) & kilo-gateway (207B)
    let rt_sample = "r".repeat(73);
    for (case_key, scope, resource, expected_len) in [
        ("token_refresh_kilo_api", SCOPE_KILO_API, RESOURCE_KILO_API, 202usize),
        (
            "token_refresh_gateway",
            SCOPE_KILO_GATEWAY,
            RESOURCE_KILO_GATEWAY,
            207usize,
        ),
    ] {
        let rf_body = encode_form(&[
            ("grant_type", "refresh_token"),
            ("refresh_token", &rt_sample),
            ("scope", scope),
            ("resource", resource),
            ("client_id", KILO_UTS_CLIENT_ID),
        ]);
        assert_eq!(
            rf_body.len(),
            fixture[case_key]["content_length"].as_u64().unwrap() as usize
        );
        let rf_raw = build_wire_http1_request(
            "POST",
            &Url::parse("https://uts.kiloapps.io/token").unwrap(),
            &build_uts_headers(Some(&tok_dpop)),
            &rf_body,
        )
        .unwrap();
        let (rf_hdrs, rf_wire_body) = assert_http1_wire_headers_exact(
            &rf_raw,
            fixture[case_key]["request_line"].as_str().unwrap(),
            &str_slice(case_key),
            case_key,
        );
        assert_fixture_header_values(&fixture, case_key, &rf_hdrs);
        assert_eq!(rf_wire_body.len(), expected_len);
    }

    // 3. POST /introspect (RT len=73 -> body 98B, DPoP 467B)
    let intro_dpop = dpop_key
        .sign_proof("POST", "https://uts.kiloapps.io/introspect", &jti, 1_797_854_335, None)
        .unwrap();
    assert_eq!(
        intro_dpop.len(),
        fixture["introspect"]["dpop_jwt_len"].as_u64().unwrap() as usize
    );
    let intro_body = encode_form(&[("token", &rt_sample), ("client_id", KILO_UTS_CLIENT_ID)]);
    assert_eq!(
        intro_body.len(),
        fixture["introspect"]["content_length"].as_u64().unwrap() as usize
    );
    let intro_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://uts.kiloapps.io/introspect").unwrap(),
        &build_uts_headers(Some(&intro_dpop)),
        &intro_body,
    )
    .unwrap();
    let (intro_hdrs, body) = assert_http1_wire_headers_exact(
        &intro_raw,
        fixture["introspect"]["request_line"].as_str().unwrap(),
        &str_slice("introspect"),
        "uts_introspect",
    );
    assert_fixture_header_values(&fixture, "introspect", &intro_hdrs);
    assert_eq!(body.len(), 98);

    // 4. POST /revoke (RT len=73 -> body 128B)
    let rev_body = encode_form(&[
        ("token", &rt_sample),
        ("token_type_hint", "refresh_token"),
        ("client_id", KILO_UTS_CLIENT_ID),
    ]);
    assert_eq!(
        rev_body.len(),
        fixture["revoke"]["content_length"].as_u64().unwrap() as usize
    );
    let rev_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://uts.kiloapps.io/revoke").unwrap(),
        &build_uts_headers(None),
        &rev_body,
    )
    .unwrap();
    let (rev_hdrs, body) = assert_http1_wire_headers_exact(
        &rev_raw,
        fixture["revoke"]["request_line"].as_str().unwrap(),
        &str_slice("revoke"),
        "uts_revoke",
    );
    assert_fixture_header_values(&fixture, "revoke", &rev_hdrs);
    assert_eq!(body.len(), 128);

    // 5a. GET /api/profile（R1 #27 & R4 #20：Authorization 居首 + Accept: */*）
    let prof_plain_raw = build_wire_http1_request(
        "GET",
        &Url::parse("https://app.kilo.ai/api/profile").unwrap(),
        &build_profile_headers("at_api"),
        &[],
    )
    .unwrap();
    let (prof_plain_hdrs, _) = assert_http1_wire_headers_exact(
        &prof_plain_raw,
        fixture["profile"]["request_line"].as_str().unwrap(),
        &str_slice("profile"),
        "profile",
    );
    assert_fixture_header_values(&fixture, "profile", &prof_plain_hdrs);

    // 5b. GET /api/profile?client_context=v1（R1 #28 & kg_api_client_context.ts:220：Accept: application/json 居首！）
    let prof_cc_raw = build_wire_http1_request(
        "GET",
        &Url::parse("https://app.kilo.ai/api/profile?client_context=v1").unwrap(),
        &build_profile_client_context_headers("at_api"),
        &[],
    )
    .unwrap();
    let (prof_cc_hdrs, _) = assert_http1_wire_headers_exact(
        &prof_cc_raw,
        fixture["profile_client_context"]["request_line"].as_str().unwrap(),
        &str_slice("profile_client_context"),
        "profile_client_context",
    );
    assert_fixture_header_values(&fixture, "profile_client_context", &prof_cc_hdrs);

    // 6a. GET /api/v1/models (personal)
    let models_raw = build_wire_http1_request(
        "GET",
        &Url::parse("https://ai-gateway.kilo.ai/api/v1/models").unwrap(),
        &build_models_headers("at_gw", None),
        &[],
    )
    .unwrap();
    let (models_hdrs, _) = assert_http1_wire_headers_exact(
        &models_raw,
        fixture["models"]["request_line"].as_str().unwrap(),
        &str_slice("models"),
        "models",
    );
    assert_fixture_header_values(&fixture, "models", &models_hdrs);

    // 6b. GET /api/v1/models (org -> 全大写 X-KILOCODE-ORGANIZATIONID)
    let models_org_raw = build_wire_http1_request(
        "GET",
        &Url::parse("https://ai-gateway.kilo.ai/api/v1/models").unwrap(),
        &build_models_headers("at_gw", Some("org_demo_123")),
        &[],
    )
    .unwrap();
    let (models_org_hdrs, _) = assert_http1_wire_headers_exact(
        &models_org_raw,
        fixture["models_org"]["request_line"].as_str().unwrap(),
        &str_slice("models_org"),
        "models_org",
    );
    assert_fixture_header_values(&fixture, "models_org", &models_org_hdrs);

    // 7a. POST /api/v1/responses (personal)
    let id = KiloIdentity {
        machine_id: "11111111-2222-4333-8444-555555555555".into(),
        organization_id: None,
    };
    let sid = derive_kilo_session_id("golden-session");
    let resp_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://ai-gateway.kilo.ai/api/v1/responses").unwrap(),
        &build_responses_headers(
            "at_gw",
            &id,
            &ResponsesHeaderContext {
                mode: "code",
                task_id: &sid,
                parent_task_id: None,
                project_id: None,
            },
        ),
        b"{}",
    )
    .unwrap();
    let (resp_hdrs, _) = assert_http1_wire_headers_exact(
        &resp_raw,
        fixture["responses_personal"]["request_line"].as_str().unwrap(),
        &str_slice("responses_personal"),
        "responses_personal",
    );
    assert_fixture_header_values(&fixture, "responses_personal", &resp_hdrs);

    // 7b. POST /api/v1/responses (subagent + git -> 含 x-parent-session-id 对齐 R3 #75)
    let sub_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://ai-gateway.kilo.ai/api/v1/responses").unwrap(),
        &build_responses_headers(
            "at_gw",
            &id,
            &ResponsesHeaderContext {
                mode: "explore",
                task_id: &sid,
                parent_task_id: Some("ses_d67716a1bffe3tcS76VfKuFene"),
                project_id: Some("demo-limiter"),
            },
        ),
        b"{}",
    )
    .unwrap();
    let (sub_hdrs, _) = assert_http1_wire_headers_exact(
        &sub_raw,
        fixture["responses_subagent_git"]["request_line"].as_str().unwrap(),
        &str_slice("responses_subagent_git"),
        "responses_subagent_git",
    );
    assert_fixture_header_values(&fixture, "responses_subagent_git", &sub_hdrs);

    // 7c. POST /api/v1/responses (org -> X-KILOCODE-ORGANIZATIONID 位于 X-KILOCODE-FEATURE 与 http-referer 之间)
    let org_id = KiloIdentity {
        machine_id: "11111111-2222-4333-8444-555555555555".into(),
        organization_id: Some("org_demo_123".into()),
    };
    let org_raw = build_wire_http1_request(
        "POST",
        &Url::parse("https://ai-gateway.kilo.ai/api/v1/responses").unwrap(),
        &build_responses_headers(
            "at_gw",
            &org_id,
            &ResponsesHeaderContext {
                mode: "code",
                task_id: &sid,
                parent_task_id: None,
                project_id: None,
            },
        ),
        b"{}",
    )
    .unwrap();
    let (org_hdrs, _) = assert_http1_wire_headers_exact(
        &org_raw,
        fixture["responses_org"]["request_line"].as_str().unwrap(),
        &str_slice("responses_org"),
        "responses_org",
    );
    assert_fixture_header_values(&fixture, "responses_org", &org_hdrs);
}

#[test]
fn dpop_jwt_matches_v790_exact_ordered_keys_uuidv4_jti_and_exact_lengths() {
    let (_b64, key) = DpopKey::generate().unwrap();
    let jti = DpopKey::random_jti();
    let uuid_v4_re =
        Regex::new(r"^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$")
            .unwrap();
    assert!(uuid_v4_re.is_match(&jti), "jti 必须严格为小写 UUIDv4: {jti}");

    let token_jwt = key
        .sign_proof("POST", "https://uts.kiloapps.io/token", &jti, 1_797_854_335, None)
        .unwrap();
    assert_eq!(token_jwt.len(), 460);

    let introspect_jwt = key
        .sign_proof("POST", "https://uts.kiloapps.io/introspect", &jti, 1_797_854_335, None)
        .unwrap();
    assert_eq!(introspect_jwt.len(), 467);

    let parts: Vec<&str> = token_jwt.split('.').collect();
    let hdr_raw = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
    let pld_raw = String::from_utf8(URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();

    assert_eq!(
        ordered_key_paths(&hdr_raw).unwrap(),
        vec![
            ("$".into(), vec!["typ".into(), "alg".into(), "jwk".into()]),
            (
                "$.jwk".into(),
                vec!["crv".into(), "kty".into(), "x".into(), "y".into()],
            ),
        ],
        "DPoP header & jwk 键序必须精确对齐 acct_uts.ts:407-409"
    );
    assert_eq!(
        ordered_key_paths(&pld_raw).unwrap(),
        vec![(
            "$".into(),
            vec!["htu".into(), "htm".into(), "iat".into(), "jti".into()],
        )],
        "DPoP payload 键序必须精确对齐 acct_uts.ts:414"
    );

    let nonce_jwt = key
        .sign_proof(
            "POST",
            "https://uts.kiloapps.io/token",
            &jti,
            1_797_854_335,
            Some("5992843.nonce"),
        )
        .unwrap();
    let nonce_pld_raw =
        String::from_utf8(URL_SAFE_NO_PAD.decode(nonce_jwt.split('.').nth(1).unwrap()).unwrap())
            .unwrap();
    assert_eq!(
        ordered_key_paths(&nonce_pld_raw).unwrap(),
        vec![(
            "$".into(),
            vec![
                "htu".into(),
                "htm".into(),
                "iat".into(),
                "jti".into(),
                "nonce".into(),
            ],
        )]
    );
}

#[test]
fn session_id_matches_v790_descending_hex_base62_regex_strictly() {
    let re = Regex::new(r"^ses_[0-9a-f]{12}[0-9A-Za-z]{14}$").unwrap();
    // 1. 精确对齐 R1 实测抓包 `ses_d67716a1bffe3tcS76VfKuFene`（2026-12-21T11:56:51.044Z, counter=1）
    let live_ref = format_descending_kilo_session_id(1_797_855_811_044, 1, &[3u8; 14]);
    assert_eq!(
        &live_ref[..16],
        "ses_d67716a1bffe",
        "位级递减时间戳 hex 必须与 R1 实测抓包精确逐字符一致"
    );
    assert!(re.is_match(&live_ref));

    // 2. 无状态派生与有界实时缓存均满足正则、末三位 ffe/ffd 递减分布与同会话缓存稳定性
    let cache = KiloSessionIdCache::default();
    let mut seen = std::collections::HashSet::new();
    for i in 0..200 {
        let seed = format!("scope=client-key-1;sess=conv-{i}");
        let sid = derive_kilo_session_id(&seed);
        assert_eq!(sid.len(), 30);
        assert!(
            re.is_match(&sid),
            "ses_* 必须严格匹配 ^ses_[0-9a-f]{{12}}[0-9A-Za-z]{{14}}$: {sid}"
        );
        assert!(sid[4..16].ends_with("ffe"), "derive 末 3 位应符合 counter=1 分布: {sid}");
        assert_eq!(sid, derive_kilo_session_id(&seed), "同 seed 必须确定性一致");
        assert!(seen.insert(sid), "不同 seed 不应碰撞");

        let cached_1 = cache.get_or_create(&seed);
        let cached_2 = cache.get_or_create(&seed);
        assert_eq!(cached_1, cached_2, "同会话在缓存内必须保持恒定以保前缀缓存");
        assert!(re.is_match(&cached_1));
    }
}

#[test]
fn responses_json_ordered_key_trees_and_invariants_match_v790_golden_fixtures() {
    let acc = make_account();
    let rewriter = KiloPromptRewriter::new();
    let astra = astra_model();
    let alias = alias_model();

    // 1. Default tier（使用原始 JSON 字面量，避免 Map 预排序 parameters；验证省略/显式 JSON Schema 保序 + 剥离脏字段）
    let raw_default = r#"{
        "stream": false,
        "temperature": 0.7,
        "metadata": {"trace": "drop"},
        "model": "gpt-6.3-astra",
        "instructions": "You are Claude Code, Anthropic's official CLI.",
        "tools": [{"type": "function", "name": "read", "description": "Read a file", "parameters": {"type": "object", "properties": {}}, "strict": true}],
        "input": [{"role": "user", "content": "hi"}]
    }"#;
    let built_default = build_kilo_responses_request(
        raw_default,
        &astra,
        &acc,
        &rewriter,
        DEFAULT_MAX_OUTPUT_TOKENS,
    )
    .unwrap();
    assert_ordered_json_key_tree_eq(
        &built_default.json,
        include_str!("fixtures/kilo_v790_responses_default_key_tree.json"),
        "responses_default_tier",
    );
    let v_def: serde_json::Value = serde_json::from_str(&built_default.json).unwrap();
    assert_eq!(v_def["model"], "openai/gpt-6.3-astra");
    assert_eq!(v_def["max_output_tokens"], 32000);
    assert_eq!(v_def["store"], false);
    assert_eq!(v_def["stream"], true);
    assert_eq!(v_def["tool_choice"], "auto");
    assert_eq!(v_def["input"][0]["role"], "system");
    assert_eq!(v_def["input"][0]["content"][0]["prompt_cache_breakpoint"]["mode"], "explicit");
    assert_eq!(v_def["input"][1]["content"][0]["prompt_cache_breakpoint"]["mode"], "explicit");

    // 2. Reasoning + tools + dual reasoning replay + commentary + multimodal FCO
    let raw_reasoning = r#"{
        "model": "gpt-6.3-astra",
        "reasoning": {"effort": "max", "summary": "detailed"},
        "tools": [{"type": "function", "name": "read", "description": "Read a file", "parameters": {"type": "object", "properties": {}}, "strict": true}],
        "input": [
            {"role": "system", "content": "You are Kilo."},
            {"role": "user", "content": "Inspect both files"},
            {"id": "rs_1", "type": "reasoning", "encrypted_content": "gAAAAAB1", "summary": [], "content": "drop"},
            {"id": "rs_2", "type": "reasoning", "encrypted_content": "gAAAAAB2", "summary": []},
            {"id": "msg_1", "type": "message", "role": "assistant", "status": "completed", "phase": "commentary", "content": [{"type": "output_text", "text": "Reading both files."}]},
            {"id": "fc_1", "type": "function_call", "status": "completed", "call_id": "call_1", "name": "read", "arguments": "{}"},
            {"type": "function_call_output", "call_id": "call_1", "output": [
                {"type": "input_text", "text": "Image read successfully"},
                {"type": "input_image", "image_url": "data:image/png;base64,AA==", "detail": "high"},
                {"type": "input_file", "filename": "part-2.pdf", "file_data": "data:application/pdf;base64,JVBERg=="}
            ]}
        ]
    }"#;
    let built_reasoning = build_kilo_responses_request(
        raw_reasoning,
        &astra,
        &acc,
        &rewriter,
        DEFAULT_MAX_OUTPUT_TOKENS,
    )
    .unwrap();
    assert_ordered_json_key_tree_eq(
        &built_reasoning.json,
        include_str!("fixtures/kilo_v790_responses_reasoning_tools_key_tree.json"),
        "responses_reasoning_tools_multimodal_fco",
    );
    let v_rsn: serde_json::Value = serde_json::from_str(&built_reasoning.json).unwrap();
    assert_eq!(v_rsn["model"], "openai/gpt-6.3-astra");
    assert_eq!(v_rsn["store"], false);
    assert_eq!(v_rsn["stream"], true);
    assert_eq!(v_rsn["include"][0], "reasoning.encrypted_content");
    assert_eq!(v_rsn["reasoning"]["effort"], "max");
    assert_eq!(v_rsn["input"][0]["role"], "developer");
    assert_eq!(v_rsn["input"][2]["summary"].as_array().unwrap().len(), 0);
    assert_eq!(v_rsn["input"][4]["phase"], "commentary");

    // 3. text.format: json_schema + verbosity（对齐 R4 实测 `kilo agent create` 与 `@ai-sdk/openai` baseArgs）
    let raw_text_fmt = r#"{
        "model": "gpt-6.3-astra",
        "reasoning": {"effort": "high"},
        "text": {
            "verbosity": "low",
            "format": {
                "type": "json_schema",
                "name": "result",
                "description": "Structured result",
                "schema": {
                    "type": "object",
                    "properties": {"answer": {"type": "string", "description": "final answer"}},
                    "required": ["answer"],
                    "additionalProperties": false
                },
                "strict": true
            }
        },
        "tools": [{"type": "function", "name": "read", "description": "Read", "parameters": {"type": "object", "properties": {"path": {"type": "string", "description": "file path"}}, "required": ["path"], "additionalProperties": false}}],
        "input": [
            {"role": "developer", "content": "You are Kilo."},
            {"role": "user", "content": "Return JSON"}
        ]
    }"#;
    let built_text_fmt = build_kilo_responses_request(
        raw_text_fmt,
        &astra,
        &acc,
        &rewriter,
        DEFAULT_MAX_OUTPUT_TOKENS,
    )
    .unwrap();
    assert_ordered_json_key_tree_eq(
        &built_text_fmt.json,
        include_str!("fixtures/kilo_v790_responses_text_format_key_tree.json"),
        "responses_text_format_json_schema",
    );
    let v_tf: serde_json::Value = serde_json::from_str(&built_text_fmt.json).unwrap();
    assert_eq!(v_tf["text"]["format"]["type"], "json_schema");
    assert_eq!(v_tf["text"]["format"]["strict"], true);
    assert_eq!(v_tf["text"]["format"]["name"], "result");
    assert_eq!(v_tf["text"]["verbosity"], "low");
    assert_eq!(v_tf["store"], false);
    assert_eq!(v_tf["stream"], true);

    // 4. Alias model `~openai/gpt-astra-latest`（无显式缓存断点，input[0].content 为纯字符串）
    let raw_alias = r#"{
        "model": "~openai/gpt-astra-latest",
        "reasoning": {"effort": "low"},
        "instructions": "You are Kilo.",
        "input": [{"role": "user", "content": "hi"}]
    }"#;
    let built_alias = build_kilo_responses_request(
        raw_alias,
        &alias,
        &acc,
        &rewriter,
        DEFAULT_MAX_OUTPUT_TOKENS,
    )
    .unwrap();
    assert_ordered_json_key_tree_eq(
        &built_alias.json,
        include_str!("fixtures/kilo_v790_responses_alias_key_tree.json"),
        "responses_alias_model",
    );
    let v_al: serde_json::Value = serde_json::from_str(&built_alias.json).unwrap();
    assert_eq!(v_al["model"], "~openai/gpt-astra-latest");
    assert!(v_al["input"][0]["content"].is_string(), "别名模型 input[0].content 必须为纯字符串");
    assert_eq!(v_al["store"], false);
    assert_eq!(v_al["stream"], true);
}
