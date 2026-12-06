/*
 * lan-stream: minimal replacement for gst-plugins-bad sys/d3d11/gstd3d11pluginutils.cpp
 * Functions below are copied (renamed) from upstream 1.28.7, LGPL-2.1-or-later.
 */
#ifdef HAVE_CONFIG_H
#include "config.h"
#endif

#include "lanutils.h"

GstCaps *
gst_lan_get_updated_template_caps (GstStaticCaps * template_caps)
{
  GstCaps *caps;

  g_return_val_if_fail (template_caps != NULL, NULL);

  caps = gst_static_caps_get (template_caps);
  if (!caps) {
    GST_ERROR ("Couldn't get caps from static caps");
    return NULL;
  }

  /* upstream picks the limit from the feature level, 16384 is FL 11_0+ */
  caps = gst_caps_make_writable (caps);
  gst_caps_set_simple (caps,
      "width", GST_TYPE_INT_RANGE, 1, 16384,
      "height", GST_TYPE_INT_RANGE, 1, 16384, NULL);

  return caps;
}

static GstD3DShaderModel
lan_shader_model (GstD3D11Device * device)
{
  auto handle = gst_d3d11_device_get_device_handle (device);
  if (handle->GetFeatureLevel () >= D3D_FEATURE_LEVEL_11_0)
    return GST_D3D_SM_5_0;
  return GST_D3D_SM_4_0;
}

HRESULT
gst_lan_get_pixel_shader_sample (GstD3D11Device * device,
    ID3D11PixelShader ** ps)
{
  static gint64 token = 0;

  GST_D3D11_CALL_ONCE_BEGIN {
    token = gst_d3d11_pixel_shader_token_new ();
  } GST_D3D11_CALL_ONCE_END;

  GstD3DShaderByteCode bytecode = { };
  if (!gst_d3d_plugin_shader_get_ps_blob (GST_D3D_PLUGIN_PS_SAMPLE,
          lan_shader_model (device), &bytecode)) {
    GST_ERROR_OBJECT (device, "Couldn't get compiled bytecode");
    return E_FAIL;
  }

  return gst_d3d11_device_get_pixel_shader (device, token, "PSMain_sample",
      &bytecode, ps);
}

HRESULT
gst_lan_get_vertex_shader_coord (GstD3D11Device * device,
    ID3D11VertexShader ** vs, ID3D11InputLayout ** layout)
{
  static gint64 token = 0;

  GST_D3D11_CALL_ONCE_BEGIN {
    token = gst_d3d11_vertex_shader_token_new ();
  } GST_D3D11_CALL_ONCE_END;

  GstD3DShaderByteCode bytecode = { };
  if (!gst_d3d_plugin_shader_get_vs_blob (GST_D3D_PLUGIN_VS_COORD,
          lan_shader_model (device), &bytecode)) {
    GST_ERROR_OBJECT (device, "Couldn't get compiled bytecode");
    return E_FAIL;
  }

  D3D11_INPUT_ELEMENT_DESC input_desc[2];

  input_desc[0].SemanticName = "POSITION";
  input_desc[0].SemanticIndex = 0;
  input_desc[0].Format = DXGI_FORMAT_R32G32B32_FLOAT;
  input_desc[0].InputSlot = 0;
  input_desc[0].AlignedByteOffset = D3D11_APPEND_ALIGNED_ELEMENT;
  input_desc[0].InputSlotClass = D3D11_INPUT_PER_VERTEX_DATA;
  input_desc[0].InstanceDataStepRate = 0;

  input_desc[1].SemanticName = "TEXCOORD";
  input_desc[1].SemanticIndex = 0;
  input_desc[1].Format = DXGI_FORMAT_R32G32_FLOAT;
  input_desc[1].InputSlot = 0;
  input_desc[1].AlignedByteOffset = D3D11_APPEND_ALIGNED_ELEMENT;
  input_desc[1].InputSlotClass = D3D11_INPUT_PER_VERTEX_DATA;
  input_desc[1].InstanceDataStepRate = 0;

  return gst_d3d11_device_get_vertex_shader (device, token, "VSMain_coord",
      &bytecode, input_desc, G_N_ELEMENTS (input_desc), vs, layout);
}

gboolean
gst_lan_buffer_copy_into (GstBuffer * dst, GstBuffer * src,
    const GstVideoInfo * info)
{
  GstVideoFrame in_frame, out_frame;
  gboolean ret;

  if (!gst_video_frame_map (&in_frame, (GstVideoInfo *) info, src,
          (GstMapFlags) (GST_MAP_READ | GST_VIDEO_FRAME_MAP_FLAG_NO_REF))) {
    GST_ERROR ("Invalid video buffer");
    return FALSE;
  }

  if (!gst_video_frame_map (&out_frame, (GstVideoInfo *) info, dst,
          (GstMapFlags) (GST_MAP_WRITE | GST_VIDEO_FRAME_MAP_FLAG_NO_REF))) {
    gst_video_frame_unmap (&in_frame);
    GST_ERROR ("Invalid video buffer");
    return FALSE;
  }

  ret = gst_video_frame_copy (&out_frame, &in_frame);

  gst_video_frame_unmap (&in_frame);
  gst_video_frame_unmap (&out_frame);

  return ret;
}
