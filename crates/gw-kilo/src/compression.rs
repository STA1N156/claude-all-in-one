//! Kilo 响应流增量解压（支持 `identity` / `gzip` / `deflate` / `br` / `zstd`，未知/多层编码 fail-closed）。
//!
//! 安全护栏（C2 审计修复）：
//! - 所有解压器统一写入有界缓冲区 [`BoundedVec`]，防止 16KiB 压缩炸弹触发 OOM；
//! - `zstd` 改为增量 `zstd::stream::write::Decoder`，实时流式输出并受同一累计字节上限约束。

use std::io::{self, Write};

const BROTLI_BUFFER_BYTES: usize = 8 * 1024;
/// 流式/缓冲响应默认累计解压字节上限（64 MiB）。
pub const DEFAULT_MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;

/// 带有累计输出字节上限的 `Vec<u8>` 写入器，防止压缩炸弹 OOM。
struct BoundedVec {
    buf: Vec<u8>,
    emitted: usize,
    limit: usize,
}

impl BoundedVec {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            emitted: 0,
            limit,
        }
    }

    fn take(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buf)
    }
}

impl Write for BoundedVec {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if self.emitted.saturating_add(data.len()) > self.limit {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "响应解压输出超过安全体积上限",
            ));
        }
        self.emitted += data.len();
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 响应体增量解压器（内部状态私有，统一强制累计字节上限）。
pub struct BodyDecoder(BodyDecoderInner);

enum BodyDecoderInner {
    Identity { emitted: usize, limit: usize },
    Gzip(flate2::write::GzDecoder<BoundedVec>),
    Deflate(flate2::write::ZlibDecoder<BoundedVec>),
    Brotli(Box<brotli_decompressor::DecompressorWriter<BoundedVec>>),
    Zstd(Box<zstd::stream::write::Decoder<'static, BoundedVec>>),
}

impl BodyDecoder {
    /// 恒等透传解码器（用于空响应体如 204/304/HEAD/Content-Length:0，避免空体走压缩收尾误报 EOF）。
    pub fn identity() -> Self {
        Self(BodyDecoderInner::Identity {
            emitted: 0,
            limit: DEFAULT_MAX_DECOMPRESSED_BYTES,
        })
    }

    /// 按 `content-encoding` 头构造解码器（使用默认 64 MiB 解压上限）；多层或未知编码 fail-closed。
    pub fn from_encoding(raw: Option<&str>) -> Result<Self, String> {
        Self::from_encoding_with_limit(raw, DEFAULT_MAX_DECOMPRESSED_BYTES)
    }

    /// 构造指定累计解压上限的解码器。
    pub fn from_encoding_with_limit(raw: Option<&str>, limit: usize) -> Result<Self, String> {
        let value = raw.unwrap_or("").trim().to_ascii_lowercase();
        let inner = match value.as_str() {
            "" | "identity" => BodyDecoderInner::Identity { emitted: 0, limit },
            "gzip" | "x-gzip" => {
                BodyDecoderInner::Gzip(flate2::write::GzDecoder::new(BoundedVec::new(limit)))
            }
            "deflate" => {
                BodyDecoderInner::Deflate(flate2::write::ZlibDecoder::new(BoundedVec::new(limit)))
            }
            "br" => BodyDecoderInner::Brotli(Box::new(
                brotli_decompressor::DecompressorWriter::new(
                    BoundedVec::new(limit),
                    BROTLI_BUFFER_BYTES,
                ),
            )),
            "zstd" => {
                let dec = zstd::stream::write::Decoder::new(BoundedVec::new(limit))
                    .map_err(|e| format!("初始化 zstd 解码器失败: {e}"))?;
                BodyDecoderInner::Zstd(Box::new(dec))
            }
            other => return Err(format!("不支持的响应 content-encoding: {other}")),
        };
        Ok(Self(inner))
    }

    pub fn push(&mut self, chunk: &[u8]) -> io::Result<Vec<u8>> {
        match &mut self.0 {
            BodyDecoderInner::Identity { emitted, limit } => {
                if emitted.saturating_add(chunk.len()) > *limit {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "响应输出超过安全体积上限",
                    ));
                }
                *emitted += chunk.len();
                Ok(chunk.to_vec())
            }
            BodyDecoderInner::Gzip(d) => {
                d.write_all(chunk)?;
                d.flush()?;
                Ok(d.get_mut().take())
            }
            BodyDecoderInner::Deflate(d) => {
                d.write_all(chunk)?;
                d.flush()?;
                Ok(d.get_mut().take())
            }
            BodyDecoderInner::Brotli(d) => {
                d.write_all(chunk)?;
                d.flush()?;
                Ok(d.get_mut().take())
            }
            BodyDecoderInner::Zstd(d) => {
                d.write_all(chunk)?;
                d.flush()?;
                Ok(d.get_mut().take())
            }
        }
    }

    pub fn finish(self) -> io::Result<Vec<u8>> {
        match self.0 {
            BodyDecoderInner::Identity { .. } => Ok(Vec::new()),
            BodyDecoderInner::Gzip(d) => d.finish().map(|mut b| b.take()),
            BodyDecoderInner::Deflate(d) => d.finish().map(|mut b| b.take()),
            BodyDecoderInner::Brotli(mut d) => {
                d.close()?;
                Ok(d.get_mut().take())
            }
            BodyDecoderInner::Zstd(d) => {
                let mut inner = d.finish()?;
                Ok(inner.take())
            }
        }
    }
}

