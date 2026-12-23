//! Codex 上游的固定设备身份与 Responses 请求改写。

pub mod analytics;
pub mod auth;
pub mod companion;
pub mod config;
pub mod diag;
pub mod guard;
pub mod identity;
pub mod import;
mod json_patch;
pub mod native_body;
pub mod oauth;
pub mod provider;
pub mod quota;
pub mod reset_credit;
mod raw_json;
pub mod rewrite;
pub mod translator;
pub mod transport;
pub mod vendor;

pub use identity::{
    CodexAccountClientModeOverride, CodexClientMode, CodexClientModePolicy, CodexIdentity,
};
pub use rewrite::{encode_http_body, rewrite, RewrittenRequest, TargetTransport};
