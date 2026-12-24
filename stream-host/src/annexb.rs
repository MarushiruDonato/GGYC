//! Windows 和 macOS 的 H.264 / HEVC 编码器交付 Annex B 访问单元。某些 CBR 编码器用
//! filler_data 填满码率，这部分没有画面信息，不能占用视频、冗余和重传带宽。

use std::fmt;

use bytes::{Bytes, BytesMut};
use stream_proto::Codec;

/// 只累计字节数，包含每个 NAL 的起始码。切换编码格式时分别统计，不保留画面数据。
pub struct NalStats {
    pub raw_bytes: u64,
    pub filler_bytes: u64,
    h264: [u64; 32],
    hevc: [u64; 64],
}

impl Default for NalStats {
    fn default() -> Self {
        Self { raw_bytes: 0, filler_bytes: 0, h264: [0; 32], hevc: [0; 64] }
    }
}

impl NalStats {
    /// 只剔除已确认的填充 NAL，保留 SEI、参数集、图像切片等所有其他数据。
    /// 没有填充、填充只在首尾时不复制。纯填充包返回空数据，调用方应跳过。
    pub fn strip_filler(&mut self, codec: Codec, data: &mut Bytes) {
        self.raw_bytes += data.len() as u64;
        if !matches!(codec, Codec::H264 | Codec::Hevc) {
            return;
        }

        // 同时支持 00 00 01 和 00 00 00 01。合法 NAL 内的防竞争字节
        // (00 00 03 01) 不会匹配。不是以 Annex B 起始码开头的帧原样通过。
        let mut starts = memchr::memmem::find_iter(data, b"\0\0\x01").map(|p| {
            let four = p > 0 && data[p - 1] == 0;
            (p - usize::from(four), p + 3)
        });
        let Some((prefix, mut header)) = starts.next() else { return };
        if data[..prefix].iter().any(|&b| b != 0) {
            return;
        }

        let mut start = 0;
        let mut keep = 0..0;
        let mut joined = BytesMut::new();
        for (end, next) in starts.chain(std::iter::once((data.len(), data.len()))) {
            let nal = &data[header..end];
            let size = (end - start) as u64;
            let filler = match (codec, nal) {
                (Codec::H264, [h, rest @ ..]) if h & 0x80 == 0 => {
                    self.h264[usize::from(h & 0x1f)] += size;
                    *h == 12 && filler_rbsp(rest)
                }
                (Codec::Hevc, [h, t, rest @ ..]) if h & 0x80 == 0 && t & 7 != 0 => {
                    let ty = h >> 1;
                    self.hevc[usize::from(ty)] += size;
                    ty == 38 && filler_rbsp(rest)
                }
                _ => false,
            };
            if filler {
                self.filler_bytes += size;
            } else {
                // 只有填充夹在两段有效数据之间，才需要把保留的区间拼起来。
                if keep.end != start {
                    joined.extend_from_slice(&data[keep]);
                    keep = start..end;
                } else {
                    keep.end = end;
                }
            }
            start = end;
            header = next;
        }
        if !joined.is_empty() {
            joined.extend_from_slice(&data[keep]);
            *data = joined.freeze();
        } else if keep.len() != data.len() {
            *data = data.slice(keep);
        }
    }
}

/// filler_data_rbsp = 零个或多个 0xff、rbsp_trailing_bits (0x80)。
/// Annex B 还允许在 NAL 后面补零。截断或厂商私有的内容不删。
fn filler_rbsp(payload: &[u8]) -> bool {
    let Some(stop) = payload.iter().position(|&b| b != 0xff) else { return false };
    payload[stop] == 0x80 && payload[stop + 1..].iter().all(|&b| b == 0)
}

