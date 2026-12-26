//! 直接上屏时什么情况下要去掉解码纹理里的填充。

use super::*;
use gstreamer_video::{VideoFormat, VideoFrameFlags, VideoMeta};

/// 和 D3D12 解码器给的一样：每行字节数按 256 对齐，纹理共 `rows` 行。
fn frame(width: u32, height: u32, rows: usize) -> gst::Buffer {
    let stride = width.next_multiple_of(256) as usize;
    let mut buf = gst::Buffer::with_size(stride * rows * 3 / 2).unwrap();
    VideoMeta::add_full(
        buf.get_mut().unwrap(),
        VideoFrameFlags::empty(),
        VideoFormat::Nv12,
        width,
        height,
        &[0, stride * rows],
        &[stride as i32; 2],
    )
    .unwrap();
    buf
}

#[test]
fn padding_is_found_in_both_directions() {
    gst::init().unwrap();
    let padded = |w, h, rows| has_padding(&frame(w, h, rows).meta::<VideoMeta>().unwrap());
    for (w, h) in [(1280, 720), (1920, 1200), (2560, 1440), (2560, 1600), (3840, 2160)] {
        assert!(!padded(w, h, h as usize), "{w}x{h}");
    }
    assert!(padded(1920, 1080, 1088));
    // 只垫了宽度：AMD 的 HEVC 编码器把这几种编成 3456、1408、1408 宽
    for (w, h) in [(3440, 1440), (1360, 768), (1366, 768)] {
        assert!(padded(w, h, h as usize), "{w}x{h}");
    }
}

/// 换分辨率后要重新判断，两个方向都要能切换。
#[test]
fn trimming_follows_resolution_changes() {
    gst::init().unwrap();
    let trim = gst::ElementFactory::make("identity").build().unwrap();
    let trimmed = gst::ElementFactory::make("capsfilter").build().unwrap();
    trim_padding(&trim, trimmed.clone());
    trim.set_state(gst::State::Playing).unwrap();
    let src = gst::Pad::new(gst::PadDirection::Src);
    src.link(&trim.static_pad("sink").unwrap()).unwrap();
    src.set_active(true).unwrap();
    src.push_event(gst::event::StreamStart::new("test"));

    for (w, h, rows, padded) in
        [(1920, 1080, 1088, true), (2560, 1440, 1440, false), (3440, 1440, 1440, true), (3840, 2160, 2160, false)]
    {
        let caps = gst::Caps::builder("video/x-raw").field("width", w as i32).field("height", h as i32).build();
        src.push_event(gst::event::Caps::new(&caps));
        src.push_event(gst::event::Segment::new(&gst::FormattedSegment::<gst::ClockTime>::new()));
        // 后面没接东西，只看判断结果，不管画面有没有送出去
        let _ = src.push(frame(w, h, rows));
        let caps = trimmed.property::<gst::Caps>("caps");
        assert!(caps.features(0).unwrap().contains("memory:D3D12Memory"));
        let format = caps.structure(0).unwrap().get::<String>("format").ok();
        assert_eq!(format.as_deref(), padded.then_some("P010_10LE"), "{w}x{h}");
    }
    trim.set_state(gst::State::Null).unwrap();
}
