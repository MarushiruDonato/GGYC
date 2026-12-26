//! 这台机器上每块显卡能用的硬件编码器和解码器。
//!
//! GStreamer 的显卡插件给每块显卡各注册一套元素：第一块叫 `amfh264enc`、`d3d11h264dec`，
//! 第 N 块叫 `amfh264deviceNenc`、`d3d11h264deviceNdec`。元素的 `adapter-luid` 属性默认值
//! 就是它对应的那块显卡，显卡的名字从 D3D11 解码器的全名里取（“Direct3D11/DXVA H.264 <显卡名> Decoder”）。
//!
//! 同一块显卡可能被列两次（比如虚拟显示器的驱动又包了一层），名字一样的只留第一个。

use std::{collections::HashMap, sync::OnceLock};

use gstreamer::{self as gst, prelude::*};
use stream_proto::{Codec, EncoderOption};

/// 最多看几块显卡
const MAX_DEVICES: u32 = 8;

/// 用哪家的编码接口。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EncoderVendor {
    /// AMD：自建的、打过补丁的 AMF 插件
    Amf,
    /// NVIDIA：GStreamer 官方的 NVENC 插件（直接吃 D3D11 纹理）
    Nvidia,
    /// Intel（核显和 Arc 独显）：GStreamer 官方的 Quick Sync Video 插件。
    /// 开发机上没有 Intel 显卡，属性名是照着插件写的，没在实机上跑过
    Qsv,
    /// Windows 自带的 Media Foundation：各家显卡驱动都带（Intel 核显、AMD 核显也有），
    /// 但能调的东西少，改码率是否出关键帧看驱动
    MediaFoundation,
}

impl EncoderVendor {
    fn prefix(self) -> &'static str {
        match self {
            Self::Amf => "amf",
            Self::Nvidia => "nvd3d11",
            Self::Qsv => "qsv",
            Self::MediaFoundation => "mf",
        }
    }

    pub(crate) fn id_prefix(self) -> &'static str {
        match self {
            Self::Amf => "amf",
            Self::Nvidia => "nvenc",
            Self::Qsv => "qsv",
            Self::MediaFoundation => "mf",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Amf => "AMF",
            Self::Nvidia => "NVENC",
            Self::Qsv => "Quick Sync",
            Self::MediaFoundation => "Media Foundation",
        }
    }

    /// 看这台机器上默认用哪家：AMF、NVIDIA、Intel QSV 依次优先，都没有时用 Media Foundation。
    ///
    /// 各家插件都只在找到自家显卡时才注册元素，所以看元素在不在就行。
    /// 独显和核显都有时，独显那家排在前面（AMD 核显的 AMF 可能不可用，见 `available_encoders`）。
    pub fn detect() -> Option<Self> {
        let has = |name: &str| gst::ElementFactory::find(name).is_some();
        if has("amfh264enc") {
            Some(Self::Amf)
        } else if has("nvd3d11h264enc") {
            Some(Self::Nvidia)
        } else if has("qsvh264enc") {
            Some(Self::Qsv)
        } else if is_hardware_encoder("mfh264enc") {
            Some(Self::MediaFoundation)
        } else {
            None
        }
    }
}

/// 一个具体的编码器：哪家的接口、GStreamer 给的第几块显卡。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EncoderChoice {
    pub vendor: EncoderVendor,
    pub device: u32,
    pub adapter: String,
    pub codecs: Vec<Codec>,
}

fn device_part(device: u32) -> String {
    if device == 0 { String::new() } else { format!("device{device}") }
}

fn codec_part(codec: Codec) -> Option<&'static str> {
    match codec {
        Codec::H264 => Some("h264"),
        Codec::Hevc => Some("h265"),
        _ => None,
    }
}

impl EncoderChoice {
    /// 自动选的那个：默认那家的第一块显卡。
    pub fn auto() -> Option<Self> {
        let vendor = EncoderVendor::detect()?;
        Some(
            available_encoders()
                .iter()
                .find(|e| e.vendor == vendor && e.device == 0)
                .cloned()
                .unwrap_or(Self { vendor, device: 0, adapter: String::new(), codecs: vec![Codec::H264] }),
        )
    }

    pub fn by_id(id: &str) -> Option<Self> {
        available_encoders().iter().find(|e| e.id() == id).cloned()
    }

