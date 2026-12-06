//! macOS：官方 GStreamer.framework 的 dylib 使用 `@rpath/...` 安装名，
//! 可执行文件需要带上对应的 LC_RPATH，否则启动时报 "Library not loaded: @rpath/libgstreamer-1.0.0.dylib"。

fn main() {
    println!("cargo:rerun-if-env-changed=GGYC_GST_LIB_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let mut dirs = Vec::new();
    if let Ok(dir) = std::env::var("GGYC_GST_LIB_DIR")
        && !dir.is_empty()
    {
        dirs.push(dir);
    }
    let fw = "/Library/Frameworks/GStreamer.framework/Versions/1.0/lib";
    if std::path::Path::new(fw).is_dir() && !dirs.iter().any(|d| d == fw) {
        dirs.push(fw.to_string());
    }
    // 打包成 .app 时运行库放在 Contents/Frameworks
    dirs.push("@executable_path/../Frameworks".to_string());
    for dir in dirs {
        println!("cargo:rustc-link-arg-bins=-Wl,-rpath,{dir}");
    }
}
