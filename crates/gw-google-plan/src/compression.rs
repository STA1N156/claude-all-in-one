//! 3P 通道自管的响应压缩协商(审查 M1)。
//!
//! workspace 的 reqwest **不**开 `gzip` / `brotli` / `deflate` feature:Cargo feature 全进程统一,
//! 一旦打开,Kiro / AGY / Cursor / dario 等所有号池的出站请求都会被 reqwest 自动补
//! `accept-encoding` 并自动解压,属于未经批准的客户端画像变更。
//!
//! 因此只有 google-plan 自己在请求上显式声明 [`ACCEPT_ENCODING_VALUE`](与 reqwest 自动协商时
//! 发出的值逐字节相同),并按响应的 `content-encoding` 用 [`BodyDecoder`] 手动增量解压。
//! 未知编码一律 fail-closed(拒绝把压缩字节当明文解析)。

use std::io::Write;

use reqwest::header::{HeaderMap, CONTENT_ENCODING};

/// google-plan 请求声明的 `accept-encoding`(同 reqwest 打开 gzip+brotli+deflate 时的自动值与顺序)。
pub const ACCEPT_ENCODING_VALUE: &str = "gzip, br, deflate";

/// brotli 解码器内部缓冲大小(字节)。
const BROTLI_BUFFER_BYTES: usize = 8 * 1024;

/// 按 `content-encoding` 增量解压响应体。每次 [`push`](Self::push) 一块原始字节,返回本块新解出的明文;
/// 流结束时调用 [`finish`](Self::finish) 取出残余明文并校验压缩流完整。
pub enum BodyDecoder {
    /// 无编码 / `identity`:原样透传。
    Identity,
    Gzip(flate2::write::GzDecoder<Vec<u8>>),
    /// HTTP `deflate` 实际是 zlib 封装(RFC 9110 §8.4.1.2,reqwest/浏览器同口径)。
    Deflate(flate2::write::ZlibDecoder<Vec<u8>>),
    Brotli(Box<brotli_decompressor::DecompressorWriter<Vec<u8>>>),
}

impl BodyDecoder {
    /// 按响应头选择解码器。多层编码(`gzip, br`)与未知编码返回 `Err`(fail-closed)。
    pub fn from_headers(headers: &HeaderMap) -> Result<Self, String> {
        let Some(raw) = headers.get(CONTENT_ENCODING) else {
            return Ok(Self::Identity);
        };
        let value = raw
            .to_str()
            .map_err(|_| "content-encoding 响应头不是合法 ASCII".to_string())?
            .trim()
            .to_ascii_lowercase();
        Self::from_encoding(&value)
    }

    fn from_encoding(value: &str) -> Result<Self, String> {
        match value {
            "" | "identity" => Ok(Self::Identity),
            "gzip" | "x-gzip" => Ok(Self::Gzip(flate2::write::GzDecoder::new(Vec::new()))),
            "deflate" => Ok(Self::Deflate(flate2::write::ZlibDecoder::new(Vec::new()))),
            "br" => Ok(Self::Brotli(Box::new(brotli_decompressor::DecompressorWriter::new(
                Vec::new(),
                BROTLI_BUFFER_BYTES,
            )))),
            other => Err(format!("不支持的响应 content-encoding: {other}")),
        }
    }

