fn main() {
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacInput.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacInput.m");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCapture.h");
    println!("cargo:rerun-if-changed=../native/mac-host/GGMacCapture.m");
    println!("cargo:rerun-if-changed=../native/mac-presenter/ggyc_mac_presenter.m");
    println!("cargo:rerun-if-changed=../native/mac-presenter/ggyc_video.h");
    println!("cargo:rerun-if-changed=../native/mac-presenter/GGSessionView.h");
    println!("cargo:rerun-if-changed=../native/mac-presenter/GGSessionView.m");
    // 按目标平台判断（build.rs 本身按主机平台编译，不能用 #[cfg(target_os)]）
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    build_media();
}

fn build_media() {
    cc::Build::new()
        .file("../native/mac-host/GGMacCapture.m")
        .file("../native/mac-host/GGMacInput.m")
        .file("../native/mac-presenter/ggyc_mac_presenter.m")
        .file("../native/mac-presenter/GGSessionView.m")
        .flag("-fobjc-arc")
        .flag("-Wno-deprecated-declarations")
        .compile("ggyc_mac_presenter");

    for fw in ["Cocoa", "CoreGraphics", "CoreMedia", "CoreVideo", "Metal", "QuartzCore", "ScreenCaptureKit", "VideoToolbox"] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }
    println!("cargo:rustc-link-lib=objc");
}
