//! 图片 / 文档附件。
//!
//! 下游的 Anthropic `image` / `document` 块在报文整理时取出来，原位置换成稳定的占位文字
//! （带内容哈希的文件名，每轮相同 → 会话哈希不变）；发这一轮时再把属于本轮的媒体挂到
//! `user_message.attachments[]`。
//!
//! 官方桌面客户端云模式的流程（11-27 静态核对 nook-auth.js / startup bundle）：
//! 1. `POST {tenant}/integration/quick-work/upload-attachment?name=&contentType=&contentLength=`
//!    原始字节 → `{attachmentId}`；
//! 2. 轮询 `GET {tenant}/integration/quick-work/attachment-dlp-status?attachmentId=` 直到
//!    `dlpJobStatus` ∈ COMPLETED/SKIPPED/NOT_APPLICABLE，`policyAction` 为 ALLOW 才放行；
//! 3. invokeAgent `POST files/upload/<thread_id>` `{attachmentId}` → 返回会话工作区路径；
//! 4. 消息里引用 `{type,name,size,mimeType,path,attachmentId,contentSha256}`。
//!
//! 另一种是官方未带外时的写法：`data` 填 data URL（`inline` 模式，按号 `extra.quick_media_mode`
//! 切换，缺省 `upload`）。

use std::sync::Arc;
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use gw_core::account::Account;
use gw_core::error::{UpstreamError, UpstreamErrorKind};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::config::{QuickAccount, QuickConfig};

/// 官方桌面 composer：图片 20 MiB、其他文件 95 MiB。
const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
const MAX_FILE_BYTES: usize = 95 * 1024 * 1024;
/// 公开文档：一次最多 20 个附件。
pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 20;
const DLP_POLL_INTERVAL: Duration = Duration::from_millis(1500);
const DLP_MAX_POLLS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaMode {
    /// 带外上传（官方云模式主路径）。
    Upload,
    /// data URL 内联。
    Inline,
    /// 不传媒体，只留占位文字。
    Off,
}

impl MediaMode {
    pub fn for_account(account: &Account) -> Self {
        match account.extra_str("quick_media_mode").map(str::trim) {
            Some("inline") => Self::Inline,
            Some("off") => Self::Off,
            _ => Self::Upload,
        }
    }
}

#[derive(Debug, Clone)]
pub struct MediaItem {
    /// 所在消息在（整理后）messages 里的下标。
    pub message_index: usize,
    pub sha256: String,
    pub name: String,
    pub mime: String,
    pub is_image: bool,
    pub bytes: Arc<Vec<u8>>,
}

impl MediaItem {
    pub fn kind(&self) -> &'static str {
        if self.is_image {
            "image"
        } else {
            "file"
        }
    }

    pub fn inline_attachment(&self) -> Value {
        json!({
            "type": self.kind(),
            "name": self.name,
            "size": self.bytes.len(),
            "mimeType": self.mime,
            "data": format!("data:{};base64,{}", self.mime, BASE64.encode(self.bytes.as_slice())),
        })
    }

    pub fn uploaded_attachment(&self, attachment_id: &str, path: &str) -> Value {
        json!({
            "type": self.kind(),
            "name": self.name,
            "size": self.bytes.len(),
            "mimeType": self.mime,
            "path": path,
            "attachmentId": attachment_id,
            "contentSha256": self.sha256,
        })
    }
}

