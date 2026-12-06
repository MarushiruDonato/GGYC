cmake_minimum_required(VERSION 3.20)
project(ggyc_native LANGUAGES CXX)

set(GST_ROOT "D:/gstreamer/1.0/msvc_x86_64" CACHE PATH "GStreamer 1.28.7 MSVC root directory")
if(NOT EXISTS "${GST_ROOT}/include/gstreamer-1.0/gst/gst.h")
    message(FATAL_ERROR "GStreamer headers not found under GST_ROOT=${GST_ROOT}")
endif()

set(GGYC_PLUGIN_OUTPUT_DIR "${CMAKE_CURRENT_SOURCE_DIR}/build/plugins" CACHE PATH "Output directory for compiled GStreamer plugins")

if(MSVC)
    add_compile_options(/utf-8)
endif()

set(CMAKE_RUNTIME_OUTPUT_DIRECTORY "${GGYC_PLUGIN_OUTPUT_DIR}")
foreach(cfg RELEASE DEBUG RELWITHDEBINFO MINSIZEREL)
    set(CMAKE_RUNTIME_OUTPUT_DIRECTORY_${cfg} "${GGYC_PLUGIN_OUTPUT_DIR}")
endforeach()

add_subdirectory(screencap)
add_subdirectory(amf)
