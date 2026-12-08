//! 构建脚本：
//! - Windows：将 `assets/logo/icon.ico` 编译为 Win32 图标资源（ID=1）嵌入可执行文件，
//!   同时供资源管理器、任务栏、GPUI 主窗口、系统托盘与原生会话窗口使用。
//! - macOS：官方 GStreamer.framework 的 dylib 使用 `@rpath/...` 安装名，
//!   可执行文件需要带上对应的 LC_RPATH，否则启动时报 "Library not loaded: @rpath/libgstreamer-1.0.0.dylib"。

use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    println!("cargo:rerun-if-env-changed=GGYC_GST_LIB_DIR");
    println!("cargo:rerun-if-changed=../assets/logo/icon.ico");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        embed_windows_icon();
        return;
    }
    if target_os != "macos" {
        return;
    }
    let mut dirs = Vec::new();
    if let Ok(dir) = env::var("GGYC_GST_LIB_DIR")
        && !dir.is_empty()
    {
        dirs.push(dir);
    }
    let fw = "/Library/Frameworks/GStreamer.framework/Versions/1.0/lib";
    if Path::new(fw).is_dir() && !dirs.iter().any(|d| d == fw) {
        dirs.push(fw.to_string());
    }
    // 打包成 .app 时运行库放在 Contents/Frameworks
    dirs.push("@executable_path/../Frameworks".to_string());
    for dir in dirs {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
}

fn embed_windows_icon() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico_path = manifest_dir.join("..").join("assets").join("logo").join("icon.ico");
    if !ico_path.is_file() {
        println!("cargo:warning=未找到图标文件 {}，跳过嵌入 Windows 图标资源", ico_path.display());
        return;
    }
    let Some(rc_exe) = find_rc_exe() else {
        println!("cargo:warning=未找到 Windows SDK 的 rc.exe，跳过嵌入 Windows 图标资源");
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc_file = out_dir.join("ggyc_icon.rc");
    let res_file = out_dir.join("ggyc_icon.res");

    // 统一用正斜杠路径，避免 rc.exe 解析反斜杠转义问题
    let ico_escaped = ico_path
        .canonicalize()
        .unwrap_or(ico_path)
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");
    // 资源 ID 1：GPUI（gpui-pre-windows）与 Windows 资源管理器/任务栏默认加载该 ID
    let rc_content = format!("1 ICON \"{ico_escaped}\"\r\n");
    fs::write(&rc_file, rc_content).expect("写入 ggyc_icon.rc 失败");

    let status = Command::new(&rc_exe)
        .args(["/nologo", "/fo"])
        .arg(&res_file)
        .arg(&rc_file)
        .status()
        .unwrap_or_else(|e| panic!("执行 {} 失败: {e}", rc_exe.display()));
    if !status.success() {
        panic!("rc.exe 编译图标资源失败（退出码 {:?}）", status.code());
    }
    println!("cargo:rustc-link-arg-bins={}", res_file.display());
}

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut candidates: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path().join("x64").join("rc.exe")))
        .filter(|p| p.is_file())
        .collect();
    candidates.sort();
    candidates.pop()
}