/// 把一个块换成占位文字；是可传的媒体就返回取出的内容。
pub fn take_media_block(block: &mut Value, message_index: usize) -> Option<Option<MediaItem>> {
    let kind = block.get("type").and_then(Value::as_str)?;
    if kind != "image" && kind != "document" {
        return None;
    }
    let is_image = kind == "image";
    let source = block.get("source").cloned().unwrap_or(Value::Null);
    // 纯文本文档直接内联成文字，不必走附件。
    if !is_image && source.get("type").and_then(Value::as_str) == Some("text") {
        let text = source.get("data").and_then(Value::as_str).unwrap_or_default();
        *block = json!({"type": "text", "text": text});
        return Some(None);
    }
    let decoded = (source.get("type").and_then(Value::as_str) == Some("base64"))
        .then(|| source.get("data").and_then(Value::as_str))
        .flatten()
        .and_then(|data| BASE64.decode(data.trim()).ok())
        .filter(|bytes| !bytes.is_empty());
    let label = if is_image { "image" } else { "document" };
    let Some(bytes) = decoded else {
        *block = json!({"type": "text", "text": format!("[{label} omitted: only inline base64 {label}s are supported]")});
        return Some(None);
    };
    let limit = if is_image { MAX_IMAGE_BYTES } else { MAX_FILE_BYTES };
    if bytes.len() > limit {
        *block = json!({"type": "text", "text": format!("[{label} omitted: {} bytes exceeds the {} MiB limit]", bytes.len(), limit / 1024 / 1024)});
        return Some(None);
    }
    let mime = source
        .get("media_type")
        .and_then(Value::as_str)
        .filter(|mime| !mime.is_empty() && mime.len() <= 100 && !mime.contains(['\r', '\n', ';']))
        .unwrap_or(if is_image { "image/png" } else { "application/pdf" })
        .to_owned();
    let sha256 = hex(&Sha256::digest(&bytes));
    let name = format!("{label}-{}.{}", &sha256[..12], extension(&mime));
    *block = json!({"type": "text", "text": format!("[Attached {label}: {name}]")});
    Some(Some(MediaItem {
        message_index,
        sha256,
        name,
        mime,
        is_image,
        bytes: Arc::new(bytes),
    }))
}

fn extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/png" => "png",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        "text/csv" => "csv",
        _ => "bin",
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 本轮要挂的媒体：`from` 之后的消息里的，按内容去重（保留最后一次出现的位置），
/// 超过单条上限时保留最近的。
pub fn select_for_turn(media: &[MediaItem], from: usize) -> (Vec<MediaItem>, usize) {
    let mut picked: Vec<MediaItem> = Vec::new();
    for item in media.iter().filter(|item| item.message_index >= from) {
        picked.retain(|existing| existing.sha256 != item.sha256);
        picked.push(item.clone());
    }
    let dropped = picked.len().saturating_sub(MAX_ATTACHMENTS_PER_MESSAGE);
    (picked.split_off(dropped), dropped)
}

/// 上传 → 等 DLP → 绑定到会话，返回消息里要引用的附件条目。
pub async fn upload_and_deliver(
    account: &Account,
    config: &QuickConfig,
    thread_id: &str,
    item: &MediaItem,
) -> Result<Value, UpstreamError> {
    let attachment_id = upload(account, config, item).await?;
    wait_dlp(account, config, &attachment_id).await?;
    let path = deliver(account, config, thread_id, &attachment_id).await?;
    Ok(item.uploaded_attachment(&attachment_id, &path))
}

