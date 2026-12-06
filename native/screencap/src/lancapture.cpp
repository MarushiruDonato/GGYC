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

#ifdef HAVE_CONFIG_H
#include "config.h"
#endif

#include "lancapture.h"
#include "lanutils.h"
#include <string.h>

#include <wrl.h>

GST_DEBUG_CATEGORY_EXTERN (gst_lan_screen_capture_debug);
#define GST_CAT_DEFAULT gst_lan_screen_capture_debug

/* *INDENT-OFF* */
using namespace Microsoft::WRL;
/* *INDENT-ON* */

#define gst_lan_screen_capture_parent_class parent_class
G_DEFINE_ABSTRACT_TYPE (GstLanScreenCapture, gst_lan_screen_capture,
    GST_TYPE_OBJECT);

static void
gst_lan_screen_capture_class_init (GstLanScreenCaptureClass * klass)
{
}

static void
gst_lan_screen_capture_init (GstLanScreenCapture * self)
{
}

GstFlowReturn
gst_lan_screen_capture_prepare (GstLanScreenCapture * capture)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), GST_FLOW_ERROR);

  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);
  g_assert (klass->prepare);

  return klass->prepare (capture);
}

gboolean
gst_lan_screen_capture_get_size (GstLanScreenCapture * capture,
    guint * width, guint * height)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), FALSE);
  g_return_val_if_fail (width != nullptr, FALSE);
  g_return_val_if_fail (height != nullptr, FALSE);

  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);
  g_assert (klass->get_size);

  return klass->get_size (capture, width, height);
}

gboolean
gst_lan_screen_capture_unlock (GstLanScreenCapture * capture)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), FALSE);
  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);

  if (klass->unlock)
    return klass->unlock (capture);

  return TRUE;
}

gboolean
gst_lan_screen_capture_unlock_stop (GstLanScreenCapture * capture)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), FALSE);
  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);

  if (klass->unlock_stop)
    return klass->unlock_stop (capture);

  return TRUE;
}

void
gst_lan_screen_capture_show_border (GstLanScreenCapture * capture,
    gboolean show)
{
  GstLanScreenCaptureClass *klass;

  g_return_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture));
  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);

  if (klass->show_border)
    klass->show_border (capture, show);
}

GstFlowReturn
gst_lan_screen_capture_do_capture (GstLanScreenCapture * capture,
    GstD3D11Device * device, ID3D11Texture2D * texture,
    ID3D11RenderTargetView * rtv, ShaderResource * resource,
    D3D11_BOX * crop_box, gboolean draw_mouse, GstLanCaptureInfo * info)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), GST_FLOW_ERROR);
  g_return_val_if_fail (texture != nullptr, GST_FLOW_ERROR);

  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);
  g_assert (klass->do_capture);

  return klass->do_capture (capture, device, texture, rtv,
      resource, crop_box, draw_mouse, info);
}

GstFlowReturn
gst_lan_screen_capture_wait_frame (GstLanScreenCapture * capture,
    gint64 timeout_us, GstLanCaptureInfo * info)
{
  GstLanScreenCaptureClass *klass;

  g_return_val_if_fail (GST_IS_LAN_SCREEN_CAPTURE (capture), GST_FLOW_ERROR);

  klass = GST_LAN_SCREEN_CAPTURE_GET_CLASS (capture);
  if (!klass->wait_frame) {
    if (info) {
      info->fresh = FALSE;
      info->content_qpc = 0;
    }
    return GST_FLOW_OK;
  }

  return klass->wait_frame (capture, timeout_us, info);
}

gint64
gst_lan_qpc_freq (void)
{
  static gint64 freq = 0;

  if (!freq) {
    LARGE_INTEGER f;
    QueryPerformanceFrequency (&f);
    freq = f.QuadPart;
  }

  return freq;
}

gint64
gst_lan_qpc_now (void)
{
  LARGE_INTEGER now;
  QueryPerformanceCounter (&now);
  return now.QuadPart;
}

