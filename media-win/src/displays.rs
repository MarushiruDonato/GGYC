//! Windows 显示器枚举与显示布局指纹检测。

use std::mem::size_of;

use stream_proto::MonitorInfo;
use windows_sys::{
    Win32::{
        Foundation::{LPARAM, RECT},
        Graphics::Gdi::{EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW},
    },
    core::BOOL,
};

const MONITORINFOF_PRIMARY: u32 = 1;

#[derive(Debug, Clone)]
struct RawMonitor {
    handle: isize,
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    is_primary: bool,
    name: String,
}

unsafe extern "system" fn enum_proc(
    hmon: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    let out = unsafe { &mut *(lparam as *mut Vec<RawMonitor>) };
    let mut info: MONITORINFOEXW = unsafe { std::mem::zeroed() };
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(hmon, &mut info.monitorInfo) } != 0 {
        let rc = info.monitorInfo.rcMonitor;
        let end = info
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(info.szDevice.len());
        let name = String::from_utf16_lossy(&info.szDevice[..end]);
        out.push(RawMonitor {
            handle: hmon as isize,
            left: rc.left,
            top: rc.top,
            right: rc.right,
            bottom: rc.bottom,
            is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            name,
        });
    }
    1
}

fn collect_raw() -> Vec<RawMonitor> {
    let mut list: Vec<RawMonitor> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(enum_proc),
            (&raw mut list) as LPARAM,
        );
    }
    // 稳定且直观的顺序：主屏在前，其余按桌面坐标从左到右、从上到下
    list.sort_by_key(|m| (!m.is_primary, m.left, m.top, m.handle));
    list
}

/// 按 [`enumerate_monitors`] 的序号取对应显示器的 HMONITOR。
///
/// 采集插件的 `monitor-index` 按 DXGI 适配器/输出顺序计数，与这里的顺序无关；
/// 因此采集时传 `monitor-handle`，保证菜单里选中的就是实际采集的屏幕。
pub fn monitor_handle(index: i32) -> Option<u64> {
    let idx = usize::try_from(index).ok()?;
    collect_raw().get(idx).map(|m| m.handle as u64)
}

/// 枚举当前连接的显示器（`index` 从 0 开始；实际采集传 `-1` 可跟随系统主屏）。
/// 显示器在虚拟桌面里的矩形 (left, top, right, bottom)，顺序与 [`enumerate_monitors`] 的序号一致。
pub fn monitor_rects() -> Vec<(i32, i32, i32, i32)> {
    collect_raw()
        .into_iter()
        .map(|m| (m.left, m.top, m.right, m.bottom))
        .collect()
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    collect_raw()
        .into_iter()
        .enumerate()
        .map(|(idx, m)| MonitorInfo {
            index: idx as u32,
            name: m.name,
            width: (m.right - m.left).max(0) as u32,
            height: (m.bottom - m.top).max(0) as u32,
            is_primary: m.is_primary,
        })
        .collect()
}

/// 返回排序后的 `(handle, left, top, right, bottom)` 列表，用于快速检测分辨率/显示器插拔变化。
pub fn display_layout_fingerprint() -> Vec<(isize, i32, i32, i32, i32)> {
    collect_raw()
        .into_iter()
        .map(|m| (m.handle, m.left, m.top, m.right, m.bottom))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enumerates_windows_displays() {
        let monitors = enumerate_monitors();
        let fp = display_layout_fingerprint();
        assert_eq!(monitors.len(), fp.len());
        // 在无头 CI 上可能为 0，但在正常桌面环境至少有 1 个且面积 > 0
        for m in &monitors {
            assert!(m.width > 0 && m.height > 0);
        }
        if let Some(first) = monitors.first() {
            assert!(first.is_primary, "primary monitor must be index 0");
            assert!(monitor_handle(0).is_some());
        }
        assert!(monitor_handle(monitors.len() as i32).is_none());
        assert!(monitor_handle(-1).is_none());
    }
}
