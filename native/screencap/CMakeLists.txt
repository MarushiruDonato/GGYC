cmake_minimum_required(VERSION 3.20)

file(WRITE "${CMAKE_CURRENT_BINARY_DIR}/config.h"
"#define PACKAGE \"gst-plugins-bad\"\n"
"#define VERSION \"1.28.7\"\n"
"#define GST_PACKAGE_NAME \"GGYC GStreamer screen capture\"\n"
"#define GST_PACKAGE_ORIGIN \"https://gstreamer.freedesktop.org\"\n"
"#define GETTEXT_PACKAGE \"gst-plugins-bad-1.0\"\n"
)

file(GLOB SCREENCAP_SOURCES CONFIGURE_DEPENDS "${CMAKE_CURRENT_SOURCE_DIR}/src/*.cpp")

add_library(gstlanscreencap SHARED ${SCREENCAP_SOURCES})
set_target_properties(gstlanscreencap PROPERTIES
    PREFIX ""
    CXX_STANDARD 17
    CXX_STANDARD_REQUIRED ON
)

target_compile_definitions(gstlanscreencap PRIVATE
    HAVE_CONFIG_H
    GST_USE_UNSTABLE_API
    NOMINMAX
    HAVE_WINRT_CAPTURE
    HAVE_WINMM
)

target_include_directories(gstlanscreencap PRIVATE
    "${CMAKE_CURRENT_BINARY_DIR}"
    "${CMAKE_CURRENT_SOURCE_DIR}/src"
    "${CMAKE_CURRENT_SOURCE_DIR}/src/include"
    "${GST_ROOT}/include"
    "${GST_ROOT}/include/gstreamer-1.0"
    "${GST_ROOT}/lib/gstreamer-1.0/include"
    "${GST_ROOT}/include/glib-2.0"
    "${GST_ROOT}/lib/glib-2.0/include"
)

target_link_directories(gstlanscreencap PRIVATE "${GST_ROOT}/lib")

target_link_libraries(gstlanscreencap PRIVATE
    gstreamer-1.0
    gstbase-1.0
    gstvideo-1.0
    gstd3d11-1.0
    gstd3dshader-1.0
    glib-2.0
    gobject-2.0
    gmodule-2.0
    winmm
    dxgi
    d3d11
    dxguid
    ole32
    oleaut32
    uuid
    dwmapi
    runtimeobject
)
