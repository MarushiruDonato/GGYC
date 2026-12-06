#![cfg(windows)]

use std::path::PathBuf;

use gstreamer::prelude::*;

fn resolve_plugin_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("GGYC_GST_PLUGIN_DIR") {
        return PathBuf::from(dir);
    }
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("media-win should live under workspace root")
        .join("native")
        .join("build")
        .join("plugins")
}

fn canonical(path: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(path).expect("canonicalize should succeed")
}

#[test]
fn loads_custom_msvc_screencap_and_amf_plugins() {
    let plugin_dir = resolve_plugin_dir();
    media_win::init_gstreamer(&plugin_dir).expect("init_gstreamer should succeed");

    let (screencap_path, amf_path) =
        media_win::verify_plugins_loaded().expect("both custom plugins should be registered");

    assert_eq!(
        canonical(&screencap_path),
        canonical(&plugin_dir.join("gstlanscreencap.dll")),
        "lanscreencapsrc must come from our MSVC build"
    );
    assert_eq!(
        canonical(&amf_path),
        canonical(&plugin_dir.join("gstamfcodec.dll")),
        "amfh264enc must come from our patched MSVC build, not stock GStreamer"
    );

    let sc_factory = gstreamer::ElementFactory::find("lanscreencapsrc").unwrap();
    let sc_elem = sc_factory
        .create()
        .build()
        .expect("lanscreencapsrc element should instantiate");
    assert!(
        sc_elem.find_property("capture-mode").is_some(),
        "lanscreencapsrc should expose custom capture-mode property"
    );

    let amf_factory = gstreamer::ElementFactory::find("amfh264enc").unwrap();
    let _amf_elem = amf_factory
        .create()
        .build()
        .expect("amfh264enc element should instantiate");
}
