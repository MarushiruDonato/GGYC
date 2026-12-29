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

G_BEGIN_DECLS

#define GST_TYPE_LAN_SCREEN_CAPTURE             (gst_lan_screen_capture_get_type())
#define GST_LAN_SCREEN_CAPTURE(obj)             (G_TYPE_CHECK_INSTANCE_CAST((obj),GST_TYPE_LAN_SCREEN_CAPTURE,GstLanScreenCapture))
#define GST_LAN_SCREEN_CAPTURE_CLASS(klass)     (G_TYPE_CHECK_CLASS_CAST((klass),GST_TYPE_LAN_SCREEN_CAPTURE,GstLanScreenCaptureClass))
#define GST_LAN_SCREEN_CAPTURE_GET_CLASS(obj)   (GST_LAN_SCREEN_CAPTURE_CLASS(G_OBJECT_GET_CLASS(obj)))
#define GST_IS_LAN_SCREEN_CAPTURE(obj)          (G_TYPE_CHECK_INSTANCE_TYPE((obj),GST_TYPE_LAN_SCREEN_CAPTURE))
#define GST_IS_LAN_SCREEN_CAPTURE_CLASS(klass)  (G_TYPE_CHECK_CLASS_TYPE((klass),GST_TYPE_LAN_SCREEN_CAPTURE))
#define GST_LAN_SCREEN_CAPTURE_CAST(obj)        ((GstLanScreenCapture*)(obj))

typedef struct _GstLanScreenCapture GstLanScreenCapture;
typedef struct _GstLanScreenCaptureClass GstLanScreenCaptureClass;

#define GST_LAN_SCREEN_CAPTURE_FLOW_EXPECTED_ERROR GST_FLOW_CUSTOM_SUCCESS
#define GST_LAN_SCREEN_CAPTURE_FLOW_SIZE_CHANGED GST_FLOW_CUSTOM_SUCCESS_1
#define GST_LAN_SCREEN_CAPTURE_FLOW_UNSUPPORTED GST_FLOW_CUSTOM_ERROR

struct ShaderResource
{
  ID3D11VertexShader * vs;
  ID3D11PixelShader * ps;
  ID3D11InputLayout * layout;
  ID3D11SamplerState * sampler;
  ID3D11BlendState * blend;
  ID3D11RasterizerState * rs;
};

/* lan-stream addition: per-frame information filled by the capture backends */
typedef struct
{
  /* TRUE if new desktop content was acquired since the previous copy */
  gboolean fresh;
} GstLanCaptureInfo;

struct _GstLanScreenCapture
{
  GstObject parent;
};

struct _GstLanScreenCaptureClass
{
  GstObjectClass parent_class;

  GstFlowReturn (*prepare) (GstLanScreenCapture * capture);

  gboolean      (*get_size) (GstLanScreenCapture * capture,
                             guint * width,
                             guint * height);

  gboolean      (*unlock)          (GstLanScreenCapture * capture);

  gboolean      (*unlock_stop)     (GstLanScreenCapture * capture);

  void          (*show_border)     (GstLanScreenCapture * capture,
                                    gboolean show);

  GstFlowReturn (*do_capture)      (GstLanScreenCapture * capture,
                                    GstD3D11Device * device,
                                    ID3D11Texture2D * texture,
                                    ID3D11RenderTargetView * rtv,
                                    ShaderResource * resource,
                                    D3D11_BOX * crop_box,
                                    gboolean draw_mouse,
                                    GstLanCaptureInfo * info);

  /* lan-stream addition (event mode): block up to timeout_us until the
   * desktop produced new content.  Never holds the D3D11 device lock while
   * blocking. info->fresh tells whether new content was acquired.
   * GGYC: cancel is the caller's own unlock() event.  A backend object shared
   * by several sources must stop waiting on that, not on a flag of its own. */
  GstFlowReturn (*wait_frame)      (GstLanScreenCapture * capture,
                                    gint64 timeout_us,
                                    HANDLE cancel,
                                    GstLanCaptureInfo * info);
};

GType           gst_lan_screen_capture_get_type (void);

GstFlowReturn   gst_lan_screen_capture_prepare (GstLanScreenCapture * capture);

gboolean        gst_lan_screen_capture_get_size (GstLanScreenCapture * capture,
                                                   guint * width,
                                                   guint * height);

gboolean        gst_lan_screen_capture_unlock      (GstLanScreenCapture * capture);

gboolean        gst_lan_screen_capture_unlock_stop (GstLanScreenCapture * capture);

void            gst_lan_screen_capture_show_border (GstLanScreenCapture * capture,
                                                      gboolean show);

GstFlowReturn   gst_lan_screen_capture_do_capture  (GstLanScreenCapture * capture,
                                                      GstD3D11Device * device,
                                                      ID3D11Texture2D * texture,
                                                      ID3D11RenderTargetView * rtv,
                                                      ShaderResource * resource,
                                                      D3D11_BOX * crop_box,
                                                      gboolean draw_mouse,
                                                      GstLanCaptureInfo * info);

GstFlowReturn   gst_lan_screen_capture_wait_frame  (GstLanScreenCapture * capture,
                                                      gint64 timeout_us,
                                                      HANDLE cancel,
                                                      GstLanCaptureInfo * info);

/* QueryPerformanceCounter helpers */
gint64          gst_lan_qpc_now  (void);
gint64          gst_lan_qpc_freq (void);

HRESULT         gst_lan_screen_capture_find_output_for_monitor (HMONITOR monitor,
                                                                  IDXGIAdapter1 ** adapter,
                                                                  IDXGIOutput ** output);

HRESULT         gst_lan_screen_capture_find_primary_monitor (HMONITOR * monitor,
                                                               IDXGIAdapter1 ** adapter,
                                                               IDXGIOutput ** output);

HRESULT         gst_lan_screen_capture_find_nth_monitor (guint index,
                                                           HMONITOR * monitor,
                                                           IDXGIAdapter1 ** adapter,
                                                           IDXGIOutput ** output);

G_DEFINE_AUTOPTR_CLEANUP_FUNC(GstLanScreenCapture, gst_object_unref)

G_END_DECLS

