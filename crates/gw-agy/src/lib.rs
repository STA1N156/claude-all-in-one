//! `gw-agy` —— Google Antigravity (`agy acp`) 多进程反代 Provider。
//!
//! ## 架构要点
//!
//! - **温热常驻子进程(`acp`)**:一账号一常驻 `agy acp` 守护进程,通过 JSON-RPC 2.0 多路复用会话,
//!   会话创建延迟从冷启动 `4.6s` 降至 `4.5ms`,原生享有官方 Go 二进制的 TLS 指纹与 OAuth 刷新。
//! - **内存级无头钥匙串(`keyring_stub`)**:纯 Rust 实现 Unix Socket D-Bus `org.freedesktop.secrets`,
//!   按账号隔离凭据读写并实时捕获刷新后的 OAuth 令牌落库 SQLite。
//! - **回环 Streamable-HTTP MCP + 挂流续跑(`mcp_bridge`)**:把客户端工具注册为 Gemini 原生
//!   `FunctionDeclaration`,工具调用时挂起 `POST /mcp` 等待客户端回传 `tool_result`,零字节重传历史。
//! - **上下文翻译与硬权限闸门(`context` + `builtin_xlate`)**:剥离滚动 `cch=` 计费头、四路路由
//!   `system` 消息、有状态增量续轮 + 分叉折叠重铺、拦截拒绝所有宿主机内置工具并翻译为客户端工具。

pub mod acp;
pub mod builtin_xlate;
pub mod cache_sim;
pub(crate) mod cli_refresh;
pub mod context;
pub mod ctx_calib;
pub mod import;
pub mod keyring_stub;
pub mod mcp_bridge;
pub(crate) mod pace;
pub mod models;
pub mod prompt_rewrite;
pub mod prompt_suspect;
pub mod provider;
pub mod quota;
pub mod realign;
pub mod sandbox;
pub mod session_diag;
pub mod compaction;
pub mod fold_parts;
pub mod wire_sig;

pub use provider::{AgyProvider, AGY_ACCOUNT_SCHEMA};
