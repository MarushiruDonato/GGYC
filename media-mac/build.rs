fn main() {
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacInput.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacInput.m");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCursor.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCursor.m");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCapture.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCapture.m");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacAudio.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacAudio.m");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacClipboard.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacClipboard.m");
    println!("cargo:rerun-if-changed=../native/mac-presenter/ggyc_mac_presenter.m");
    println!("cargo:rerun-if-changed=../native/mac-presenter/ggyc_video.h");
    println!("cargo:rerun-if-changed=../native/mac-presenter/GGSessionView.h");
    println!("cargo:rerun-if-changed=../native/mac-presenter/GGSessionView.m");
    println!("cargo:rerun-if-changed=../native/mac-presenter/GGStatusItem.m");
    // 按目标平台判断（build.rs 本身按主机平台编译，不能用 #[cfg(target_os)]）
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    build_media();
}

fn build_media() {
    // 复用 GStreamer SDK 和安装包本来就带有的动态版 libopus。
    let opus = pkg_config::Config::new().statik(false).probe("opus")
        .expect("需要 GStreamer SDK 中的 libopus，请先 source scripts/mac-env.sh");
    cc::Build::new()
        .includes(opus.include_paths)
        .file("../native/mac-host/GGMacCapture.m")
        .file("../native/mac-host/GGMacAudio.m")
        .file("../native/mac-host/GGMacClipboard.m")
        .file("../native/mac-host/GGMacCursor.m")
        .file("../native/mac-host/GGMacInput.m")
        .file("../native/mac-presenter/ggyc_mac_presenter.m")
        .file("../native/mac-presenter/GGSessionView.m")
        .file("../native/mac-presenter/GGStatusItem.m")
        .flag("-fobjc-arc")
        .flag("-Wno-deprecated-declarations")
        .compile("ggyc_mac_presenter");

    for fw in ["Cocoa", "CoreGraphics", "CoreMedia", "CoreVideo", "ImageIO", "Metal", "QuartzCore", "ScreenCaptureKit", "VideoToolbox"] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }
    println!("cargo:rustc-link-lib=objc");
}