    pub fn id(&self) -> String {
        format!("{}:{}", self.vendor.id_prefix(), self.device)
    }

    pub fn label(&self) -> String {
        format!("{} · {}", self.adapter, self.vendor.label())
    }

    /// 这个编码器编 `codec` 用的元素名。
    pub fn element(&self, codec: Codec) -> Option<String> {
        Some(format!("{}{}{}enc", self.vendor.prefix(), codec_part(codec)?, device_part(self.device)))
    }

    pub fn option(&self) -> EncoderOption {
        EncoderOption { id: self.id(), label: self.label(), codecs: self.codecs.clone() }
    }
}

/// 元素对应的显卡 LUID（`adapter-luid` 属性）。
///
/// 属性是装在共用的基类上的，类上的默认值都是 0，要建一个实例才读得到真正的值
/// （元素在 NULL 状态下不打开显卡，建一个很便宜）。
fn adapter_luid(factory_name: &str) -> Option<i64> {
    static CACHE: OnceLock<std::sync::Mutex<HashMap<String, i64>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(luid) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(factory_name) {
        return Some(*luid);
    }
    let element = gst::ElementFactory::find(factory_name)?.create().build().ok()?;
    element.find_property("adapter-luid")?;
    let luid = element.property_value("adapter-luid").get::<i64>().ok()?;
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(factory_name.into(), luid);
    Some(luid)
}

/// 驱动这块显示器（HMONITOR）的显卡的 LUID，编码方式和元素的 `adapter-luid` 属性一样。
fn monitor_adapter_luid(hmonitor: u64) -> Option<i64> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: 只调用 DXGI 的枚举和查询接口，返回的 COM 对象离开作用域时自动释放
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        let mut i = 0;
        while let Ok(adapter) = factory.EnumAdapters1(i) {
            i += 1;
            let mut j = 0;
            while let Ok(output) = adapter.EnumOutputs(j) {
                j += 1;
                if let Ok(desc) = output.GetDesc()
                    && desc.Monitor.0 as usize as u64 == hmonitor
                {
                    let luid = adapter.GetDesc1().ok()?.AdapterLuid;
                    return Some((i64::from(luid.HighPart) << 32) | i64::from(luid.LowPart));
                }
            }
        }
    }
    None
}

/// 驱动这块显示器的那块显卡上、能编 `codec` 的编码器（按 [`available_encoders`] 的顺序取第一个）。
pub fn encoder_on_monitor(hmonitor: u64, codec: Codec) -> Option<EncoderChoice> {
    let luid = monitor_adapter_luid(hmonitor)?;
    encoder_for_adapter(available_encoders(), codec, luid, adapter_luid)
}

fn encoder_for_adapter(
    choices: &[EncoderChoice], codec: Codec, luid: i64, resolve: impl Fn(&str) -> Option<i64>,
) -> Option<EncoderChoice> {
    choices.iter()
        .find(|e| e.codecs.contains(&codec) && e.element(codec).and_then(|n| resolve(&n)) == Some(luid))
        .cloned()
}

/// Media Foundation 里也有纯软件的编码器（微软自带的），只要硬件的。
fn is_hardware_encoder(factory_name: &str) -> bool {
    gst::ElementFactory::find(factory_name).is_some_and(|f| {
        f.metadata(gst::ELEMENT_METADATA_KLASS).is_some_and(|k| k.contains("Hardware"))
            && adapter_luid(factory_name).is_some()
    })
}

/// LUID → 显卡名，从各块显卡的 D3D11 H.264 解码器全名里取。
fn adapter_names() -> &'static HashMap<i64, String> {
    static NAMES: OnceLock<HashMap<i64, String>> = OnceLock::new();
    NAMES.get_or_init(|| {
        let mut names = HashMap::new();
        for device in 0..MAX_DEVICES {
            let name = format!("d3d11h264{}dec", device_part(device));
            let Some(factory) = gst::ElementFactory::find(&name) else { continue };
            let Some(long) = factory.metadata(gst::ELEMENT_METADATA_LONGNAME) else { continue };
            let adapter = long
                .trim_start_matches("Direct3D11/DXVA H.264 ")
                .trim_end_matches(" Decoder")
                .trim()
                .to_string();
            if let Some(luid) = adapter_luid(&name) {
                names.entry(luid).or_insert(adapter);
            }
        }
        names
    })
}

