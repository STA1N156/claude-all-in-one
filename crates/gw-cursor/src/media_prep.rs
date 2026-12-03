//! 请求一进来先做的附件处理:单请求附件总数封顶 + 图片压缩。与 kiro 同一套(见 `gw-media`)。
//!
//! 2026-11-11 前 cursor 线对图片只有体积闸(单个 12MB / 合计 24MB,见 `chat::media`),
//! 不压缩、不限张数。截图型会话每轮把全部图片原样重发,自造历史重建时再整段交一遍
//! (图片在 blob 里按十六进制存,体积再翻倍);生产见过单请求 119 张图、22MB 的历史,
//! 图越多越慢、越容易卡死。现在:
//! 1. 封顶:图片 + 文档超过 [`gw_media::media_cap::DEFAULT_MAX_MEDIA`] 个时,从最老的历史按
//!    步长剔除、原位留说明(最后一条消息不动);
//! 2. 压缩:长边 / 总像素超限的图等比缩小,大文件重编码(参数与 kiro 共用热设置 `image_*`,
//!    由 provider 实例持有,见 `CursorProvider::image_cfg`)。
//!
//! 必须在派生会话指纹、收集附件、自造历史之前做:下游各路径(折叠、重建、续跑)看到的都是
//! 处理后的同一份请求。压缩有跨轮记忆、结果确定,同一张图每轮字节一致,不打断上游前缀缓存。

use gw_core::config::ImageConfig;
use serde_json::Value;

/// 封顶 + 压缩。任何一步失败都不阻断请求(压缩失败回退原图)。
pub(crate) async fn prepare(body: &mut Value, account: &str, image_cfg: &ImageConfig) {
    let r = gw_media::media_cap::cap_body_media(
        body,
        gw_media::media_cap::DEFAULT_MAX_MEDIA,
        gw_media::media_cap::DEFAULT_SHED_STEP,
    );
    if r.dropped() > 0 {
        tracing::warn!(
            account,
            total = r.total,
            dropped_images = r.dropped_images,
            dropped_documents = r.dropped_documents,
            limit = gw_media::media_cap::DEFAULT_MAX_MEDIA,
            "cursor:单请求附件超上限,已从最老的历史按步长剔除并留说明"
        );
    }
    gw_media::image::compress_body_images(body, image_cfg).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn no_compress() -> ImageConfig {
        ImageConfig { enabled: false, ..ImageConfig::default() }
    }

    #[test]
    fn 热设置只覆盖出现的键_超大值饱和不回绕() {
        let mut c = ImageConfig::default();
        gw_media::image::apply_settings(&mut c, &json!({"image_max_long_edge": 2000, "image_max_pixels_single": 3_750_000}));
        assert_eq!((c.max_long_edge, c.max_pixels_single), (2000, 3_750_000));
        gw_media::image::apply_settings(&mut c, &json!({"image_enabled": false, "image_max_pixels_multi": 5_000_000_000u64}));
        assert!(!c.enabled);
        assert_eq!(c.max_long_edge, 2000, "缺键沿用当前值");
        assert_eq!(c.max_pixels_multi, u32::MAX, "超范围饱和,不回绕成 7 亿");
    }

    /// 请求进来先封顶:130 张图 → 剔最老的 40 张(超 30,按步长 20 取整),当轮不动。
    #[tokio::test]
    async fn 超上限的附件在请求入口就被封顶() {
        let img = json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}});
        let mut msgs = Vec::new();
        for _ in 0..64 {
            msgs.push(json!({"role": "user", "content": [img.clone(), img.clone()]}));
            msgs.push(json!({"role": "assistant", "content": "ok"}));
        }
        msgs.push(json!({"role": "user", "content": [img.clone(), img.clone(), {"type": "text", "text": "看"}]}));
        let mut body = json!({"messages": msgs});
        prepare(&mut body, "acc", &no_compress()).await;
        let images = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|b| b["type"] == "image")
            .count();
        assert_eq!(images, 90);
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
        let last = body["messages"].as_array().unwrap().last().unwrap()["content"].as_array().unwrap().clone();
        assert_eq!(last.iter().filter(|b| b["type"] == "image").count(), 2);
    }
}
