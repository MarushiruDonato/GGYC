//! 文件内容逐块压缩。每块独立，能压就压，压不动（视频、压缩包）就原样发，还会隔几块才再试一次，
//! 不在这种文件上白费处理器。
//!
//! 线上格式：4 字节大端长度加内容，长度的最高位表示这块压缩过；长度 0 表示内容结束。

use std::io::{Error, ErrorKind, Result};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use zstd::bulk::{Compressor, Decompressor};

use crate::proto::{CHUNK, write_parts};

/// 最快的一档：每秒几百兆字节，瓶颈仍在网络。
const LEVEL: i32 = 1;
const PACKED: u32 = 1 << 31;
/// 小于这么多字节的块不压。
const MIN: usize = 128;
/// 连续压不动时，最多隔这么多块再试（16 MB）。
const MAX_SKIP: u32 = 64;

#[derive(Default)]
pub(crate) struct Packer {
    zstd: Option<Compressor<'static>>,
    out: Vec<u8>,
    /// 接下来几块不试
    skip: u32,
    /// 上次压不动时隔了几块
    backoff: u32,
}

impl Packer {
    /// 压一块。省不到二十分之一时返回 `None`，原样发更划算。
    fn pack(&mut self, raw: &[u8]) -> Option<&[u8]> {
        if raw.len() < MIN {
            return None;
        }
        if self.skip > 0 {
            self.skip -= 1;
            return None;
        }
        if self.zstd.is_none() {
            self.zstd = Some(Compressor::new(LEVEL).ok()?);
            self.out.reserve(zstd::zstd_safe::compress_bound(CHUNK));
        }
        self.out.clear();
        let packed = self.zstd.as_mut()?.compress_to_buffer(raw, &mut self.out);
        if packed.is_ok_and(|n| n < raw.len() - raw.len() / 20) {
            self.backoff = 0;
            return Some(&self.out);
        }
        self.backoff = (self.backoff * 2).clamp(1, MAX_SKIP);
        self.skip = self.backoff;
        None
    }

    /// 发一块内容（不超过 [`CHUNK`]），返回经过网络的字节数。
    pub async fn write<W: AsyncWrite + Unpin>(&mut self, tx: &mut W, raw: &[u8]) -> Result<u64> {
        let (len, body) = match self.pack(raw) {
            Some(packed) => (packed.len() as u32 | PACKED, packed),
            None => (raw.len() as u32, raw),
        };
        write_parts(tx, len, body).await?;
        Ok(body.len() as u64)
    }
}

#[derive(Default)]
pub(crate) struct Unpacker {
    zstd: Option<Decompressor<'static>>,
    wire: Vec<u8>,
}

impl Unpacker {
    /// 收一块内容到 `raw`，返回经过网络的字节数。`raw` 为空表示内容结束。
    ///
    /// 对方说的大小不可信：收到的和解压出来的都不会超过 [`CHUNK`]。
    pub async fn read<R: AsyncRead + Unpin>(&mut self, rx: &mut R, raw: &mut Vec<u8>) -> Result<u64> {
        let len = rx.read_u32().await?;
        let (packed, len) = (len & PACKED != 0, (len & !PACKED) as usize);
        if len > CHUNK {
            return Err(Error::new(ErrorKind::InvalidData, "消息过大"));
        }
        let into = if packed { &mut self.wire } else { &mut *raw };
        into.resize(len, 0);
        rx.read_exact(into).await?;
        if packed {
            if self.zstd.is_none() {
                self.zstd = Some(Decompressor::new()?);
            }
            let zstd = self.zstd.as_mut().expect("created above");
            *raw = zstd.decompress(&self.wire, CHUNK).map_err(|e| Error::new(ErrorKind::InvalidData, e))?;
            if raw.is_empty() {
                return Err(Error::new(ErrorKind::InvalidData, "压缩的内容为空"));
            }
        }
        Ok(len as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(len: usize) -> Vec<u8> {
        (0u32..).flat_map(|i| format!("第 {i} 行，内容 {}\n", i % 97).into_bytes()).take(len).collect()
    }

    fn random(len: usize) -> Vec<u8> {
        let mut out = vec![0; len];
        blake3::Hasher::new().finalize_xof().fill(&mut out);
        out
    }

    async fn round_trip(blocks: &[Vec<u8>]) -> Vec<u64> {
        let (mut wire, mut packer) = (Vec::new(), Packer::default());
        let mut sent = Vec::new();
        for block in blocks {
            sent.push(packer.write(&mut wire, block).await.unwrap());
        }
        let (mut rx, mut unpacker, mut raw) = (&wire[..], Unpacker::default(), Vec::new());
        for (block, sent) in blocks.iter().zip(&sent) {
            assert_eq!(unpacker.read(&mut rx, &mut raw).await.unwrap(), *sent);
            assert!(raw == *block);
        }
        assert!(rx.is_empty());
        sent
    }

    #[tokio::test]
    async fn text_shrinks_and_random_data_is_sent_as_is() {
        let sent = round_trip(&[text(CHUNK), random(CHUNK), text(CHUNK), text(CHUNK), random(CHUNK), text(5), Vec::new()]).await;
        assert!(sent[0] < CHUNK as u64 / 3, "{sent:?}");
        assert_eq!(sent[1], CHUNK as u64);
        // 压不动之后隔一块再试
        assert_eq!(sent[2], CHUNK as u64);
        assert!(sent[3] < CHUNK as u64 / 3);
        assert_eq!(sent[4..], [CHUNK as u64, 5, 0]);
    }

    #[tokio::test]
    async fn a_block_that_expands_past_the_limit_is_refused() {
        for len in [CHUNK + 1, CHUNK * 200, 0] {
            let bomb = zstd::bulk::compress(&vec![0; len], 1).unwrap();
            let mut wire = (bomb.len() as u32 | PACKED).to_be_bytes().to_vec();
            wire.extend(bomb);
            let mut raw = Vec::new();
            let result = Unpacker::default().read(&mut &wire[..], &mut raw).await;
            assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidData);
        }
        let garbage = [&(8 | PACKED).to_be_bytes()[..], &[7; 8]].concat();
        assert!(Unpacker::default().read(&mut &garbage[..], &mut Vec::new()).await.is_err());
        let huge = (CHUNK as u32 + 1).to_be_bytes();
        assert!(Unpacker::default().read(&mut &huge[..], &mut Vec::new()).await.is_err());
    }

    /// 单核速度，看会不会拖慢局域网传输。
    #[test]
    #[ignore = "要用 release 跑，结果给人看"]
    fn speed() {
        for (name, data) in [("文本", text(CHUNK)), ("随机", random(CHUNK)), ("本程序", std::fs::read(std::env::current_exe().unwrap()).unwrap())] {
            let (mut zstd, mut out) = (Compressor::new(LEVEL).unwrap(), Vec::with_capacity(zstd::zstd_safe::compress_bound(CHUNK)));
            let (start, mut raw, mut packed) = (std::time::Instant::now(), 0, 0);
            while start.elapsed().as_millis() < 500 {
                for block in data.chunks(CHUNK) {
                    out.clear();
                    packed += zstd.compress_to_buffer(block, &mut out).unwrap();
                    raw += block.len();
                }
            }
            println!("{name}：{:.0} MB/s，压到 {:.0}%", raw as f64 / start.elapsed().as_secs_f64() / 1e6, packed as f64 * 100.0 / raw as f64);
        }
    }
}
