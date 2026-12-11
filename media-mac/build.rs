fn main() {
    println!("cargo:rerun-if-changed=../native/mac-presenter/ggyc_mac_presenter.m");
    // 按目标平台判断（build.rs 本身按主机平台编译，不能用 #[cfg(target_os)]）
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    build_presenter();
}

#[cfg(target_os = "macos")]
fn build_presenter() {
    cc::Build::new()
        .file("../native/mac-presenter/ggyc_mac_presenter.m")
        .flag("-fobjc-arc")
        .flag("-Wno-deprecated-declarations")
        .compile("ggyc_mac_presenter");

    // CoreText：HUD 在非主线程用 CoreText 绘制文字
    for fw in ["Cocoa", "CoreGraphics", "CoreMedia", "CoreText", "CoreVideo", "Metal", "QuartzCore", "VideoToolbox"] {
        println!("cargo:rustc-link-lib=framework={fw}");
    }
    println!("cargo:rustc-link-lib=objc");
}

#[cfg(not(target_os = "macos"))]
fn build_presenter() {}
