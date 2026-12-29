//! 双向按需剪贴板同步协议、分级压缩、解压防炸弹校验与去重滑窗。
//!
//! 与会话控制流 (`ControlMessage`) 完全隔离，复用同一条已认证直连 QUIC 连接（TLS 1.3）：
//! - `STREAM_TAG_CLIPBOARD_SIGNAL (0x02)`：长连接双向 JSON 信令流，只传元数据（复制时 0 正文流量）。
//! - `STREAM_TAG_CLIPBOARD_DATA (0x03)`：按需拉取的短连接双向流，每次粘贴单独打开，支持随时秒级取消。
//!
//! 任何日志都不得记录剪贴板正文。

use std::{
    collections::VecDeque,
    io::{Read, Write},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use flate2::{Compression, read::DeflateDecoder, write::DeflateEncoder};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const STREAM_TAG_CLIPBOARD_SIGNAL: u8 = 0x02;
pub const STREAM_TAG_CLIPBOARD_DATA: u8 = 0x03;

pub const MAX_CLIPBOARD_SIGNAL_FRAME: usize = 16 * 1024;
pub const MAX_CLIPBOARD_FETCH_HEADER: usize = 4 * 1024;
pub const MAX_CLIPBOARD_TEXT_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_WIRE_BYTES: usize = 64 * 1024 * 1024;
/// 约 3300 万像素，够放下常见的 1200 万和 2400 万像素照片。
pub const MAX_CLIPBOARD_IMAGE_DECODED_BYTES: usize = 128 * 1024 * 1024;
pub const MAX_CLIPBOARD_IMAGE_DIM: u32 = 8192;
pub const TEXT_COMPRESS_THRESHOLD: usize = 4 * 1024;

pub const CLIPBOARD_TEXT_FETCH_TIMEOUT: Duration = Duration::from_secs(5);
pub const CLIPBOARD_IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(60);

const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardFormat {
    Text,
    Image,
}

impl ClipboardFormat {
    pub fn fetch_timeout(self) -> Duration {
        match self {
            Self::Text => CLIPBOARD_TEXT_FETCH_TIMEOUT,
            Self::Image => CLIPBOARD_IMAGE_FETCH_TIMEOUT,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Image => "image",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PayloadEncoding {
    Raw,
    Deflate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardErrorCode {
    Disabled,
    Stale,
    UnsupportedFormat,
    TooLarge,
    DesktopLocked,
    Busy,
    Internal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardStatusKind {
    Fetching,
    Ready,
    TooLarge,
    Failed,
    DesktopLocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClipboardSignal {
    Offer {
        seq: u64,
        formats: Vec<ClipboardFormat>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        content_hash: Option<String>,
    },
    Toggle {
        enabled: bool,
    },
    Cancel {
        seq: u64,
    },
    Status {
        kind: ClipboardStatusKind,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardFetchRequest {
    pub seq: u64,
    pub format: ClipboardFormat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ClipboardFetchResponse {
    Ok {
        format: ClipboardFormat,
        encoding: PayloadEncoding,
        wire_len: u32,
        raw_len: u32,
        content_hash: String,
    },
    Err {
        code: ClipboardErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardPayload {
    Text(String),
    ImagePng(Vec<u8>),
}

impl ClipboardPayload {
    pub fn format(&self) -> ClipboardFormat {
        match self {
            Self::Text(_) => ClipboardFormat::Text,
            Self::ImagePng(_) => ClipboardFormat::Image,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedClipboardPayload {
    pub format: ClipboardFormat,
    pub encoding: PayloadEncoding,
    pub wire: Vec<u8>,
    pub raw_len: u32,
    pub content_hash: String,
}

impl EncodedClipboardPayload {
    pub fn response_header(&self) -> ClipboardFetchResponse {
        ClipboardFetchResponse::Ok {
            format: self.format,
            encoding: self.encoding,
            wire_len: self.wire.len() as u32,
            raw_len: self.raw_len,
            content_hash: self.content_hash.clone(),
        }
    }
}

/// 计算剪贴板原始字节的 BLAKE3 十六进制摘要（用于去重滑窗与完整性校验）。
pub fn content_hash(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

pub fn max_wire_bytes(format: ClipboardFormat) -> usize {
    match format {
        ClipboardFormat::Text => MAX_CLIPBOARD_TEXT_BYTES,
        ClipboardFormat::Image => MAX_CLIPBOARD_IMAGE_WIRE_BYTES,
    }
}

/// 编码剪贴板正文：短文本裸传，≥ 4 KB 文本尝试 DEFLATE（仅更小时采用），PNG 透传。
pub fn encode_payload(payload: &ClipboardPayload) -> Result<EncodedClipboardPayload, (ClipboardErrorCode, String)> {
    match payload {
        ClipboardPayload::Text(text) => {
            let raw = text.as_bytes();
            if raw.len() > MAX_CLIPBOARD_TEXT_BYTES {
                return Err((
                    ClipboardErrorCode::TooLarge,
                    format!("剪贴板文本超过上限（{} MB）", MAX_CLIPBOARD_TEXT_BYTES / (1024 * 1024)),
                ));
            }
            let hash = content_hash(raw);
            let mut encoding = PayloadEncoding::Raw;
            let mut wire = raw.to_vec();
            if raw.len() >= TEXT_COMPRESS_THRESHOLD {
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::fast());
                if encoder.write_all(raw).is_ok()
                    && let Ok(compressed) = encoder.finish()
                    && compressed.len() < raw.len()
                {
                    encoding = PayloadEncoding::Deflate;
                    wire = compressed;
                }
            }
            Ok(EncodedClipboardPayload {
                format: ClipboardFormat::Text,
                encoding,
                wire,
                raw_len: raw.len() as u32,
                content_hash: hash,
            })
        }
        ClipboardPayload::ImagePng(png) => {
            if png.len() < PNG_MAGIC.len() || &png[..8] != PNG_MAGIC {
                return Err((ClipboardErrorCode::UnsupportedFormat, "无效的 PNG 图片数据".into()));
            }
            if png.len() > MAX_CLIPBOARD_IMAGE_WIRE_BYTES {
                return Err((
                    ClipboardErrorCode::TooLarge,
                    format!("剪贴板图片超过上限（{} MB）", MAX_CLIPBOARD_IMAGE_WIRE_BYTES / (1024 * 1024)),
                ));
            }
            let hash = content_hash(png);
            Ok(EncodedClipboardPayload {
                format: ClipboardFormat::Image,
                encoding: PayloadEncoding::Raw,
                wire: png.clone(),
                raw_len: png.len() as u32,
                content_hash: hash,
            })
        }
    }
}

/// 解码并严格校验线缆数据：限制线缆大小、限制解压上限防 zip 炸弹、校验长度与 BLAKE3 哈希。
pub fn decode_payload(
    format: ClipboardFormat,
    encoding: PayloadEncoding,
    wire: &[u8],
    expected_raw_len: u32,
    expected_hash: &str,
) -> Result<ClipboardPayload> {
    let limit = max_wire_bytes(format);
    if wire.len() > limit {
        bail!("剪贴板线缆数据超出上限: {} > {limit}", wire.len());
    }
    let expected = expected_raw_len as usize;
    if expected > limit {
        bail!("剪贴板原始大小超出上限: {expected} > {limit}");
    }

    let raw = match (format, encoding) {
        (ClipboardFormat::Text, PayloadEncoding::Raw) => wire.to_vec(),
        (ClipboardFormat::Text, PayloadEncoding::Deflate) => {
            let mut decoder = DeflateDecoder::new(wire).take(MAX_CLIPBOARD_TEXT_BYTES as u64 + 1);
            let mut out = Vec::with_capacity(expected.min(MAX_CLIPBOARD_TEXT_BYTES));
            decoder.read_to_end(&mut out).context("解压剪贴板文本失败")?;
            if out.len() > MAX_CLIPBOARD_TEXT_BYTES {
                bail!("剪贴板文本解压后超出上限");
            }
            out
        }
        (ClipboardFormat::Image, PayloadEncoding::Raw) => wire.to_vec(),
        (ClipboardFormat::Image, PayloadEncoding::Deflate) => {
            bail!("不允许对图片使用 deflate 二次压缩");
        }
    };

    if raw.len() != expected {
        bail!("剪贴板数据长度不匹配: 实际 {} != 预期 {expected}", raw.len());
    }
    let actual_hash = content_hash(&raw);
    if !actual_hash.eq_ignore_ascii_case(expected_hash) {
        bail!("剪贴板数据校验哈希不匹配");
    }

    match format {
        ClipboardFormat::Text => {
            let text = String::from_utf8(raw).context("剪贴板文本不是有效 UTF-8")?;
            Ok(ClipboardPayload::Text(text))
        }
        ClipboardFormat::Image => {
            if raw.len() < PNG_MAGIC.len() || &raw[..8] != PNG_MAGIC {
                bail!("剪贴板图片不是有效 PNG");
            }
            Ok(ClipboardPayload::ImagePng(raw))
        }
    }
}

async fn write_framed_json<W: AsyncWrite + Unpin, T: Serialize>(
    tx: &mut W,
    msg: &T,
    max_len: usize,
) -> Result<()> {
    let body = serde_json::to_vec(msg).context("序列化剪贴板消息失败")?;
    if body.len() > max_len {
        bail!("剪贴板消息过大: {} > {max_len}", body.len());
    }
    tx.write_all(&(body.len() as u32).to_be_bytes()).await?;
    tx.write_all(&body).await?;
    tx.flush().await?;
    Ok(())
}

async fn read_framed_json<R: AsyncRead + Unpin, T: for<'de> Deserialize<'de>>(
    rx: &mut R,
    max_len: usize,
) -> Result<T> {
    let mut len_buf = [0u8; 4];
    rx.read_exact(&mut len_buf).await?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > max_len {
        bail!("对端剪贴板消息过大: {len} > {max_len}");
    }
    let mut body = vec![0u8; len];
    rx.read_exact(&mut body).await?;
    serde_json::from_slice(&body).context("解析剪贴板消息失败")
}

pub async fn write_signal<W: AsyncWrite + Unpin>(tx: &mut W, msg: &ClipboardSignal) -> Result<()> {
    write_framed_json(tx, msg, MAX_CLIPBOARD_SIGNAL_FRAME).await
}

pub async fn read_signal<R: AsyncRead + Unpin>(rx: &mut R) -> Result<ClipboardSignal> {
    read_framed_json(rx, MAX_CLIPBOARD_SIGNAL_FRAME).await
}

pub async fn write_fetch_request<W: AsyncWrite + Unpin>(
    tx: &mut W,
    req: &ClipboardFetchRequest,
) -> Result<()> {
    write_framed_json(tx, req, MAX_CLIPBOARD_FETCH_HEADER).await
}

pub async fn read_fetch_request<R: AsyncRead + Unpin>(rx: &mut R) -> Result<ClipboardFetchRequest> {
    read_framed_json(rx, MAX_CLIPBOARD_FETCH_HEADER).await
}

pub async fn write_fetch_response<W: AsyncWrite + Unpin>(
    tx: &mut W,
    header: &ClipboardFetchResponse,
    wire: Option<&[u8]>,
) -> Result<()> {
    write_framed_json(tx, header, MAX_CLIPBOARD_FETCH_HEADER).await?;
    if let Some(bytes) = wire {
        tx.write_all(bytes).await?;
        tx.flush().await?;
    }
    Ok(())
}

pub async fn read_fetch_response<R: AsyncRead + Unpin>(
    rx: &mut R,
) -> Result<(ClipboardFetchResponse, Option<Vec<u8>>)> {
    let header: ClipboardFetchResponse = read_framed_json(rx, MAX_CLIPBOARD_FETCH_HEADER).await?;
    match &header {
        ClipboardFetchResponse::Ok { format, wire_len, .. } => {
            let len = *wire_len as usize;
            let limit = max_wire_bytes(*format);
            if len > limit {
                bail!("剪贴板响应体超过上限: {len} > {limit}");
            }
            let mut wire = vec![0u8; len];
            rx.read_exact(&mut wire).await?;
            Ok((header, Some(wire)))
        }
        ClipboardFetchResponse::Err { .. } => Ok((header, None)),
    }
}

/// 近期已同步内容哈希滑窗：防止第三方云同步输入法（微信/豆包等）在两端复写同一内容引发乒乓死循环。
#[derive(Debug)]
pub struct RecentHashCache {
    cap: usize,
    ttl: Duration,
    entries: VecDeque<(String, Instant)>,
}

impl Default for RecentHashCache {
    fn default() -> Self {
        Self::new(16, Duration::from_secs(60))
    }
}

impl RecentHashCache {
    pub fn new(cap: usize, ttl: Duration) -> Self {
        Self { cap: cap.max(1), ttl, entries: VecDeque::new() }
    }

    fn prune(&mut self, now: Instant) {
        while let Some((_, at)) = self.entries.front() {
            if now.saturating_duration_since(*at) >= self.ttl {
                self.entries.pop_front();
            } else {
                break;
            }
        }
    }

    pub fn remember(&mut self, hash: impl Into<String>, now: Instant) {
        self.prune(now);
        let hash = hash.into();
        self.entries.retain(|(h, _)| h != &hash);
        while self.entries.len() >= self.cap {
            self.entries.pop_front();
        }
        self.entries.push_back((hash, now));
    }

    pub fn contains(&mut self, hash: &str, now: Instant) -> bool {
        self.prune(now);
        self.entries.iter().any(|(h, _)| h == hash)
    }

    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// 一次拉取对端剪贴板的结果。
#[derive(Debug)]
pub enum FetchOutcome {
    Ready { seq: u64, format: ClipboardFormat, bytes: usize, elapsed_ms: u64 },
    Skipped { seq: u64 },
    TooLarge { seq: u64, message: String },
    Failed { seq: u64, message: String },
}

/// 应答对端在数据流上的一次拉取。`reject` 是现在不能给的原因；`read` 读本机剪贴板，会在阻塞线程上跑。
/// `log` 是日志前缀。
pub async fn serve_fetch(
    mut tx: quinn::SendStream,
    mut rx: quinn::RecvStream,
    reject: Option<(ClipboardErrorCode, String)>,
    read: impl FnOnce(u64, ClipboardFormat) -> Result<ClipboardPayload, (ClipboardErrorCode, String)> + Send + 'static,
    read_failed: &str,
    log: &str,
) {
    let started = Instant::now();
    let req = match tokio::time::timeout(Duration::from_secs(5), read_fetch_request(&mut rx)).await {
        Ok(Ok(req)) => req,
        _ => return,
    };
    let encoded = match reject {
        Some(reason) => Err(reason),
        // 压缩大段文字、算大图的哈希都要好一会儿，和读取一起放在阻塞线程上
        None => tokio::task::spawn_blocking(move || encode_payload(&read(req.seq, req.format)?))
            .await
            .unwrap_or_else(|_| Err((ClipboardErrorCode::Internal, read_failed.into()))),
    };
    match encoded {
        Ok(enc) => {
            let wire_len = enc.wire.len();
            let ok = tokio::time::timeout(
                req.format.fetch_timeout(),
                write_fetch_response(&mut tx, &enc.response_header(), Some(&enc.wire)),
            )
            .await
            .is_ok_and(|r| r.is_ok());
            diag::log!(
                "{log}: served seq={} format={} enc={:?} wire={} raw={} ok={ok} elapsed_ms={}",
                req.seq,
                req.format.label(),
                enc.encoding,
                wire_len,
                enc.raw_len,
                started.elapsed().as_millis()
            );
        }
        Err((code, message)) => {
            diag::log!("{log}: serve seq={} rejected code={code:?}", req.seq);
            // 对方不收时不能一直占着
            let reply = ClipboardFetchResponse::Err { code, message };
            let _ = tokio::time::timeout(Duration::from_secs(5), write_fetch_response(&mut tx, &reply, None)).await;
        }
    }
    let _ = tx.finish();
}

/// 向对端拉取一种格式并交给 `apply` 写入（会在阻塞线程上跑，返回 `false` 表示已经过时）。
/// `peer` 是失败说明里对另一端的称呼。
pub async fn run_fetch(
    conn: quinn::Connection,
    seq: u64,
    format: ClipboardFormat,
    peer: &str,
    apply: impl FnOnce(u64, ClipboardPayload, String) -> bool + Send + 'static,
) -> FetchOutcome {
    let started = Instant::now();
    let res = tokio::time::timeout(format.fetch_timeout(), async {
        let (mut tx, mut rx) = conn.open_bi().await?;
        tx.write_all(&[STREAM_TAG_CLIPBOARD_DATA]).await?;
        write_fetch_request(&mut tx, &ClipboardFetchRequest { seq, format }).await?;
        let _ = tx.finish();
        let (header, wire) = read_fetch_response(&mut rx).await?;
        Ok::<_, anyhow::Error>((header, wire))
    })
    .await;

    let (header, wire) = match res {
        Ok(Ok(v)) => v,
        Ok(Err(_)) => return FetchOutcome::Failed { seq, message: format!("读取{peer}剪贴板失败") },
        Err(_) => return FetchOutcome::Failed { seq, message: format!("读取{peer}剪贴板超时") },
    };

    match header {
        ClipboardFetchResponse::Err { code: ClipboardErrorCode::TooLarge, message } => {
            FetchOutcome::TooLarge { seq, message }
        }
        ClipboardFetchResponse::Err { code: ClipboardErrorCode::Stale, .. } => {
            FetchOutcome::Skipped { seq }
        }
        ClipboardFetchResponse::Err { message, .. } => FetchOutcome::Failed { seq, message },
        ClipboardFetchResponse::Ok { format: resp_fmt, encoding, raw_len, content_hash, .. } => {
            let Some(wire) = wire else {
                return FetchOutcome::Failed { seq, message: "剪贴板响应体缺失".into() };
            };
            if resp_fmt != format {
                return FetchOutcome::Failed { seq, message: "剪贴板格式不匹配".into() };
            }
            let wire_len = wire.len();
            let decoded = tokio::task::spawn_blocking(move || {
                decode_payload(resp_fmt, encoding, &wire, raw_len, &content_hash)
                    .map(|p| (p, content_hash))
            })
            .await;
            match decoded {
                Ok(Ok((payload, hash))) => {
                    let applied = tokio::task::spawn_blocking(move || apply(seq, payload, hash))
                        .await
                        .unwrap_or(false);
                    if applied {
                        FetchOutcome::Ready {
                            seq,
                            format,
                            bytes: wire_len,
                            elapsed_ms: started.elapsed().as_millis() as u64,
                        }
                    } else {
                        FetchOutcome::Skipped { seq }
                    }
                }
                _ => FetchOutcome::Failed { seq, message: "剪贴板数据校验失败".into() },
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_png(extra: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(PNG_MAGIC.len() + extra);
        out.extend_from_slice(PNG_MAGIC);
        out.resize(PNG_MAGIC.len() + extra, 0x42);
        out
    }

    #[test]
    fn short_text_raw_and_long_text_deflate_roundtrip() {
        let short = ClipboardPayload::Text("你好，GG远程".into());
        let enc = encode_payload(&short).unwrap();
        assert_eq!(enc.encoding, PayloadEncoding::Raw);
        assert_eq!(
            decode_payload(enc.format, enc.encoding, &enc.wire, enc.raw_len, &enc.content_hash).unwrap(),
            short
        );

        let long_str = "hello clipboard sync 1234567890\n".repeat(400);
        let long = ClipboardPayload::Text(long_str);
        let enc = encode_payload(&long).unwrap();
        assert_eq!(enc.encoding, PayloadEncoding::Deflate);
        assert!(enc.wire.len() < enc.raw_len as usize / 2);
        assert_eq!(
            decode_payload(enc.format, enc.encoding, &enc.wire, enc.raw_len, &enc.content_hash).unwrap(),
            long
        );
    }

    #[test]
    fn image_passthrough_validation_and_limits() {
        let png = ClipboardPayload::ImagePng(fake_png(128));
        let enc = encode_payload(&png).unwrap();
        assert_eq!(enc.encoding, PayloadEncoding::Raw);
        assert_eq!(
            decode_payload(enc.format, enc.encoding, &enc.wire, enc.raw_len, &enc.content_hash).unwrap(),
            png
        );

        // 拒绝伪 PNG 与二次 deflate
        assert!(encode_payload(&ClipboardPayload::ImagePng(b"not-a-png".to_vec())).is_err());
        assert!(decode_payload(ClipboardFormat::Image, PayloadEncoding::Deflate, &enc.wire, enc.raw_len, &enc.content_hash).is_err());
        // 拒绝哈希不匹配
        assert!(decode_payload(enc.format, enc.encoding, &enc.wire, enc.raw_len, "deadbeef").is_err());
        // 拒绝超大文本与图片
        let huge_text = ClipboardPayload::Text("a".repeat(MAX_CLIPBOARD_TEXT_BYTES + 1));
        assert_eq!(encode_payload(&huge_text).unwrap_err().0, ClipboardErrorCode::TooLarge);
        let huge_png = ClipboardPayload::ImagePng(fake_png(MAX_CLIPBOARD_IMAGE_WIRE_BYTES));
        assert_eq!(encode_payload(&huge_png).unwrap_err().0, ClipboardErrorCode::TooLarge);
    }

    #[test]
    fn zip_bomb_is_rejected() {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
        let chunk = vec![b'A'; 64 * 1024];
        // 写入 5 MB 重复字节，压缩后极小但解压超过 4 MB 上限
        for _ in 0..80 {
            encoder.write_all(&chunk).unwrap();
        }
        let bomb = encoder.finish().unwrap();
        assert!(bomb.len() < 128 * 1024);
        assert!(decode_payload(ClipboardFormat::Text, PayloadEncoding::Deflate, &bomb, 100, &content_hash(b"x")).is_err());
    }

    #[tokio::test]
    async fn signal_and_fetch_roundtrip_over_duplex() {
        let (mut tx, mut rx) = tokio::io::duplex(64 * 1024);
        let sig = ClipboardSignal::Offer {
            seq: 7,
            formats: vec![ClipboardFormat::Text, ClipboardFormat::Image],
            content_hash: Some("abc".into()),
        };
        write_signal(&mut tx, &sig).await.unwrap();
        assert_eq!(read_signal(&mut rx).await.unwrap(), sig);

        let req = ClipboardFetchRequest { seq: 7, format: ClipboardFormat::Text };
        write_fetch_request(&mut tx, &req).await.unwrap();
        assert_eq!(read_fetch_request(&mut rx).await.unwrap(), req);

        let enc = encode_payload(&ClipboardPayload::Text("test".into())).unwrap();
        write_fetch_response(&mut tx, &enc.response_header(), Some(&enc.wire)).await.unwrap();
        let (hdr, body) = read_fetch_response(&mut rx).await.unwrap();
        assert_eq!(hdr, enc.response_header());
        assert_eq!(body.as_deref(), Some(enc.wire.as_slice()));
    }

    #[test]
    fn recent_hash_cache_prunes_by_ttl_and_capacity() {
        let base = Instant::now();
        let mut cache = RecentHashCache::new(2, Duration::from_secs(10));
        cache.remember("h1", base);
        cache.remember("h2", base + Duration::from_secs(2));
        cache.remember("h3", base + Duration::from_secs(3));
        assert!(!cache.contains("h1", base + Duration::from_secs(4)));
        assert!(cache.contains("h2", base + Duration::from_secs(4)));
        assert!(cache.contains("h3", base + Duration::from_secs(4)));
        assert!(cache.contains("h3", base + Duration::from_secs(12)));
        assert!(!cache.contains("h2", base + Duration::from_secs(13)));
        assert!(!cache.contains("h3", base + Duration::from_secs(13)));
    }

    #[test]
    fn capabilities_clipboard_defaults_false_for_legacy_peers() {
        let legacy = serde_json::json!({"codecs":["h264"],"max_height":1080,"max_fps":60});
        let caps: crate::Capabilities = serde_json::from_value(legacy).unwrap();
        assert!(!caps.clipboard);
        let serialized = serde_json::to_string(&caps).unwrap();
        assert!(!serialized.contains("clipboard"));
    }
}
