//! `gw-kilo` —— Kilo Gateway (OpenAI Sign in with ChatGPT / BYOK) 上游 Provider。
//!
//! 严格对齐官方预编译 `Kilo-Org/kilocode v7.9.0`（内嵌 Bun 1.4.4）三轮 362 次实测抓包基线：
//! - **TLS / HTTP 栈**：纯 Rust `rustls-aws` + `aws-lc-rs` 后量子栈，`Bun 1.4.4 BoringSSL` 精确 `ClientHelloProfile`
//!   （`JA4 = t13d1713h1_5b57614c22b0_7f527383e249`，仅 `http/1.1` ALPN），精确混合大小写头序与零 Cookie；
//! - **认证**：UTS OAuth2 Device Code + 持久化 ES256 DPoP + 30 天不轮换 `kilo_rt_*` + 600s EdDSA `at+jwt`
//!   （按受众隔离 `kilo-gateway` / `kilo-api`，`60..=150s` 确定性抖动提前刷新，兼容 `400 use_dpop_nonce` 重试）；
//! - **出站强类型白名单**：`KiloResponsesRequest` 显式重建全部顶层与嵌套字段，分级剥离/400拒绝脏输入，
//!   自动拆分多模态 `function_call_output` 并保留多段 `reasoning` 与 `assistant.phase`；
//! - **反检测报文规整**：覆盖 `Kilo-Org/cloud/system-prompt-kind.ts` 全部 16 类竞品客户端，
//!   复用 `gw-core::normalize` 与 `gw-core::envnorm`，纯函数确定性幂等；
//! - **三层 fail-closed `ProtocolGuard`**：单号 BYOK/cost 止血 + 模型漂移双号确认 + 全通道滑窗双号双请求确认。

pub mod auth;
pub mod codex_bridge;
pub mod compression;
pub mod dpop;
pub mod guard;
pub mod identity;
pub mod models;
pub mod provider;
pub mod rewrite;
pub mod stream;
pub mod tls;
pub mod transport;
pub mod wire;

pub use provider::{KiloEndpoints, KiloProvider, WorkerEgress};
