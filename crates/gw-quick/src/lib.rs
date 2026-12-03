//! Amazon Quick 的实验性 Anthropic Messages 上游。
//!
//! 仅支持实测过的 social/AIDP 传输。上游按 thread_id 保存历史，网关只记「已确认到
//! 第几条消息 + 上一轮实际下发了什么」，每轮只发增量。工具缺省走纯文本协议
//! （`text_tools`：网关自己解析 `<client_tool_call>`，不需要 outpost/MCP 注册）；
//! 账号 `extra.quick_tool_mode="mcp"` 时走旧的官方 MCP 预注册映射。文本模式下图片/PDF 作为附件随轮上传（`media`）。
//!
//! 注意：记忆闸会**写**上游（关记忆开关、清空记忆条目），后台配额复查也会触发它。

pub mod auth;
pub mod clients;
pub mod codec;
pub mod config;
pub mod convert;
pub mod frame_fit;
pub mod import;
pub mod media;
pub mod memory;
pub mod models;
pub mod provider;
pub mod session_map;
pub mod stream;
pub mod text_session;
pub mod text_tools;
pub mod tools;
pub mod transport;
pub mod usage;

pub use provider::QuickProvider;