impl fmt::Display for NalStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut sep = "";
        for (codec, counts) in [("h264", &self.h264[..]), ("hevc", &self.hevc[..])] {
            for (ty, bytes) in counts.iter().enumerate().filter(|(_, n)| **n > 0) {
                write!(f, "{sep}{codec}.{ty}:{bytes}")?;
                sep = ",";
            }
        }
        if sep.is_empty() { f.write_str("-") } else { Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hevc_trailing_filler_is_removed_without_copying_the_picture() {
        let picture = b"\0\0\0\x01\x46\x01\x10\0\0\x01\x02\x01\xee\x80";
        let filler = b"\0\0\0\x01\x4c\x01\xff\xff\x80\0\0";
        let mut bytes = Bytes::from([&picture[..], filler].concat());
        let ptr = bytes.as_ptr();
        let mut stats = NalStats::default();
        stats.strip_filler(Codec::Hevc, &mut bytes);
        assert_eq!(bytes.as_ptr(), ptr);
        assert_eq!(&bytes[..], picture);
        assert_eq!(stats.raw_bytes, (picture.len() + filler.len()) as u64);
        assert_eq!(stats.filler_bytes, filler.len() as u64);
        assert_eq!(stats.to_string(), "hevc.1:7,hevc.35:7,hevc.38:11");
    }

    #[test]
    fn h264_keeps_sps_pps_sei_escape_sequences_and_slices_in_order() {
        let headers = b"\0\0\0\x01\x67\x11\0\0\x01\x68\x22";
        let sei = b"\0\0\x01\x06\x12\0\0\x03\x01\x0c\xff\x80";
        let slices = b"\0\0\0\x01\x65\x33\0\0\x01\x41\x44";
        let filler = b"\0\0\x01\x0c\xff\x80";
        let mut bytes = Bytes::from([&filler[..], headers, filler, filler, sei, filler, slices, filler].concat());
        let mut stats = NalStats::default();
        stats.strip_filler(Codec::H264, &mut bytes);
        assert_eq!(&bytes[..], [&headers[..], sei, slices].concat());
        assert_eq!(stats.filler_bytes, (5 * filler.len()) as u64);
        assert_eq!(stats.h264[12], stats.filler_bytes);
    }

    #[test]
    fn filler_only_is_empty_and_the_codec_is_not_guessed() {
        let mut stats = NalStats::default();
        let mut bytes = Bytes::from_static(b"\0\0\x01\x4c\x01\x80\0\0\0\x01\x4c\x01\xff\x80");
        let size = bytes.len();
        stats.strip_filler(Codec::H264, &mut bytes);
        assert_eq!(bytes.len(), size);
        stats.strip_filler(Codec::Hevc, &mut bytes);
        assert!(bytes.is_empty());
        assert_eq!(stats.raw_bytes, (2 * size) as u64);
        assert_eq!(stats.filler_bytes, size as u64);
    }

    #[test]
    fn four_byte_start_codes_and_video_toolbox_parameter_sets_are_preserved() {
        // macOS 在 native/mac-host/GGMacCapture.m 中转换为四字节起始码，
        // 在随机访问帧前补齐视频参数集。没有 filler 时不能更改任何字节。
        let mut stats = NalStats::default();
        for (codec, data) in [
            (Codec::H264, &b"\0\0\0\x01\x67\x11\0\0\0\x01\x68\x22\0\0\0\x01\x65\x33"[..]),
            (Codec::Hevc, b"\0\0\0\x01\x40\x01\x11\0\0\0\x01\x42\x01\x22\0\0\0\x01\x44\x01\x33\0\0\0\x01\x26\x01\x44"),
        ] {
            let mut bytes = Bytes::from_static(data);
            stats.strip_filler(codec, &mut bytes);
            assert_eq!(bytes.as_ptr(), data.as_ptr());
            assert_eq!(&bytes[..], data);
        }
        assert_eq!(stats.filler_bytes, 0);
        assert_eq!(stats.to_string(), "h264.5:6,h264.7:6,h264.8:6,hevc.19:7,hevc.32:7,hevc.33:7,hevc.34:7");
    }

    #[test]
    fn non_annex_b_unsupported_and_malformed_data_pass_through_unchanged() {
        let mut stats = NalStats::default();
        for (codec, data) in [
            (Codec::H264, &b""[..]),
            (Codec::H264, b"\0\0\0\x03\x0c\xff\x80"),
            (Codec::H264, b"abc\0\0\x01\x0c\xff\x80"),
            (Codec::H264, b"\0\0\x01\0\0\x01\x0c\xff"),
            (Codec::H264, b"\0\0\0\x01\x0c\xff\x80\x01"),
            (Codec::H264, b"\0\0\x01\x8c\xff\x80"),
            (Codec::Hevc, b"\0\0\0\x01\x4c"),
            (Codec::Hevc, b"\0\0\x01\x4c\0\xff\x80"),
            (Codec::Hevc, b"\0\0\x01\x4c\x01\xfe\x80"),
            (Codec::Av1, b"\0\0\x01\x4c\x01\xff\x80"),
            (Codec::PyroWave, b"\0\0\x01\x0c\xff\x80"),
        ] {
            let mut bytes = Bytes::from_static(data);
            stats.strip_filler(codec, &mut bytes);
            assert_eq!(bytes.as_ptr(), data.as_ptr());
            assert_eq!(&bytes[..], data);
        }
        assert_eq!(stats.filler_bytes, 0);
    }
}