HRESULT
gst_lan_screen_capture_find_output_for_monitor (HMONITOR monitor,
    IDXGIAdapter1 ** adapter, IDXGIOutput ** output)
{
  ComPtr < IDXGIFactory1 > factory;
  HRESULT hr = S_OK;

  g_return_val_if_fail (monitor != nullptr, E_INVALIDARG);

  hr = CreateDXGIFactory1 (IID_PPV_ARGS (&factory));
  if (FAILED (hr))
    return hr;

  for (UINT adapter_idx = 0;; adapter_idx++) {
    ComPtr < IDXGIAdapter1 > adapter_tmp;

    hr = factory->EnumAdapters1 (adapter_idx, &adapter_tmp);
    if (FAILED (hr))
      break;

    for (UINT output_idx = 0;; output_idx++) {
      ComPtr < IDXGIOutput > output_tmp;
      DXGI_OUTPUT_DESC desc;

      hr = adapter_tmp->EnumOutputs (output_idx, &output_tmp);
      if (FAILED (hr))
        break;

      hr = output_tmp->GetDesc (&desc);
      if (FAILED (hr))
        continue;

      if (desc.Monitor == monitor) {
        if (adapter)
          *adapter = adapter_tmp.Detach ();
        if (output)
          *output = output_tmp.Detach ();

        return S_OK;
      }
    }
  }

  return E_FAIL;
}

HRESULT
gst_lan_screen_capture_find_primary_monitor (HMONITOR * monitor,
    IDXGIAdapter1 ** adapter, IDXGIOutput ** output)
{
  ComPtr < IDXGIFactory1 > factory;
  HRESULT hr = S_OK;

  hr = CreateDXGIFactory1 (IID_PPV_ARGS (&factory));
  if (FAILED (hr))
    return hr;

  for (UINT adapter_idx = 0;; adapter_idx++) {
    ComPtr < IDXGIAdapter1 > adapter_tmp;

    hr = factory->EnumAdapters1 (adapter_idx, &adapter_tmp);
    if (FAILED (hr))
      break;

    for (UINT output_idx = 0;; output_idx++) {
      ComPtr < IDXGIOutput > output_tmp;
      DXGI_OUTPUT_DESC desc;
      MONITORINFOEXW minfo;

      hr = adapter_tmp->EnumOutputs (output_idx, &output_tmp);
      if (FAILED (hr))
        break;

      hr = output_tmp->GetDesc (&desc);
      if (FAILED (hr))
        continue;

      minfo.cbSize = sizeof (MONITORINFOEXW);
      if (!GetMonitorInfoW (desc.Monitor, &minfo))
        continue;

      if ((minfo.dwFlags & MONITORINFOF_PRIMARY) != 0) {
        if (monitor)
          *monitor = desc.Monitor;
        if (adapter)
          *adapter = adapter_tmp.Detach ();
        if (output)
          *output = output_tmp.Detach ();

        return S_OK;
      }
    }
  }

  return E_FAIL;
}

HRESULT
gst_lan_screen_capture_find_nth_monitor (guint index, HMONITOR * monitor,
    IDXGIAdapter1 ** adapter, IDXGIOutput ** output)
{
  ComPtr < IDXGIFactory1 > factory;
  HRESULT hr = S_OK;
  guint num_found = 0;

  hr = CreateDXGIFactory1 (IID_PPV_ARGS (&factory));
  if (FAILED (hr))
    return hr;

  for (UINT adapter_idx = 0;; adapter_idx++) {
    ComPtr < IDXGIAdapter1 > adapter_tmp;

    hr = factory->EnumAdapters1 (adapter_idx, &adapter_tmp);
    if (FAILED (hr))
      break;

    for (UINT output_idx = 0;; output_idx++) {
      ComPtr < IDXGIOutput > output_tmp;
      DXGI_OUTPUT_DESC desc;
      MONITORINFOEXW minfo;

      hr = adapter_tmp->EnumOutputs (output_idx, &output_tmp);
      if (FAILED (hr))
        break;

      hr = output_tmp->GetDesc (&desc);
      if (FAILED (hr))
        continue;

      minfo.cbSize = sizeof (MONITORINFOEXW);
      if (!GetMonitorInfoW (desc.Monitor, &minfo))
        continue;

      if (num_found == index) {
        if (monitor)
          *monitor = desc.Monitor;
        if (adapter)
          *adapter = adapter_tmp.Detach ();
        if (output)
          *output = output_tmp.Detach ();

        return S_OK;
      }

      num_found++;
    }
  }

  return E_FAIL;
}