/// 一次性解压完整缓冲体（带 32 MiB 累计解压护栏）。
pub fn decode_buffered(raw: &[u8], content_encoding: Option<&str>) -> Result<Vec<u8>, String> {
    decode_buffered_with_limit(raw, content_encoding, 32 * 1024 * 1024)
}

pub fn decode_buffered_with_limit(
    raw: &[u8],
    content_encoding: Option<&str>,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let mut dec = BodyDecoder::from_encoding_with_limit(content_encoding, limit)?;
    let mut out = dec
        .push(raw)
        .map_err(|e| format!("响应体解压失败: {e}"))?;
    let tail = dec
        .finish()
        .map_err(|e| format!("响应体解压收尾失败: {e}"))?;
    out.extend_from_slice(&tail);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "{\"ok\":true,\"text\":\"中文测试 🚀\"}";

    #[test]
    fn decodes_gzip_deflate_zstd_identity_and_rejects_unknown() {
        assert_eq!(decode_buffered(SAMPLE.as_bytes(), None).unwrap(), SAMPLE.as_bytes());
        assert_eq!(
            decode_buffered(SAMPLE.as_bytes(), Some("identity")).unwrap(),
            SAMPLE.as_bytes()
        );
    }

    #[test]
    fn gzip_and_deflate_streaming_push_flushes_immediately_before_finish() {
        use flate2::write::{GzEncoder, ZlibEncoder};
        use flate2::Compression;

        let event1 = b"event: response.output_text.delta\ndata: {\"delta\":\"hi\"}\n\n";
        let mut gz_enc = GzEncoder::new(Vec::new(), Compression::default());
        gz_enc.write_all(event1).unwrap();
        gz_enc.flush().unwrap();
        let gz_first_chunk = gz_enc.get_ref().clone();

        let mut gz_dec = BodyDecoder::from_encoding(Some("gzip")).unwrap();
        let emitted = gz_dec.push(&gz_first_chunk).unwrap();
        assert_eq!(
            emitted, event1,
            "gzip 流式 SSE 块必须在 push() 内立即 flush 输出，不得滞留在 flate2 32KiB 缓冲中"
        );

        let mut zl_enc = ZlibEncoder::new(Vec::new(), Compression::default());
        zl_enc.write_all(event1).unwrap();
        zl_enc.flush().unwrap();
        let zl_first_chunk = zl_enc.get_ref().clone();

        let mut zl_dec = BodyDecoder::from_encoding(Some("deflate")).unwrap();
        let emitted_zl = zl_dec.push(&zl_first_chunk).unwrap();
        assert_eq!(
            emitted_zl, event1,
            "deflate 流式 SSE 块必须在 push() 内立即 flush 输出"
        );
    }

    #[test]
    fn zstd_finish_rejects_truncated_frame() {
        let compressed = zstd::stream::encode_all(SAMPLE.as_bytes(), 3).unwrap();
        assert!(compressed.len() > 6);
        let truncated = &compressed[..compressed.len() - 4];
        let err = decode_buffered(truncated, Some("zstd"))
            .expect_err("截断的 zstd 帧必须在 finish() 阶段 fail-closed 报错");
        assert!(
            err.contains("收尾") || err.contains("解压"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn decodes_gzip_deflate_zstd_identity_and_rejects_unknown_full() {

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(SAMPLE.as_bytes()).unwrap();
        let gz_bytes = gz.finish().unwrap();
        assert_eq!(decode_buffered(&gz_bytes, Some("gzip")).unwrap(), SAMPLE.as_bytes());

        let mut zl = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        zl.write_all(SAMPLE.as_bytes()).unwrap();
        let zl_bytes = zl.finish().unwrap();
        assert_eq!(decode_buffered(&zl_bytes, Some("deflate")).unwrap(), SAMPLE.as_bytes());

        let zst_bytes = zstd::stream::encode_all(SAMPLE.as_bytes(), 0).unwrap();
        assert_eq!(decode_buffered(&zst_bytes, Some("zstd")).unwrap(), SAMPLE.as_bytes());

        assert!(decode_buffered(b"abc", Some("gzip, br")).is_err());
        assert!(decode_buffered(b"abc", Some("lz4")).is_err());
    }

    #[test]
    fn decompression_bomb_is_blocked_before_oom() {
        let huge = vec![b'A'; 128 * 1024];
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        gz.write_all(&huge).unwrap();
        let compressed = gz.finish().unwrap();
        assert!(compressed.len() < 1024);

        let err = decode_buffered_with_limit(&compressed, Some("gzip"), 4096)
            .expect_err("超过解压上限必须 fail-closed 拒绝");
        assert!(err.contains("上限"));

        let zst_bomb = zstd::stream::encode_all(huge.as_slice(), 3).unwrap();
        let err_zst = decode_buffered_with_limit(&zst_bomb, Some("zstd"), 4096)
            .expect_err("zstd 解压炸弹必须 fail-closed 拒绝");
        assert!(err_zst.contains("上限"));
    }

    #[test]
    fn decodes_brotli_payload() {
        let msg = b"hello kilo";
        let mlen_minus_1 = (msg.len() as u32) - 1;
        let bits: u32 = (mlen_minus_1 << 4) | (1u32 << 20);
        let mut br = vec![
            (bits & 0xff) as u8,
            ((bits >> 8) & 0xff) as u8,
            ((bits >> 16) & 0xff) as u8,
        ];
        br.extend_from_slice(msg);
        br.push(0x03);
        assert_eq!(decode_buffered(&br, Some("br")).unwrap(), msg);
    }
}
