/*
 * lan-stream: minimal replacement for gst-plugins-bad sys/d3d11/gstd3d11pluginutils.h
 * (the upstream header pulls in most of the d3d11 plugin).  LGPL-2.1-or-later, see COPYING.
 */
#pragma once

#include <gst/gst.h>
#include <gst/video/video.h>
#include <gst/d3d11/gstd3d11.h>
#include <gst/d3d11/gstd3d11-private.h>
#include <gst/d3d11/gstd3d11device-private.h>

G_BEGIN_DECLS

GstCaps * gst_lan_get_updated_template_caps (GstStaticCaps * template_caps);

HRESULT   gst_lan_get_pixel_shader_sample   (GstD3D11Device * device,
                                             ID3D11PixelShader ** ps);

HRESULT   gst_lan_get_vertex_shader_coord   (GstD3D11Device * device,
                                             ID3D11VertexShader ** vs,
                                             ID3D11InputLayout ** layout);

/* CPU copy between two buffers described by the same GstVideoInfo */
gboolean  gst_lan_buffer_copy_into          (GstBuffer * dst, GstBuffer * src,
                                             const GstVideoInfo * info);

G_END_DECLS
