//! 多模态附件的通用处理,kiro / cursor 共用(与上游协议无关,只操作 Anthropic 请求体 JSON)。
//!
//! - [`image`]:图片压缩(长边 / 总像素上限 + 必要时重编码,解压炸弹护栏,跨轮记忆)。
//!   2026-11-11 从 gw-kiro 原样搬来,kiro 行为不变。
//! - [`media_cap`]:单请求图片 + 文档总数封顶(超限从最老的历史按步长剔除并留说明)。

pub mod image;
pub mod media_cap;