fn adapter_name(luid: Option<i64>, device: u32) -> String {
    luid.and_then(|l| adapter_names().get(&l).cloned())
        .unwrap_or_else(|| format!("显卡 {}", device + 1))
}

/// 可供会话选择的硬件编码器，第一次调用时枚举，之后用缓存。
pub fn available_encoders() -> &'static [EncoderChoice] {
    encoder_list(false)
}

/// 静止图诊断要逐一比较同一显卡上的不同编码接口，包括未在会话中列出的 MF。
pub(crate) fn hardware_encoders() -> &'static [EncoderChoice] {
    encoder_list(true)
}

fn encoder_list(include_alternate_mf: bool) -> &'static [EncoderChoice] {
    static ENCODERS: OnceLock<Vec<EncoderChoice>> = OnceLock::new();
    static DIAGNOSTIC: OnceLock<Vec<EncoderChoice>> = OnceLock::new();
    let cache = if include_alternate_mf { &DIAGNOSTIC } else { &ENCODERS };
    cache.get_or_init(|| {
        let has = |name: &str| gst::ElementFactory::find(name).is_some();
        let mut list: Vec<EncoderChoice> = Vec::new();
        for vendor in [EncoderVendor::Amf, EncoderVendor::Nvidia, EncoderVendor::Qsv, EncoderVendor::MediaFoundation] {
            for device in 0..MAX_DEVICES {
                let probe = EncoderChoice { vendor, device, adapter: String::new(), codecs: Vec::new() };
                let h264 = probe.element(Codec::H264).expect("H.264 一定有元素名");
                let usable = match vendor {
                    EncoderVendor::MediaFoundation => is_hardware_encoder(&h264),
                    _ => has(&h264),
                };
                if !usable {
                    continue;
                }
                let adapter = adapter_name(adapter_luid(&h264), device);
                if list.iter().any(|e| e.vendor == vendor && e.adapter == adapter) {
                    continue;
                }
                // 有自家接口（AMF / NVENC / QSV）的显卡不再列 Media Foundation：自家接口能调的多，
                // 而且实测 9070 XT 上 AMF 和 Media Foundation 同时在时，Media Foundation 一帧都不出
                if !include_alternate_mf && vendor == EncoderVendor::MediaFoundation
                    && list.iter().any(|e| e.vendor != EncoderVendor::MediaFoundation && e.adapter == adapter)
                {
                    continue;
                }
                let mut codecs = vec![Codec::H264];
                let h265 = probe.element(Codec::Hevc).expect("HEVC 一定有元素名");
                let h265_ok = match vendor {
                    EncoderVendor::MediaFoundation => is_hardware_encoder(&h265),
                    _ => has(&h265),
                };
                if h265_ok && has("h265parse") {
                    codecs.push(Codec::Hevc);
                }
                list.push(EncoderChoice { vendor, device, adapter, codecs });
            }
        }
        diag::log!(
            "gpus: encoders {:?}",
            list.iter().map(|e| format!("{}={} {:?}", e.id(), e.label(), e.codecs)).collect::<Vec<_>>()
        );
        list
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 列出本机的编码器和解码显卡（只看不断言具体有几块，开发机和 CI 不一样）。
    #[test]
    fn lists_encoders_and_decoders() {
        // 和别的测试一样先装好自建插件：列表只枚举一次，不能在换插件的半路上枚举
        let plugins = crate::test_plugin_dir();
        crate::init_gstreamer(&plugins).unwrap();
        for device in 0..4 {
            for name in [format!("mfh264{}enc", device_part(device)), format!("d3d11h264{}dec", device_part(device))] {
                let f = gst::ElementFactory::find(&name);
                println!(
                    "{name}: found={} klass={:?} luid={:?}",
                    f.is_some(),
                    f.as_ref().and_then(|f| f.metadata(gst::ELEMENT_METADATA_KLASS).map(str::to_string)),
                    adapter_luid(&name)
                );
            }
        }
        println!("names {:?}", adapter_names());
        let encoders = available_encoders();
        println!("{encoders:#?}");
        println!("{:#?}", available_decoders());
        assert!(encoders.iter().all(|e| e.codecs.contains(&Codec::H264)));
    }

    /// 每块能选的显卡，D3D12 解码器都要落在同一块上。没有显卡的机器上什么也不检查。
    #[test]
    fn d3d12_decoders_stay_on_the_chosen_adapter() {
        gst::init().unwrap();
        for choice in available_decoders() {
            for codec in [Codec::H264, Codec::Hevc] {
                let d3d11 = choice.element(codec).unwrap();
                let found = d3d12_decoder(codec, &d3d11);
                println!("{} {d3d11} -> {found:?}", choice.adapter);
                if let Some((d3d12, adapter)) = found {
                    assert_eq!(adapter_luid(&d3d12), adapter_luid(&d3d11));
                    assert_eq!(adapter_index(adapter_luid(&d3d11).unwrap()), Some(adapter));
                }
            }
        }
    }

    #[test]
    fn matching_uses_the_requested_codec_and_actual_adapter() {
        let make = |device, codecs| EncoderChoice { vendor: EncoderVendor::Qsv, device, adapter: String::new(), codecs };
        let choices = [
            make(0, vec![Codec::H264]),
            make(1, vec![Codec::H264, Codec::Hevc]),
            make(2, vec![Codec::Hevc]),
        ];
        let resolve = |name: &str| match name {
            "qsvh264enc" | "qsvh265device2enc" => Some(17),
            "qsvh265device1enc" => Some(28),
            _ => None,
        };
        assert_eq!(encoder_for_adapter(&choices, Codec::Hevc, 17, resolve), Some(choices[2].clone()));
        assert_eq!(encoder_for_adapter(&choices, Codec::H264, 17, resolve), Some(choices[0].clone()));
        assert_eq!(encoder_for_adapter(&choices, Codec::Hevc, 999, resolve), None);
    }
}

/// 控制端一个可选的解码显卡。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecoderChoice {
    /// GStreamer 给的第几块显卡（元素名里的 deviceN）
    pub device: u32,
    pub adapter: String,
}