async fn upload(
    account: &Account,
    config: &QuickConfig,
    item: &MediaItem,
) -> Result<String, UpstreamError> {
    let quick = QuickAccount::parse(account)?;
    let http = config.http_for_account(account)?;
    let response = http
        .post(format!(
            "{}/integration/quick-work/upload-attachment",
            quick.tenant_url
        ))
        .query(&[
            ("name", item.name.as_str()),
            ("contentType", item.mime.as_str()),
            ("contentLength", &item.bytes.len().to_string()),
        ])
        .bearer_auth(quick.access_token)
        .header("Content-Type", "application/octet-stream")
        .header("x-amzn-qs-internal-trace-id", uuid::Uuid::new_v4().to_string())
        .body(item.bytes.as_slice().to_vec())
        .send()
        .await
        .map_err(|error| UpstreamError::network(format!("quick 附件上传失败：{error}")))?;
    let value = json_or_status(response, "附件上传").await?;
    value
        .get("attachmentId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| server_error("quick 附件上传没有返回 attachmentId"))
}

async fn wait_dlp(
    account: &Account,
    config: &QuickConfig,
    attachment_id: &str,
) -> Result<(), UpstreamError> {
    let quick = QuickAccount::parse(account)?;
    let http = config.http_for_account(account)?;
    for _ in 0..DLP_MAX_POLLS {
        let response = http
            .get(format!(
                "{}/integration/quick-work/attachment-dlp-status",
                quick.tenant_url
            ))
            .query(&[("attachmentId", attachment_id)])
            .bearer_auth(quick.access_token)
            .header("x-amzn-qs-internal-trace-id", uuid::Uuid::new_v4().to_string())
            .send()
            .await
            .map_err(|error| UpstreamError::network(format!("quick 附件检查查询失败：{error}")))?;
        let value = json_or_status(response, "附件检查查询").await?;
        match dlp_verdict(&value)? {
            Some(()) => return Ok(()),
            None => tokio::time::sleep(DLP_POLL_INTERVAL).await,
        }
    }
    Err(UpstreamError::new(
        UpstreamErrorKind::ServerError,
        "quick 附件内容检查超时",
    ))
}

/// `Some(())` = 放行；`None` = 还在扫；Err = 被拦或扫描失败。
pub fn dlp_verdict(value: &Value) -> Result<Option<()>, UpstreamError> {
    let status = value
        .get("dlpJobStatus")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_uppercase();
    match status.as_str() {
        "" => Err(server_error("quick 附件检查回包缺少 dlpJobStatus")),
        "COMPLETED" | "SKIPPED" | "NOT_APPLICABLE" => {
            let action = value
                .get("policyAction")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_ascii_uppercase();
            match action.as_str() {
                "ALLOW" => Ok(Some(())),
                // 官方客户端会弹窗让用户确认后照发；网关无人可问，按确认处理并记日志。
                "WARN" => {
                    tracing::warn!("quick 附件内容检查给出 WARN，按官方「确认后发送」处理");
                    Ok(Some(()))
                }
                _ => Err(UpstreamError::bad_request_visible(
                    "附件被 Quick 的数据防泄漏策略拦截，无法发送",
                )),
            }
        }
        "FAILED" | "ERROR" => Err(server_error("quick 附件内容检查失败")),
        _ => Ok(None),
    }
}

async fn deliver(
    account: &Account,
    config: &QuickConfig,
    thread_id: &str,
    attachment_id: &str,
) -> Result<String, UpstreamError> {
    let value = crate::memory::invoke(
        account,
        config,
        "POST",
        &format!("files/upload/{thread_id}"),
        json!({"attachmentId": attachment_id}),
    )
    .await
    .map_err(|error| {
        UpstreamError::new(error.kind, format!("quick 附件绑定会话失败：{}", error.message))
    })?;
    delivered_path(&value).ok_or_else(|| server_error("quick 附件绑定会话没有返回路径"))
}

pub fn delivered_path(value: &Value) -> Option<String> {
    value
        .get("path")
        .or_else(|| value.pointer("/files/0/path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
}

async fn json_or_status(response: reqwest::Response, what: &str) -> Result<Value, UpstreamError> {
    let status = response.status().as_u16();
    if status != 200 {
        let kind = match status {
            401 | 403 => UpstreamErrorKind::TokenInvalid,
            429 => UpstreamErrorKind::RateLimited,
            400 | 413 | 415 => UpstreamErrorKind::BadRequest,
            status if status >= 500 => UpstreamErrorKind::ServerError,
            _ => UpstreamErrorKind::Other,
        };
        let error_type = response
            .headers()
            .get("x-amzn-errortype")
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .chars()
            .take(80)
            .collect::<String>();
        return Err(UpstreamError::new(kind, format!("quick {what} HTTP {status} {error_type}"))
            .with_status(status));
    }
    response
        .json()
        .await
        .map_err(|error| server_error(&format!("quick {what}响应不是合法 JSON：{error}")))
}

fn server_error(message: &str) -> UpstreamError {
    UpstreamError::new(UpstreamErrorKind::ServerError, message.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_block(data: &[u8]) -> Value {
        json!({"type":"image","source":{"type":"base64","media_type":"image/png","data":BASE64.encode(data)}})
    }

    #[test]
    fn 图片取出后换成稳定占位() {
        let mut first = png_block(b"abc");
        let mut second = png_block(b"abc");
        let item = take_media_block(&mut first, 2).unwrap().unwrap();
        take_media_block(&mut second, 2);
        assert_eq!(first, second, "同一张图的占位每轮一致");
        assert_eq!(item.message_index, 2);
        assert!(item.is_image);
        assert_eq!(item.mime, "image/png");
        assert!(item.name.starts_with("image-") && item.name.ends_with(".png"));
        assert_eq!(first["text"], format!("[Attached image: {}]", item.name));
        assert_eq!(item.uploaded_attachment("a1", "/w/x.png")["contentSha256"], item.sha256);
        assert!(item.inline_attachment()["data"].as_str().unwrap().starts_with("data:image/png;base64,"));
    }

    #[test]
    fn 文本文档内联url图片给说明() {
        let mut doc = json!({"type":"document","source":{"type":"text","media_type":"text/plain","data":"hello"}});
        assert!(take_media_block(&mut doc, 0).unwrap().is_none());
        assert_eq!(doc, json!({"type":"text","text":"hello"}));
        let mut url = json!({"type":"image","source":{"type":"url","url":"https://x/y.png"}});
        assert!(take_media_block(&mut url, 0).unwrap().is_none());
        assert!(url["text"].as_str().unwrap().contains("omitted"));
        let mut text = json!({"type":"text","text":"x"});
        assert!(take_media_block(&mut text, 0).is_none());
    }

    #[test]
    fn pdf按文件类型挂() {
        let mut doc = json!({"type":"document","source":{"type":"base64","media_type":"application/pdf","data":BASE64.encode(b"%PDF-1.4")}});
        let item = take_media_block(&mut doc, 0).unwrap().unwrap();
        assert_eq!(item.kind(), "file");
        assert!(item.name.ends_with(".pdf"));
    }

    #[test]
    fn 本轮选取按位置去重并封顶() {
        let mut items = Vec::new();
        for (index, data) in [(0, b"a"), (1, b"b"), (2, b"a")] {
            items.push(take_media_block(&mut png_block(data), index).unwrap().unwrap());
        }
        let (picked, dropped) = select_for_turn(&items, 1);
        assert_eq!(dropped, 0);
        assert_eq!(picked.len(), 2);
        assert_eq!(picked[1].message_index, 2);
        let many: Vec<_> = (0..25u8)
            .map(|i| take_media_block(&mut png_block(&[i]), i as usize).unwrap().unwrap())
            .collect();
        let (picked, dropped) = select_for_turn(&many, 0);
        assert_eq!((picked.len(), dropped), (MAX_ATTACHMENTS_PER_MESSAGE, 5));
        assert_eq!(picked.last().unwrap().message_index, 24);
    }

    #[test]
    fn dlp判定() {
        assert!(dlp_verdict(&json!({"dlpJobStatus":"IN_PROGRESS"})).unwrap().is_none());
        assert!(dlp_verdict(&json!({"dlpJobStatus":"COMPLETED","policyAction":"ALLOW"})).unwrap().is_some());
        assert!(dlp_verdict(&json!({"dlpJobStatus":"SKIPPED","policyAction":"Allow"})).unwrap().is_some());
        assert!(dlp_verdict(&json!({"dlpJobStatus":"COMPLETED","policyAction":"BLOCK"})).is_err());
        assert!(dlp_verdict(&json!({"dlpJobStatus":"FAILED"})).is_err());
        assert!(dlp_verdict(&json!({})).is_err());
        assert_eq!(delivered_path(&json!({"files":[{"path":"/w/a.png"}]})).as_deref(), Some("/w/a.png"));
    }
}
