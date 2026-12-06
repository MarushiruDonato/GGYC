/*
 * GStreamer
 * Copyright (C) 2022 Seungha Yang <seungha@centricular.com>
 *
 * This library is free software; you can redistribute it and/or
 * modify it under the terms of the GNU Library General Public
 * License as published by the Free Software Foundation; either
 * version 2 of the License, or (at your option) any later version.
 *
 * This library is distributed in the hope that it will be useful,
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
 * Library General Public License for more details.
 *
 * You should have received a copy of the GNU Library General Public
 * License along with this library; if not, write to the
 * Free Software Foundation, Inc., 51 Franklin St, Fifth Floor,
 * Boston, MA 02110-1301, USA.
 */

#pragma once

#include <gst/gst.h>
#include <gst/video/video.h>
#include <gst/d3d11/gstd3d11.h>
#include "lancapture.h"

G_BEGIN_DECLS

#define GST_TYPE_LAN_WINRT_CAPTURE (gst_lan_winrt_capture_get_type())
G_DECLARE_FINAL_TYPE (GstLanWinRTCapture, gst_lan_winrt_capture,
    GST, LAN_WINRT_CAPTURE, GstLanScreenCapture);

gboolean                gst_lan_winrt_capture_load_library (void);

GstLanScreenCapture * gst_lan_winrt_capture_new (GstD3D11Device * device,
                                                     HMONITOR monitor_handle,
                                                     HWND window_handle,
                                                     gboolean client_only,
                                                     gboolean event_mode);

G_END_DECLS