impl DecoderChoice {
    /// 在这块显卡上解 `codec` 用的元素名。
    pub fn element(&self, codec: Codec) -> Option<String> {
        Some(format!("d3d11{}{}dec", codec_part(codec)?, device_part(self.device)))
    }
}

/// 和 `d3d11_decoder` 在同一块显卡上的 D3D12 解码器，以及这块显卡的 DXGI 序号（`d3d12videosink` 的 `adapter`）。
///
/// 两套插件各自给显卡编号，混合显卡的机器上不一定对得上，所以按 LUID 找。
pub(crate) fn d3d12_decoder(codec: Codec, d3d11_decoder: &str) -> Option<(String, u32)> {
    let luid = adapter_luid(d3d11_decoder)?;
    let codec = codec_part(codec)?;
    let decoder = (0..MAX_DEVICES)
        .map(|device| format!("d3d12{codec}{}dec", device_part(device)))
        .find(|name| adapter_luid(name) == Some(luid))?;
    Some((decoder, adapter_index(luid)?))
}

fn adapter_index(luid: i64) -> Option<u32> {
    use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
    // SAFETY: 只调用 DXGI 的枚举和查询接口，返回的 COM 对象离开作用域时自动释放
    unsafe {
        let factory = CreateDXGIFactory1::<IDXGIFactory1>().ok()?;
        (0..).map_while(|i| factory.EnumAdapters1(i).ok().map(|a| (i, a))).find_map(|(i, adapter)| {
            let id = adapter.GetDesc1().ok()?.AdapterLuid;
            (((i64::from(id.HighPart) << 32) | i64::from(id.LowPart)) == luid).then_some(i)
        })
    }
}

/// 这台机器上能做 H.264 硬解的显卡，第一个是默认的那块。
pub fn available_decoders() -> &'static [DecoderChoice] {
    static DECODERS: OnceLock<Vec<DecoderChoice>> = OnceLock::new();
    DECODERS.get_or_init(|| {
        let mut list: Vec<DecoderChoice> = Vec::new();
        for device in 0..MAX_DEVICES {
            let name = format!("d3d11h264{}dec", device_part(device));
            if gst::ElementFactory::find(&name).is_none() {
                continue;
            }
            let adapter = adapter_name(adapter_luid(&name), device);
            if list.iter().any(|d| d.adapter == adapter) {
                continue;
            }
            list.push(DecoderChoice { device, adapter });
        }
        list
    })
}