    /// 喂入一块原始响应字节,返回本块解出的明文(可能为空:压缩头尚未收齐)。
    pub fn push(&mut self, chunk: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Identity => Ok(chunk.to_vec()),
            Self::Gzip(d) => {
                d.write_all(chunk)?;
                Ok(std::mem::take(d.get_mut()))
            }
            Self::Deflate(d) => {
                d.write_all(chunk)?;
                Ok(std::mem::take(d.get_mut()))
            }
            Self::Brotli(d) => {
                d.write_all(chunk)?;
                d.flush()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }

    /// 流结束:冲刷残余明文。压缩流被截断时返回 `Err`。
    pub fn finish(self) -> std::io::Result<Vec<u8>> {
        match self {
            Self::Identity => Ok(Vec::new()),
            Self::Gzip(d) => d.finish(),
            Self::Deflate(d) => d.finish(),
            Self::Brotli(mut d) => {
                d.close()?;
                Ok(std::mem::take(d.get_mut()))
            }
        }
    }
}

/// 解压后的响应字节流(错误统一为文案字符串,调用方只记录/上报)。
pub type DecodedByteStream =
    std::pin::Pin<Box<dyn futures::Stream<Item = Result<bytes::Bytes, String>> + Send>>;

/// 把响应体包成「按 `content-encoding` 增量解压」的字节流(SSE 用)。
/// 无编码时原样透传上游块(零拷贝);未知编码在第一项即返回错误(fail-closed)。
pub fn decoded_bytes_stream(resp: reqwest::Response) -> DecodedByteStream {
    use futures::StreamExt;
    let decoder = BodyDecoder::from_headers(resp.headers());
    let mut raw = resp.bytes_stream();
    Box::pin(async_stream::stream! {
        let mut decoder = match decoder {
            Ok(d) => d,
            Err(e) => {
                yield Err(e);
                return;
            }
        };
        while let Some(item) = raw.next().await {
            let chunk = match item {
                Ok(c) => c,
                Err(e) => {
                    yield Err(e.to_string());
                    return;
                }
            };
            if matches!(decoder, BodyDecoder::Identity) {
                yield Ok(chunk);
                continue;
            }
            match decoder.push(&chunk) {
                Ok(plain) if plain.is_empty() => {}
                Ok(plain) => yield Ok(bytes::Bytes::from(plain)),
                Err(e) => {
                    yield Err(format!("响应体解压失败: {e}"));
                    return;
                }
            }
        }
        match decoder.finish() {
            Ok(rest) if rest.is_empty() => {}
            Ok(rest) => yield Ok(bytes::Bytes::from(rest)),
            Err(e) => yield Err(format!("响应体解压失败: {e}")),
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "data: {\"step\":\"中文 😀 hello\"}\n\ndata: [DONE]\n\n";

    fn gzip(input: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(input).unwrap();
        e.finish().unwrap()
    }

    fn zlib(input: &[u8]) -> Vec<u8> {
        let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        e.write_all(input).unwrap();
        e.finish().unwrap()
    }

    /// 逐字节喂入(最坏的分块边界),拼回的明文必须与原文完全一致。
    fn decode_bytewise(encoding: &str, compressed: &[u8]) -> Vec<u8> {
        let mut d = BodyDecoder::from_encoding(encoding).unwrap();
        let mut out = Vec::new();
        for b in compressed {
            out.extend(d.push(std::slice::from_ref(b)).unwrap());
        }
        out.extend(d.finish().unwrap());
        out
    }

    #[test]
    fn identity_gzip_deflate_roundtrip_bytewise() {
        assert_eq!(decode_bytewise("identity", SAMPLE.as_bytes()), SAMPLE.as_bytes());
        assert_eq!(decode_bytewise("gzip", &gzip(SAMPLE.as_bytes())), SAMPLE.as_bytes());
        assert_eq!(decode_bytewise("deflate", &zlib(SAMPLE.as_bytes())), SAMPLE.as_bytes());
    }

    #[test]
    fn brotli_known_vectors_decode_bytewise() {
        // 由参考实现 `brotli.compress()`(quality 11)离线生成;树内只有解码库,不引编码器。
        let hello: [u8; 9] = [0x0b, 0x02, 0x80, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x03];
        assert_eq!(decode_bytewise("br", &hello), b"hello");
        let sample: [u8; 54] = [
            0x8b, 0x18, 0x80, 0x64, 0x61, 0x74, 0x61, 0x3a, 0x20, 0x7b, 0x22, 0x73, 0x74, 0x65,
            0x70, 0x22, 0x3a, 0x22, 0xe4, 0xb8, 0xad, 0xe6, 0x96, 0x87, 0x20, 0xf0, 0x9f, 0x98,
            0x80, 0x20, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x22, 0x7d, 0x0a, 0x0a, 0x64, 0x61, 0x74,
            0x61, 0x3a, 0x20, 0x5b, 0x44, 0x4f, 0x4e, 0x45, 0x5d, 0x0a, 0x0a, 0x03,
        ];
        assert_eq!(decode_bytewise("br", &sample), SAMPLE.as_bytes());
    }

    #[test]
    fn headers_select_decoder_and_unknown_fails_closed() {
        let mut h = HeaderMap::new();
        assert!(matches!(BodyDecoder::from_headers(&h), Ok(BodyDecoder::Identity)));
        h.insert(CONTENT_ENCODING, "GZIP".parse().unwrap());
        assert!(matches!(BodyDecoder::from_headers(&h), Ok(BodyDecoder::Gzip(_))));
        h.insert(CONTENT_ENCODING, "zstd".parse().unwrap());
        assert!(BodyDecoder::from_headers(&h).is_err(), "未声明的编码必须拒绝");
        h.insert(CONTENT_ENCODING, "gzip, br".parse().unwrap());
        assert!(BodyDecoder::from_headers(&h).is_err(), "多层编码不支持,必须拒绝");
    }

    #[test]
    fn truncated_gzip_is_an_error() {
        let full = gzip(SAMPLE.as_bytes());
        let mut d = BodyDecoder::from_encoding("gzip").unwrap();
        let _ = d.push(&full[..full.len() / 2]).unwrap();
        assert!(d.finish().is_err(), "被截断的压缩流不能静默当成完整明文");
    }

    /// 端到端:真实 reqwest 响应带 `content-encoding: gzip`,分多次小块写出,
    /// [`decoded_bytes_stream`] 拼出的明文与原文逐字节一致(reqwest 本身不再自动解压)。
    #[tokio::test]
    async fn decoded_bytes_stream_unwraps_gzip_from_real_response() {
        use futures::StreamExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let compressed = gzip(SAMPLE.as_bytes());
        let body = compressed.clone();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await.unwrap();
            let head = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-encoding: gzip\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            sock.write_all(head.as_bytes()).await.unwrap();
            for part in body.chunks(7) {
                sock.write_all(part).await.unwrap();
                sock.flush().await.unwrap();
            }
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{addr}/sse"))
            .header(reqwest::header::ACCEPT_ENCODING, ACCEPT_ENCODING_VALUE)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.headers().get(CONTENT_ENCODING).and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "reqwest 未开压缩 feature:content-encoding 头应原样保留"
        );
        let mut stream = decoded_bytes_stream(resp);
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item.unwrap());
        }
        assert_eq!(out, SAMPLE.as_bytes());
    }
}
