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

#ifdef WINAPI_PARTITION_APP
#undef WINAPI_PARTITION_APP
#endif

#define WINAPI_PARTITION_APP 1

#include "lanwinrtcapture.h"
#include "lanutils.h"
#include <gmodule.h>
#include <winstring.h>
#include <roapi.h>
#include <windows.graphics.capture.h>
#include <windows.graphics.capture.interop.h>
#include <windows.graphics.directx.direct3d11.h>
#include <windows.graphics.directx.direct3d11.interop.h>
#include <string.h>
#include <dwmapi.h>

#include <wrl.h>

#ifdef HAVE_WINMM
#include <mmsystem.h>
#endif

GST_DEBUG_CATEGORY_EXTERN (gst_lan_screen_capture_debug);
#define GST_CAT_DEFAULT gst_lan_screen_capture_debug

/* *INDENT-OFF* */
using namespace Microsoft::WRL;
using namespace ABI::Windows::Foundation;
using namespace ABI::Windows::Graphics;
using namespace ABI::Windows::Graphics::Capture;
using namespace ABI::Windows::Graphics::DirectX;
using namespace ABI::Windows::Graphics::DirectX::Direct3D11;
using namespace Windows::Graphics::DirectX::Direct3D11;

static SRWLOCK capture_list_lock = SRWLOCK_INIT;
static GList *capture_list = nullptr;

#define LAN_WINRT_CAPTURE_PROP_NAME "lan-winrt-capture"
#define WM_GST_LAN_WINRT_CAPTURE_CLOSED (WM_USER + 1)

typedef struct
{
  gboolean loaded;

  /* d3d11.dll */
  HRESULT (WINAPI * CreateDirect3D11DeviceFromDXGIDevice) (IDXGIDevice *
      dxgi_device, IInspectable ** graphics_device);

  /* combase.dll */
  HRESULT (WINAPI * RoInitialize) (RO_INIT_TYPE init_type);
  HRESULT (WINAPI * RoUninitialize) (void);
  HRESULT (WINAPI * WindowsCreateString) (PCNZWCH source_string,
      UINT32 length, HSTRING * string);
  HRESULT (WINAPI * WindowsDeleteString) (HSTRING string);
  HRESULT (WINAPI * RoGetActivationFactory) (HSTRING activatable_class_id,
      REFIID iid, void ** factory);
  DPI_AWARENESS_CONTEXT (WINAPI * SetThreadDpiAwarenessContext) (DPI_AWARENESS_CONTEXT context);
} GstD3D11WinRTVTable;

static GstD3D11WinRTVTable winrt_vtable = { FALSE, };

template < typename InterfaceType, PCNZWCH runtime_class_id >
static HRESULT
GstGetActivationFactory (InterfaceType ** factory)
{
  if (!gst_lan_winrt_capture_load_library ())
    return E_NOINTERFACE;

  HSTRING class_id_hstring;
  HRESULT hr = winrt_vtable.WindowsCreateString (runtime_class_id,
      wcslen (runtime_class_id), &class_id_hstring);

  if (FAILED (hr))
    return hr;

  hr = winrt_vtable.RoGetActivationFactory (class_id_hstring,
      IID_PPV_ARGS (factory));

  if (FAILED (hr)) {
    winrt_vtable.WindowsDeleteString (class_id_hstring);
    return hr;
  }

  return winrt_vtable.WindowsDeleteString (class_id_hstring);
}

#define CLOSE_COM(obj) G_STMT_START { \
  if (obj) { \
    ComPtr<IClosable> closable; \
    obj.As (&closable); \
    if (closable) \
      closable->Close (); \
    obj = nullptr; \
  } \
} G_STMT_END

/* FrameArrived 回调与采集对象之间的共享状态（引用计数）。回调在 lock 的
 * 共享模式下访问 self；注销时以独占模式把 self 置空，从而等待正在执行的
 * 回调结束，之后回调再也不会触碰（可能已释放的）采集对象。
 * 注意：执行 detach 的线程不得持有 self->lock，否则与回调内取 self->lock
 * 构成 AB-BA 死锁。 */
struct GstLanFrameArrivedState
{
  LONG ref;
  SRWLOCK lock;
  GstLanWinRTCapture *self;
};

static GstLanFrameArrivedState *
gst_lan_frame_arrived_state_new (GstLanWinRTCapture * self)
{
  GstLanFrameArrivedState *state = new GstLanFrameArrivedState;
  state->ref = 1;
  InitializeSRWLock (&state->lock);
  state->self = self;
  return state;
}

static void
gst_lan_frame_arrived_state_ref (GstLanFrameArrivedState * state)
{
  InterlockedIncrement (&state->ref);
}

static void
gst_lan_frame_arrived_state_unref (GstLanFrameArrivedState * state)
{
  if (InterlockedDecrement (&state->ref) == 0)
    delete state;
}

static void
gst_lan_frame_arrived_state_detach (GstLanFrameArrivedState * state)
{
  /* 独占获取：等待所有持有共享锁的回调返回 */
  AcquireSRWLockExclusive (&state->lock);
  state->self = nullptr;
  ReleaseSRWLockExclusive (&state->lock);
}

struct GstLanWinRTCaptureInner
{
  ~GstLanWinRTCaptureInner()
  {
    /* 调用方不得持有 self->lock（见 GstLanFrameArrivedState 说明） */
    if (pool && frame_arrived_token.value) {
      pool->remove_FrameArrived (frame_arrived_token);
      frame_arrived_token.value = 0;
    }
    if (frame_state) {
      gst_lan_frame_arrived_state_detach (frame_state);
      gst_lan_frame_arrived_state_unref (frame_state);
      frame_state = nullptr;
    }
    CLOSE_COM (session);
    CLOSE_COM (pool);
    CLOSE_COM (item);
    CLOSE_COM (d3d_device);
  }

  STDMETHODIMP
  OnClosed (IGraphicsCaptureItem * item, IInspectable * args)
  {
    GST_WARNING ("Item %p got closed", this);
    this->closed = true;

    return S_OK;
  }

  ComPtr < IDirect3DDevice > d3d_device;
  ComPtr < IGraphicsCaptureItem > item;
  ComPtr < IDirect3D11CaptureFramePool > pool;
  ComPtr < IGraphicsCaptureSession > session;

  EventRegistrationToken frame_arrived_token = { 0, };
  GstLanFrameArrivedState *frame_state = nullptr;
  bool closed = false;
};
/* *INDENT-ON* */

#define LOAD_SYMBOL(module,name,func) G_STMT_START { \
  if (!g_module_symbol (module, G_STRINGIFY (name), (gpointer *) &winrt_vtable.func)) { \
    GST_WARNING ("Failed to load '%s', %s", G_STRINGIFY (name), g_module_error()); \
    if (d3d11_module) \
      g_module_close (d3d11_module); \
    if (combase_module) \
      g_module_close (combase_module); \
    if (user32_module) \
      g_module_close (user32_module); \
    return; \
  } \
} G_STMT_END

gboolean
gst_lan_winrt_capture_load_library (void)
{
  static GModule *d3d11_module = nullptr;
  static GModule *combase_module = nullptr;
  static GModule *user32_module = nullptr;

  GST_D3D11_CALL_ONCE_BEGIN {
    d3d11_module = g_module_open ("d3d11.dll", G_MODULE_BIND_LAZY);
    /* Shouldn't happen... */
    if (!d3d11_module)
      return;

    combase_module = g_module_open ("combase.dll", G_MODULE_BIND_LAZY);
    if (!combase_module) {
      g_module_close (d3d11_module);
      return;
    }

    user32_module = g_module_open ("user32.dll", G_MODULE_BIND_LAZY);
    if (!user32_module) {
      g_module_close (combase_module);
      g_module_close (d3d11_module);
      return;
    }

    LOAD_SYMBOL (d3d11_module, CreateDirect3D11DeviceFromDXGIDevice,
        CreateDirect3D11DeviceFromDXGIDevice);
    LOAD_SYMBOL (combase_module, RoInitialize, RoInitialize);
    LOAD_SYMBOL (combase_module, RoUninitialize, RoUninitialize);
    LOAD_SYMBOL (combase_module, WindowsCreateString, WindowsCreateString);
    LOAD_SYMBOL (combase_module, WindowsDeleteString, WindowsDeleteString);
    LOAD_SYMBOL (combase_module, RoGetActivationFactory,
        RoGetActivationFactory);
    LOAD_SYMBOL (user32_module, SetThreadDpiAwarenessContext,
        SetThreadDpiAwarenessContext);

    winrt_vtable.loaded = TRUE;
  }
  GST_D3D11_CALL_ONCE_END;

  return winrt_vtable.loaded;
}

enum
{
  PROP_0,
  PROP_D3D11_DEVICE,
  PROP_MONITOR_HANDLE,
  PROP_WINDOW_HANDLE,
  PROP_CLIENT_ONLY,
  PROP_EVENT_MODE,
};

struct _GstLanWinRTCapture
{
  GstLanScreenCapture parent;

  GstD3D11Device *device;
  GstLanWinRTCaptureInner *inner;
  /* Reported by WGC API */
  SizeInt32 pool_size;
  /* Actual texture resolution */
  UINT width;
  UINT height;
  UINT capture_width;
  UINT capture_height;

  gboolean flushing;
  boolean show_mouse;
  boolean show_border;

  GThread *thread;
  GMainContext *context;
  GMainLoop *loop;

  CRITICAL_SECTION lock;
  CONDITION_VARIABLE cond;
  LARGE_INTEGER frequency;

  HMONITOR monitor_handle;
  HWND window_handle;
  gboolean client_only;

  HWND hidden_window;

  /* lan-stream: event mode.  FrameArrived keeps only the newest frame in
   * pending_frame; do_capture promotes it to current_frame, which stays
   * held so the same content can be re-emitted when the screen is idle. */
  gboolean event_mode;
  ComPtr < IDirect3D11CaptureFrame > *pending_frame;
  ComPtr < IDirect3D11CaptureFrame > *current_frame;
  gint64 pending_qpc;
  gint64 current_qpc;
  gboolean fresh;
  /* 采集线程开始拆除时置位（持 lock），FrameArrived 回调见到后不再写入
   * pending_frame */
  gboolean stopping;
  /* Even while stable, odd during Recreate. Protected by lock. */
  guint64 pool_epoch;
};

static void gst_lan_winrt_capture_constructed (GObject * object);
static void gst_lan_winrt_capture_dispose (GObject * object);
static void gst_lan_winrt_capture_finalize (GObject * object);
static void gst_lan_winrt_capture_set_property (GObject * object,
    guint prop_id, const GValue * value, GParamSpec * pspec);

static GstFlowReturn
gst_lan_winrt_capture_prepare (GstLanScreenCapture * capture);
static gboolean
gst_lan_winrt_capture_get_size (GstLanScreenCapture * capture,
    guint * width, guint * height);
static gboolean
gst_lan_winrt_capture_unlock (GstLanScreenCapture * capture);
static gboolean
gst_lan_winrt_capture_unlock_stop (GstLanScreenCapture * capture);
static void
gst_lan_winrt_capture_show_border (GstLanScreenCapture * capture,
    gboolean show);
static GstFlowReturn
gst_lan_winrt_capture_do_capture (GstLanScreenCapture * capture,
    GstD3D11Device * device, ID3D11Texture2D * texture,
    ID3D11RenderTargetView * rtv, ShaderResource * resource,
    D3D11_BOX * crop_box, gboolean draw_mouse, GstLanCaptureInfo * info);
static GstFlowReturn
gst_lan_winrt_capture_do_capture_event (GstLanScreenCapture * capture,
    GstD3D11Device * device, ID3D11Texture2D * texture,
    ID3D11RenderTargetView * rtv, ShaderResource * resource,
    D3D11_BOX * crop_box, gboolean draw_mouse, GstLanCaptureInfo * info);
static GstFlowReturn
gst_lan_winrt_capture_wait_frame (GstLanScreenCapture * capture,
    gint64 timeout_us, GstLanCaptureInfo * info);
static gpointer
gst_lan_winrt_capture_thread_func (GstLanWinRTCapture * self);

#define gst_lan_winrt_capture_parent_class parent_class
G_DEFINE_TYPE (GstLanWinRTCapture, gst_lan_winrt_capture,
    GST_TYPE_LAN_SCREEN_CAPTURE);

static void
gst_lan_winrt_capture_class_init (GstLanWinRTCaptureClass * klass)
{
  GObjectClass *gobject_class = G_OBJECT_CLASS (klass);
  GstLanScreenCaptureClass *capture_class =
      GST_LAN_SCREEN_CAPTURE_CLASS (klass);

  gobject_class->constructed = gst_lan_winrt_capture_constructed;
  gobject_class->dispose = gst_lan_winrt_capture_dispose;
  gobject_class->finalize = gst_lan_winrt_capture_finalize;
  gobject_class->set_property = gst_lan_winrt_capture_set_property;

  g_object_class_install_property (gobject_class, PROP_D3D11_DEVICE,
      g_param_spec_object ("d3d11device", "D3D11 Device",
          "GstD3D11Device object for operating",
          GST_TYPE_D3D11_DEVICE, (GParamFlags)
          (G_PARAM_WRITABLE | G_PARAM_CONSTRUCT_ONLY |
              G_PARAM_STATIC_STRINGS)));
  g_object_class_install_property (gobject_class, PROP_MONITOR_HANDLE,
      g_param_spec_pointer ("monitor-handle", "Monitor Handle",
          "A HMONITOR handle of monitor to capture", (GParamFlags)
          (G_PARAM_WRITABLE | G_PARAM_CONSTRUCT_ONLY |
              G_PARAM_STATIC_STRINGS)));
  g_object_class_install_property (gobject_class, PROP_WINDOW_HANDLE,
      g_param_spec_pointer ("window-handle", "Window Handle",
          "A HWND handle of window to capture", (GParamFlags)
          (G_PARAM_WRITABLE | G_PARAM_CONSTRUCT_ONLY |
              G_PARAM_STATIC_STRINGS)));
  g_object_class_install_property (gobject_class, PROP_EVENT_MODE,
      g_param_spec_boolean ("event-mode",
          "Event Mode", "Deliver frames on FrameArrived and keep the last "
          "frame for repeats", FALSE,
          (GParamFlags) (G_PARAM_WRITABLE | G_PARAM_CONSTRUCT_ONLY |
              G_PARAM_STATIC_STRINGS)));
  g_object_class_install_property (gobject_class, PROP_CLIENT_ONLY,
      g_param_spec_boolean ("client-only",
          "Client Only", "Captures only client area", FALSE,
          (GParamFlags) (G_PARAM_WRITABLE | G_PARAM_CONSTRUCT_ONLY |
              G_PARAM_STATIC_STRINGS)));

  capture_class->prepare = GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_prepare);
  capture_class->get_size =
      GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_get_size);
  capture_class->unlock = GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_unlock);
  capture_class->unlock_stop =
      GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_unlock_stop);
  capture_class->show_border =
      GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_show_border);
  capture_class->do_capture =
      GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_do_capture);
  capture_class->wait_frame =
      GST_DEBUG_FUNCPTR (gst_lan_winrt_capture_wait_frame);
}

static void
gst_lan_winrt_capture_init (GstLanWinRTCapture * self)
{
  InitializeCriticalSection (&self->lock);
  self->pending_frame = new ComPtr < IDirect3D11CaptureFrame > ();
  self->current_frame = new ComPtr < IDirect3D11CaptureFrame > ();
}

static void
gst_lan_winrt_capture_constructed (GObject * object)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (object);
  GstD3D11CSLockGuard lk (&self->lock);

  self->context = g_main_context_new ();
  self->loop = g_main_loop_new (self->context, FALSE);
  self->thread = g_thread_new ("GstLanWinRTCapture",
      (GThreadFunc) gst_lan_winrt_capture_thread_func, self);
  while (!g_main_loop_is_running (self->loop))
    SleepConditionVariableCS (&self->cond, &self->lock, INFINITE);

  G_OBJECT_CLASS (parent_class)->constructed (object);
}

static void
gst_lan_winrt_capture_dispose (GObject * object)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (object);

  if (self->loop)
    g_main_loop_quit (self->loop);

  g_clear_pointer (&self->thread, g_thread_join);
  g_clear_pointer (&self->loop, g_main_loop_unref);
  g_clear_pointer (&self->context, g_main_context_unref);

  gst_clear_object (&self->device);

  G_OBJECT_CLASS (parent_class)->dispose (object);
}

static void
gst_lan_winrt_capture_finalize (GObject * object)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (object);

  delete self->pending_frame;
  delete self->current_frame;
  DeleteCriticalSection (&self->lock);

  G_OBJECT_CLASS (parent_class)->finalize (object);
}

static void
gst_lan_winrt_capture_set_property (GObject * object, guint prop_id,
    const GValue * value, GParamSpec * pspec)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (object);

  switch (prop_id) {
    case PROP_D3D11_DEVICE:
      /* G_PARAM_CONSTRUCT_ONLY */
      self->device = (GstD3D11Device *) g_value_dup_object (value);
      break;
    case PROP_MONITOR_HANDLE:
      self->monitor_handle = (HMONITOR) g_value_get_pointer (value);
      break;
    case PROP_WINDOW_HANDLE:
      self->window_handle = (HWND) g_value_get_pointer (value);
      break;
    case PROP_CLIENT_ONLY:
      self->client_only = g_value_get_boolean (value);
      break;
    case PROP_EVENT_MODE:
      self->event_mode = g_value_get_boolean (value);
      break;
    default:
      G_OBJECT_WARN_INVALID_PROPERTY_ID (object, prop_id, pspec);
      break;
  }
}

static gboolean
gst_lan_winrt_capture_running_cb (GstLanWinRTCapture * self)
{
  GstD3D11CSLockGuard lk (&self->lock);
  WakeAllConditionVariable (&self->cond);

  return G_SOURCE_REMOVE;
}

static void
gst_lan_winrt_capture_on_frame_arrived (GstLanWinRTCapture * self,
    IDirect3D11CaptureFramePool * pool);

/* IAgileObject {94EA2B94-E9CC-49E0-C0FF-EE64CA8F5B90}: the handler can be
 * invoked from any thread without marshaling */
static const GUID lan_iid_agile_object =
    { 0x94ea2b94, 0xe9cc, 0x49e0, {0xc0, 0xff, 0xee, 0x64, 0xca, 0x8f, 0x5b, 0x90} };

class FrameArrivedHandler final :
    public ITypedEventHandler < Direct3D11CaptureFramePool *, IInspectable * >
{
public:
  explicit FrameArrivedHandler (GstLanFrameArrivedState * state) : state_ (state)
  {
    gst_lan_frame_arrived_state_ref (state_);
  }

  ~FrameArrivedHandler ()
  {
    gst_lan_frame_arrived_state_unref (state_);
  }

  STDMETHODIMP QueryInterface (REFIID riid, void **ppv) override
  {
    if (!ppv)
      return E_POINTER;

    if (IsEqualIID (riid, IID_IUnknown) ||
        IsEqualIID (riid, lan_iid_agile_object) ||
        IsEqualIID (riid,
            __uuidof (ITypedEventHandler < Direct3D11CaptureFramePool *,
                IInspectable * >))) {
      *ppv = static_cast < ITypedEventHandler < Direct3D11CaptureFramePool *,
          IInspectable * > *>(this);
      AddRef ();
      return S_OK;
    }

    *ppv = nullptr;
    return E_NOINTERFACE;
  }

  STDMETHODIMP_ (ULONG) AddRef () override
  {
    return InterlockedIncrement (&ref_);
  }

  STDMETHODIMP_ (ULONG) Release () override
  {
    ULONG r = InterlockedDecrement (&ref_);
    if (r == 0)
      delete this;
    return r;
  }

  STDMETHODIMP Invoke (IDirect3D11CaptureFramePool * pool,
      IInspectable * args) override
  {
    /* 共享锁期间 self 保证有效；已注销（self 为空）则直接返回 */
    AcquireSRWLockShared (&state_->lock);
    if (state_->self)
      gst_lan_winrt_capture_on_frame_arrived (state_->self, pool);
    ReleaseSRWLockShared (&state_->lock);
    return S_OK;
  }

private:
  GstLanFrameArrivedState *state_;
  LONG ref_ = 1;
};

static void
gst_lan_winrt_configure (GstLanWinRTCapture * self)
{
  HRESULT hr;
  GstD3D11Device *device = self->device;
  ComPtr < ID3D10Multithread > multi_thread;
  ComPtr < IGraphicsCaptureItemInterop > interop;
  ID3D11Device *device_handle;
  ComPtr < IDXGIDevice > dxgi_device;
  ComPtr < IInspectable > inspectable;
  ComPtr < IDirect3D11CaptureFramePoolStatics > pool_statics;
  ComPtr < IDirect3D11CaptureFramePoolStatics2 > pool_statics2;
  ComPtr < IGraphicsCaptureSession2 > session2;
  ComPtr < IGraphicsCaptureSession3 > session3;
  GstLanWinRTCaptureInner *inner = nullptr;

  device_handle = gst_d3d11_device_get_device_handle (device);
  hr = device_handle->QueryInterface (IID_PPV_ARGS (&multi_thread));
  if (!gst_d3d11_result (hr, device)) {
    GST_ERROR_OBJECT (self, "ID3D10Multithread interface is unavailable");
    return;
  }

  multi_thread->SetMultithreadProtected (TRUE);

  hr = GstGetActivationFactory < IGraphicsCaptureItemInterop,
      RuntimeClass_Windows_Graphics_Capture_GraphicsCaptureItem > (&interop);
  if (!gst_d3d11_result (hr, device)) {
    GST_WARNING_OBJECT (self, "IGraphicsCaptureItemInterop is not available");
    return;
  }

  inner = new GstLanWinRTCaptureInner ();

  if (self->monitor_handle) {
    hr = interop->CreateForMonitor (self->monitor_handle,
        IID_PPV_ARGS (&inner->item));
  } else if (self->window_handle) {
    hr = interop->CreateForWindow (self->window_handle,
        IID_PPV_ARGS (&inner->item));
  } else {
    g_assert_not_reached ();
    goto error;
  }

  if (!gst_d3d11_result (hr, device)) {
    GST_WARNING_OBJECT (self, "Could not create item");
    goto error;
  }

  hr = device_handle->QueryInterface (IID_PPV_ARGS (&dxgi_device));
  if (!gst_d3d11_result (hr, device)) {
    GST_WARNING_OBJECT (self, "IDXGIDevice is not available");
    goto error;
  }

  hr = winrt_vtable.CreateDirect3D11DeviceFromDXGIDevice (dxgi_device.Get (),
      &inspectable);
  if (!gst_d3d11_result (hr, device)) {
    GST_WARNING_OBJECT (self, "CreateDirect3D11DeviceFromDXGIDevice failed");
    goto error;
  }

  hr = inspectable.As (&inner->d3d_device);
  if (!gst_d3d11_result (hr, device)) {
    GST_WARNING_OBJECT (device, "IDirect3DDevice is not available");
    goto error;
  }

  hr = GstGetActivationFactory < IDirect3D11CaptureFramePoolStatics,
      RuntimeClass_Windows_Graphics_Capture_Direct3D11CaptureFramePool >
      (&pool_statics);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self,
        "IDirect3D11CaptureFramePoolStatics is not available");
    goto error;
  }

  hr = pool_statics.As (&pool_statics2);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self,
        "IDirect3D11CaptureFramePoolStatics2 is not available");
    goto error;
  }

  hr = inner->item->get_Size (&self->pool_size);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get item size");
    goto error;
  }

  self->width = self->capture_width = (UINT) self->pool_size.Width;
  self->height = self->capture_height = (UINT) self->pool_size.Height;

  if (self->window_handle && self->client_only) {
    RECT rect;
    if (!GetClientRect (self->window_handle, &rect)) {
      GST_ERROR_OBJECT (self, "Could not get client rect");
      goto error;
    }

    self->capture_width = rect.right - rect.left;
    self->capture_height = rect.bottom - rect.top;

    self->capture_width = MAX (self->capture_width, 1);
    self->capture_height = MAX (self->capture_height, 1);

    GST_DEBUG_OBJECT (self, "Client rect %d:%d:%d:%d, pool size %dx%d",
        rect.left, rect.top, rect.right, rect.bottom,
        self->width, self->height);
  }

  /* Event mode: one buffer held as the current frame, one pending, one free
   * for DWM, so DWM is never starved and the pending frame is always the
   * newest one. */
  hr = pool_statics2->CreateFreeThreaded (inner->d3d_device.Get (),
      DirectXPixelFormat::DirectXPixelFormat_B8G8R8A8UIntNormalized,
      self->event_mode ? 3 : 1, self->pool_size, &inner->pool);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not setup pool");
    goto error;
  }

  if (self->event_mode) {
    ComPtr < ITypedEventHandler < Direct3D11CaptureFramePool *,
        IInspectable * > > handler;
    inner->frame_state = gst_lan_frame_arrived_state_new (self);
    handler.Attach (new FrameArrivedHandler (inner->frame_state));
    hr = inner->pool->add_FrameArrived (handler.Get (),
        &inner->frame_arrived_token);
    if (!gst_d3d11_result (hr, self->device)) {
      GST_ERROR_OBJECT (self, "Could not register FrameArrived handler");
      goto error;
    }
  }

  hr = inner->pool->CreateCaptureSession (inner->item.Get (), &inner->session);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not create session");
    goto error;
  }

  inner->session.As (&session2);
  if (session2)
    session2->put_IsCursorCaptureEnabled (FALSE);

  inner->session.As (&session3);
  if (session3)
    session3->put_IsBorderRequired (self->show_border);

  hr = inner->session->StartCapture ();
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not start capture");
    goto error;
  }

  self->inner = inner;

  return;

error:
  if (inner)
    delete inner;
}

static LRESULT CALLBACK
gst_lan_winrt_capture_proc (HWND hwnd, UINT msg, WPARAM wparam, LPARAM lparam)
{
  GstLanWinRTCapture *self;

  if (msg == WM_CREATE) {
    self = GST_LAN_WINRT_CAPTURE (((LPCREATESTRUCTA) lparam)->lpCreateParams);

    SetPropA (hwnd, LAN_WINRT_CAPTURE_PROP_NAME, self);
  } else if (GetPropA (hwnd, LAN_WINRT_CAPTURE_PROP_NAME) &&
      msg == WM_GST_LAN_WINRT_CAPTURE_CLOSED) {
    HANDLE handle = GetPropA (hwnd, LAN_WINRT_CAPTURE_PROP_NAME);

    if (!GST_IS_LAN_WINRT_CAPTURE (handle)) {
      GST_WARNING ("%p is not d3d11window object", handle);
      return DefWindowProcA (hwnd, msg, wparam, lparam);
    }

    self = GST_LAN_WINRT_CAPTURE (handle);
    GST_INFO_OBJECT (self, "Target window got closed");
    GstD3D11CSLockGuard lk (&self->lock);
    if (self->inner)
      self->inner->closed = true;
    WakeAllConditionVariable (&self->cond);

    return 0;
  }

  return DefWindowProcA (hwnd, msg, wparam, lparam);
}

static HWND
gst_lan_winrt_create_hidden_window (GstLanWinRTCapture * self)
{
  static SRWLOCK lock = SRWLOCK_INIT;
  WNDCLASSEXA wc;
  ATOM atom;
  HINSTANCE inst = GetModuleHandle (nullptr);

  AcquireSRWLockExclusive (&lock);
  atom = GetClassInfoExA (inst, "GstLanWinRTCapture", &wc);
  if (atom == 0) {
    ZeroMemory (&wc, sizeof (WNDCLASSEXA));

    wc.cbSize = sizeof (WNDCLASSEXA);
    wc.lpfnWndProc = gst_lan_winrt_capture_proc;
    wc.hInstance = inst;
    wc.style = CS_OWNDC;
    wc.lpszClassName = "GstLanWinRTCapture";

    atom = RegisterClassExA (&wc);
    ReleaseSRWLockExclusive (&lock);

    if (atom == 0) {
      GST_ERROR_OBJECT (self, "Failed to register window class 0x%x",
          (guint) GetLastError ());
      return nullptr;
    }
  } else {
    ReleaseSRWLockExclusive (&lock);
  }

  return CreateWindowExA (0, "GstLanWinRTCapture", "GstLanWinRTCapture",
      WS_POPUP, 0, 0, 1, 1, nullptr, nullptr, inst, self);
}

static void CALLBACK
event_hook_func (HWINEVENTHOOK hook, DWORD event, HWND hwnd, LONG id_obj,
    LONG id_child, DWORD id_event_thread, DWORD event_time)
{
  if (event != EVENT_OBJECT_DESTROY || id_obj != OBJID_WINDOW ||
      id_child != INDEXID_CONTAINER || !hwnd) {
    return;
  }

  GstD3D11SRWLockGuard lk (&capture_list_lock);
  GList *iter;

  for (iter = capture_list; iter; iter = g_list_next (iter)) {
    GstLanWinRTCapture *capture = GST_LAN_WINRT_CAPTURE (iter->data);
    GstD3D11CSLockGuard capture_lk (&capture->lock);

    if (capture->hidden_window && capture->window_handle == hwnd) {
      PostMessageA (capture->hidden_window, WM_GST_LAN_WINRT_CAPTURE_CLOSED,
          0, 0);
      return;
    }
  }
}

static gboolean
gst_lan_winrt_capture_msg_cb (GIOChannel * source, GIOCondition condition,
    gpointer data)
{
  MSG msg;

  if (!PeekMessage (&msg, NULL, 0, 0, PM_REMOVE))
    return G_SOURCE_CONTINUE;

  TranslateMessage (&msg);
  DispatchMessage (&msg);

  return G_SOURCE_CONTINUE;
}

static void
gst_lan_winrt_capture_weak_ref_notify (gpointer data,
    GstLanWinRTCapture * self)
{
  GstD3D11SRWLockGuard lk (&capture_list_lock);
  capture_list = g_list_remove (capture_list, self);
}

static gpointer
gst_lan_winrt_capture_thread_func (GstLanWinRTCapture * self)
{
  GSource *source;
  GSource *msg_source = nullptr;
  GIOChannel *msg_io_channel = nullptr;
  HWINEVENTHOOK hook = nullptr;
#if HAVE_WINMM
  TIMECAPS time_caps;
  guint timer_res = 0;

  if (timeGetDevCaps (&time_caps, sizeof (TIMECAPS)) == TIMERR_NOERROR) {
    guint resolution;

    resolution = MIN (MAX (time_caps.wPeriodMin, 1), time_caps.wPeriodMax);

    if (timeBeginPeriod (resolution) == TIMERR_NOERROR)
      timer_res = resolution;
  }
#endif

  winrt_vtable.SetThreadDpiAwarenessContext
      (DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);

  QueryPerformanceFrequency (&self->frequency);

  winrt_vtable.RoInitialize (RO_INIT_MULTITHREADED);
  g_main_context_push_thread_default (self->context);

  source = g_idle_source_new ();
  g_source_set_callback (source,
      (GSourceFunc) gst_lan_winrt_capture_running_cb, self, nullptr);
  g_source_attach (source, self->context);
  g_source_unref (source);

  gst_lan_winrt_configure (self);
  if (self->inner && self->window_handle) {
    /* hold list of capture objects to send target window closed event */
    AcquireSRWLockExclusive (&capture_list_lock);
    g_object_weak_ref (G_OBJECT (self),
        (GWeakNotify) gst_lan_winrt_capture_weak_ref_notify, nullptr);
    capture_list = g_list_append (capture_list, self);
    ReleaseSRWLockExclusive (&capture_list_lock);

    self->hidden_window = gst_lan_winrt_create_hidden_window (self);
    if (self->hidden_window) {
      DWORD process_id, thread_id;

      thread_id = GetWindowThreadProcessId (self->window_handle, &process_id);
      if (thread_id) {
        hook = SetWinEventHook (EVENT_OBJECT_DESTROY, EVENT_OBJECT_DESTROY,
            nullptr, event_hook_func, process_id, thread_id,
            WINEVENT_OUTOFCONTEXT);
      }

      msg_io_channel =
          g_io_channel_win32_new_messages ((guintptr) self->hidden_window);
      msg_source = g_io_create_watch (msg_io_channel, G_IO_IN);
      g_source_set_callback (msg_source,
          (GSourceFunc) gst_lan_winrt_capture_msg_cb, self, nullptr);
      g_source_attach (msg_source, self->context);
    }
  }

  g_main_loop_run (self->loop);

  if (hook)
    UnhookWinEvent (hook);

  EnterCriticalSection (&self->lock);
  if (self->hidden_window) {
    RemovePropA (self->hidden_window, LAN_WINRT_CAPTURE_PROP_NAME);
    DestroyWindow (self->hidden_window);
    self->hidden_window = nullptr;
  }
  LeaveCriticalSection (&self->lock);

  if (msg_source) {
    g_source_destroy (msg_source);
    g_source_unref (msg_source);
  }

  if (msg_io_channel)
    g_io_channel_unref (msg_io_channel);

  /* frames must be released before the pool / device are closed.
   * 锁内只置停止标志、取出 inner 并释放帧；remove_FrameArrived / Close 在
   * 锁外进行（~GstLanWinRTCaptureInner），避免与正在等 self->lock 的
   * FrameArrived 回调形成 AB-BA 死锁。 */
  GstLanWinRTCaptureInner *inner = nullptr;
  {
    GstD3D11CSLockGuard lk (&self->lock);
    self->stopping = TRUE;
    WakeAllConditionVariable (&self->cond);
    while (self->pool_epoch & 1)
      SleepConditionVariableCS (&self->cond, &self->lock, INFINITE);
    inner = self->inner;
    self->inner = nullptr;
    self->pending_frame->Reset ();
    self->current_frame->Reset ();
  }

  if (inner)
    delete inner;

  g_main_context_pop_thread_default (self->context);
  winrt_vtable.RoUninitialize ();

#if HAVE_WINMM
  if (timer_res != 0)
    timeEndPeriod (timer_res);
#endif

  return nullptr;
}

static GstFlowReturn
gst_lan_winrt_capture_prepare (GstLanScreenCapture * capture)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);

  GstD3D11CSLockGuard lk (&self->lock);
  if (!self->inner || self->stopping)
    return GST_FLOW_FLUSHING;

  return GST_FLOW_OK;
}

static gboolean
gst_lan_winrt_capture_get_size (GstLanScreenCapture * capture,
    guint * width, guint * height)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);

  GstD3D11CSLockGuard lk (&self->lock);
  *width = self->capture_width;
  *height = self->capture_height;

  return TRUE;
}

static gboolean
gst_lan_winrt_capture_unlock (GstLanScreenCapture * capture)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  GstD3D11CSLockGuard lk (&self->lock);

  self->flushing = TRUE;
  WakeAllConditionVariable (&self->cond);

  return TRUE;
}

static gboolean
gst_lan_winrt_capture_unlock_stop (GstLanScreenCapture * capture)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  GstD3D11CSLockGuard lk (&self->lock);

  self->flushing = FALSE;
  WakeAllConditionVariable (&self->cond);

  return TRUE;
}

static void
gst_lan_winrt_capture_show_border (GstLanScreenCapture * capture,
    gboolean show)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  GstD3D11CSLockGuard lk (&self->lock);

  self->show_border = show;
  if (self->inner && self->inner->session) {
    ComPtr < IGraphicsCaptureSession3 > session3;
    self->inner->session.As (&session3);

    if (session3)
      session3->put_IsBorderRequired (self->show_border);
  }
}

/* Called with self->lock held once. No callback or COM call may be
 * awaited under that lock. Shutdown observes the odd epoch before detaching
 * inner. The local COM references protect both objects across the unlock. */
static GstFlowReturn
gst_lan_winrt_capture_resize (GstLanWinRTCapture * self, SizeInt32 size)
{
  if (size.Width <= 0 || size.Height <= 0)
    return GST_LAN_SCREEN_CAPTURE_FLOW_EXPECTED_ERROR;
  if (self->stopping || !self->inner || (self->pool_epoch & 1))
    return GST_FLOW_FLUSHING;
  auto pool = self->inner->pool;
  auto device = self->inner->d3d_device;
  auto state = self->inner->frame_state;
  const int buffers = self->event_mode ? 3 : 1;
  ++self->pool_epoch;
  LeaveCriticalSection (&self->lock);
  /* No pre-resize callback may still be draining the pool when Recreate
   * starts. New callbacks see the odd epoch. Do not hold either lock
   * across Recreate, which may itself dispatch or wait on callbacks. */
  if (state) {
    AcquireSRWLockExclusive (&state->lock);
    ReleaseSRWLockExclusive (&state->lock);
  }
  HRESULT hr = pool->Recreate (device.Get (),
      DirectXPixelFormat::DirectXPixelFormat_B8G8R8A8UIntNormalized,
      buffers, size);
  EnterCriticalSection (&self->lock);
  ++self->pool_epoch;
  WakeAllConditionVariable (&self->cond);
  if (self->stopping || self->flushing)
    return GST_FLOW_FLUSHING;
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not recreate capture pool");
    return GST_FLOW_ERROR;
  }
  self->pool_size = size;
  if (state) {
    /* A notification during Recreate may be the last one for a static
     * desktop. Drain once after publishing the new generation. */
    gst_lan_frame_arrived_state_ref (state);
    LeaveCriticalSection (&self->lock);
    AcquireSRWLockShared (&state->lock);
    if (state->self)
      gst_lan_winrt_capture_on_frame_arrived (state->self, pool.Get ());
    ReleaseSRWLockShared (&state->lock);
    gst_lan_frame_arrived_state_unref (state);
    EnterCriticalSection (&self->lock);
    if (self->stopping || self->flushing)
      return GST_FLOW_FLUSHING;
  }
  return GST_FLOW_OK;
}

static GstFlowReturn
gst_lan_winrt_capture_do_capture (GstLanScreenCapture * capture,
    GstD3D11Device * device, ID3D11Texture2D * texture,
    ID3D11RenderTargetView * rtv, ShaderResource * resource,
    D3D11_BOX * crop_box, gboolean draw_mouse, GstLanCaptureInfo * info)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  if (self->event_mode)
    return gst_lan_winrt_capture_do_capture_event (capture, device, texture,
        rtv, resource, crop_box, draw_mouse, info);

  ComPtr < IDirect3D11CaptureFrame > frame;
  ComPtr < IDirect3DSurface > surface;
  ComPtr < IDirect3DDxgiInterfaceAccess > access;
  ComPtr < ID3D11Texture2D > captured_texture;
  ID3D11DeviceContext *context_handle;
  SizeInt32 size;
  HRESULT hr;
  LARGE_INTEGER now;
  LONGLONG timeout;
  D3D11_TEXTURE2D_DESC desc;
  gboolean size_changed = FALSE;
  D3D11_BOX box = *crop_box;

  GstD3D11CSLockGuard lk (&self->lock);
  GstLanWinRTCaptureInner *inner = self->inner;
  if (self->stopping || !inner)
    return GST_FLOW_FLUSHING;
again:
  frame = nullptr;
  surface = nullptr;
  access = nullptr;
  captured_texture = nullptr;

  if (inner->closed) {
    GST_ERROR_OBJECT (self, "Item was closed");
    return GST_FLOW_ERROR;
  }

  if (self->flushing) {
    GST_INFO_OBJECT (self, "We are flushing");
    return GST_FLOW_FLUSHING;
  }

  if ((draw_mouse && !self->show_mouse) || (!draw_mouse && self->show_mouse)) {
    ComPtr < IGraphicsCaptureSession2 > session2;
    self->show_mouse = draw_mouse;

    inner->session.As (&session2);
    if (session2) {
      hr = session2->put_IsCursorCaptureEnabled (draw_mouse);
      if (!gst_d3d11_result (hr, self->device))
        GST_DEBUG_OBJECT (self, "Could not set IsCursorCaptureEnabled");
    } else {
      GST_LOG_OBJECT (self, "IGraphicsCaptureSession2 is not available");
    }
  }

  /* Magic number 5 sec timeout */
  QueryPerformanceCounter (&now);
  timeout = now.QuadPart + 5 * self->frequency.QuadPart;

  do {
    hr = inner->pool->TryGetNextFrame (&frame);
    if (frame)
      break;

    if (!gst_d3d11_result (hr, self->device)) {
      GST_ERROR_OBJECT (self, "Could not capture frame");
      return GST_FLOW_ERROR;
    }

    SleepConditionVariableCS (&self->cond, &self->lock, 1);
    if (self->stopping || self->inner != inner)
      return GST_FLOW_FLUSHING;
    QueryPerformanceCounter (&now);
  } while (!inner->closed && !self->flushing && now.QuadPart < timeout);

  if (self->flushing) {
    GST_INFO_OBJECT (self, "We are flushing");
    return GST_FLOW_FLUSHING;
  }

  if (inner->closed) {
    GST_WARNING_OBJECT (self, "Capture item was closed");
    return GST_FLOW_ERROR;
  }

  if (!frame) {
    GST_WARNING_OBJECT (self, "No frame available");
    return GST_LAN_SCREEN_CAPTURE_FLOW_EXPECTED_ERROR;
  }

  hr = frame->get_ContentSize (&size);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get content size");
    return GST_FLOW_ERROR;
  }

  if (size.Width != self->pool_size.Width ||
      size.Height != self->pool_size.Height) {
    GST_DEBUG_OBJECT (self, "Size changed %dx%d -> %dx%d",
        self->pool_size.Width, self->pool_size.Height, size.Width, size.Height);
    frame = nullptr;
    GstFlowReturn resize_ret = gst_lan_winrt_capture_resize (self, size);
    if (resize_ret != GST_FLOW_OK)
      return resize_ret;
    size_changed = TRUE;
    goto again;
  }

  hr = frame->get_Surface (&surface);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get IDirect3DSurface");
    return GST_FLOW_ERROR;
  }

  hr = surface.As (&access);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get IDirect3DDxgiInterfaceAccess");
    return GST_FLOW_ERROR;
  }

  hr = access->GetInterface (IID_PPV_ARGS (&captured_texture));
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get texture from frame");
    return GST_FLOW_ERROR;
  }

  /* XXX: actual texture size can be different from reported pool size */
  captured_texture->GetDesc (&desc);
  if (desc.Width != self->width || desc.Height != self->height) {
    GST_DEBUG_OBJECT (self, "Texture size changed %dx%d -> %dx%d",
        self->width, self->height, desc.Width, desc.Height);
    self->width = desc.Width;
    self->height = desc.Height;
    if (!self->window_handle || !self->client_only) {
      self->capture_width = self->width;
      self->capture_height = self->height;
    }

    size_changed = TRUE;
  }

  if (self->window_handle && self->client_only) {
    RECT client_rect, bound_rect;
    POINT client_pos = { 0, };
    UINT width, height;
    DPI_AWARENESS_CONTEXT prev;
    BOOL ret;

    prev = winrt_vtable.SetThreadDpiAwarenessContext
        (DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
    ret = GetClientRect (self->window_handle, &client_rect) &&
        DwmGetWindowAttribute (self->window_handle,
        DWMWA_EXTENDED_FRAME_BOUNDS, &bound_rect, sizeof (RECT)) == S_OK &&
        ClientToScreen (self->window_handle, &client_pos);

    if (prev)
      winrt_vtable.SetThreadDpiAwarenessContext (prev);

    if (!ret) {
      GST_ERROR_OBJECT (self, "Could not get client rect");
      return GST_FLOW_ERROR;
    }

    width = client_rect.right - client_rect.left;
    height = client_rect.bottom - client_rect.top;

    width = MAX (width, 1);
    height = MAX (height, 1);

    if (self->capture_width != width || self->capture_height != height) {
      GST_DEBUG_OBJECT (self, "Client rect size changed %dx%d -> %dx%d",
          self->capture_width, self->capture_height, width, height);
      self->capture_width = width;
      self->capture_height = height;
      size_changed = TRUE;
    } else {
      UINT x_offset = 0;
      UINT y_offset = 0;

      GST_LOG_OBJECT (self, "bound-rect: %d:%d:%d:%d, "
          "client-rect: %d:%d:%d:%d, client-upper-left: %d:%d",
          bound_rect.left, bound_rect.top, bound_rect.right, bound_rect.bottom,
          client_rect.left, client_rect.top, client_rect.right,
          client_rect.bottom, client_pos.x, client_pos.y);

      if (client_pos.x > bound_rect.left)
        x_offset = client_pos.x - bound_rect.left;

      if (client_pos.y > bound_rect.top)
        y_offset = client_pos.y - bound_rect.top;

      box.left += x_offset;
      box.top += y_offset;

      box.right += x_offset;
      box.bottom += y_offset;

      /* left and top is inclusive */
      box.left = MIN (desc.Width - 1, box.left);
      box.top = MIN (desc.Height - 1, box.top);

      box.right = MIN (desc.Width, box.right);
      box.bottom = MIN (desc.Height, box.bottom);
    }
  }

  if (size_changed)
    return GST_LAN_SCREEN_CAPTURE_FLOW_SIZE_CHANGED;

  context_handle = gst_d3d11_device_get_device_context_handle (self->device);
  GstD3D11DeviceLockGuard device_lk (self->device);
  context_handle->CopySubresourceRegion (texture, 0, 0, 0, 0,
      captured_texture.Get (), 0, &box);

  if (info) {
    info->fresh = TRUE;
    info->content_qpc = 0;
  }

  return GST_FLOW_OK;
}

/* lan-stream: event mode do_capture.  Never waits for new content once a
 * frame exists: the newest pending frame (if any) becomes the current frame,
 * otherwise the current frame is copied again (idle repeat). */
static GstFlowReturn
gst_lan_winrt_capture_do_capture_event (GstLanScreenCapture * capture,
    GstD3D11Device * device, ID3D11Texture2D * texture,
    ID3D11RenderTargetView * rtv, ShaderResource * resource,
    D3D11_BOX * crop_box, gboolean draw_mouse, GstLanCaptureInfo * info)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  ComPtr < IDirect3D11CaptureFrame > frame;
  ComPtr < IDirect3DSurface > surface;
  ComPtr < IDirect3DDxgiInterfaceAccess > access;
  ComPtr < ID3D11Texture2D > captured_texture;
  ID3D11DeviceContext *context_handle;
  SizeInt32 size;
  HRESULT hr;
  LARGE_INTEGER now;
  LONGLONG timeout;
  D3D11_TEXTURE2D_DESC desc;
  gboolean size_changed = FALSE;
  D3D11_BOX box = *crop_box;

  GstD3D11CSLockGuard lk (&self->lock);
  GstLanWinRTCaptureInner *inner = self->inner;
  if (self->stopping || !inner)
    return GST_FLOW_FLUSHING;
again:
  frame = nullptr;
  surface = nullptr;
  access = nullptr;
  captured_texture = nullptr;

  if (inner->closed) {
    GST_ERROR_OBJECT (self, "Item was closed");
    return GST_FLOW_ERROR;
  }

  if (self->flushing) {
    GST_INFO_OBJECT (self, "We are flushing");
    return GST_FLOW_FLUSHING;
  }

  if ((draw_mouse && !self->show_mouse) || (!draw_mouse && self->show_mouse)) {
    ComPtr < IGraphicsCaptureSession2 > session2;
    self->show_mouse = draw_mouse;

    inner->session.As (&session2);
    if (session2) {
      hr = session2->put_IsCursorCaptureEnabled (draw_mouse);
      if (!gst_d3d11_result (hr, self->device))
        GST_DEBUG_OBJECT (self, "Could not set IsCursorCaptureEnabled");
    }
  }

  /* Wait only for the very first frame (or after a size change) */
  QueryPerformanceCounter (&now);
  timeout = now.QuadPart + 5 * self->frequency.QuadPart;
  while (!*self->pending_frame && !*self->current_frame && !inner->closed &&
      !self->flushing && now.QuadPart < timeout) {
    SleepConditionVariableCS (&self->cond, &self->lock, 5);
    if (self->stopping || self->inner != inner)
      return GST_FLOW_FLUSHING;
    QueryPerformanceCounter (&now);
  }

  if (self->flushing) {
    GST_INFO_OBJECT (self, "We are flushing");
    return GST_FLOW_FLUSHING;
  }

  if (inner->closed) {
    GST_WARNING_OBJECT (self, "Capture item was closed");
    return GST_FLOW_ERROR;
  }

  if (*self->pending_frame) {
    *self->current_frame = *self->pending_frame;
    self->pending_frame->Reset ();
    self->current_qpc = self->pending_qpc;
    self->fresh = TRUE;
  }

  frame = *self->current_frame;
  if (!frame) {
    GST_WARNING_OBJECT (self, "No frame available");
    return GST_LAN_SCREEN_CAPTURE_FLOW_EXPECTED_ERROR;
  }

  hr = frame->get_ContentSize (&size);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get content size");
    return GST_FLOW_ERROR;
  }

  if (size.Width != self->pool_size.Width ||
      size.Height != self->pool_size.Height) {
    GST_DEBUG_OBJECT (self, "Size changed %dx%d -> %dx%d",
        self->pool_size.Width, self->pool_size.Height, size.Width, size.Height);
    frame = nullptr;
    self->current_frame->Reset ();
    self->pending_frame->Reset ();
    self->fresh = FALSE;
    /* 必须与 configure 中事件模式的缓冲数一致（3）：若缩为 1，该缓冲被
     * current_frame 持有后 DWM 无空闲缓冲，FrameArrived 将永不再触发 */
    GstFlowReturn resize_ret = gst_lan_winrt_capture_resize (self, size);
    if (resize_ret != GST_FLOW_OK)
      return resize_ret;
    size_changed = TRUE;
    goto again;
  }

  hr = frame->get_Surface (&surface);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get IDirect3DSurface");
    return GST_FLOW_ERROR;
  }

  hr = surface.As (&access);
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get IDirect3DDxgiInterfaceAccess");
    return GST_FLOW_ERROR;
  }

  hr = access->GetInterface (IID_PPV_ARGS (&captured_texture));
  if (!gst_d3d11_result (hr, self->device)) {
    GST_ERROR_OBJECT (self, "Could not get texture from frame");
    return GST_FLOW_ERROR;
  }

  /* XXX: actual texture size can be different from reported pool size */
  captured_texture->GetDesc (&desc);
  if (desc.Width != self->width || desc.Height != self->height) {
    GST_DEBUG_OBJECT (self, "Texture size changed %dx%d -> %dx%d",
        self->width, self->height, desc.Width, desc.Height);
    self->width = desc.Width;
    self->height = desc.Height;
    if (!self->window_handle || !self->client_only) {
      self->capture_width = self->width;
      self->capture_height = self->height;
    }

    size_changed = TRUE;
  }

  if (self->window_handle && self->client_only) {
    RECT client_rect, bound_rect;
    POINT client_pos = { 0, };
    UINT width, height;
    DPI_AWARENESS_CONTEXT prev;
    BOOL ret;

    prev = winrt_vtable.SetThreadDpiAwarenessContext
        (DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE);
    ret = GetClientRect (self->window_handle, &client_rect) &&
        DwmGetWindowAttribute (self->window_handle,
        DWMWA_EXTENDED_FRAME_BOUNDS, &bound_rect, sizeof (RECT)) == S_OK &&
        ClientToScreen (self->window_handle, &client_pos);

    if (prev)
      winrt_vtable.SetThreadDpiAwarenessContext (prev);

    if (!ret) {
      GST_ERROR_OBJECT (self, "Could not get client rect");
      return GST_FLOW_ERROR;
    }

    width = client_rect.right - client_rect.left;
    height = client_rect.bottom - client_rect.top;

    width = MAX (width, 1);
    height = MAX (height, 1);

    if (self->capture_width != width || self->capture_height != height) {
      GST_DEBUG_OBJECT (self, "Client rect size changed %dx%d -> %dx%d",
          self->capture_width, self->capture_height, width, height);
      self->capture_width = width;
      self->capture_height = height;
      size_changed = TRUE;
    } else {
      UINT x_offset = 0;
      UINT y_offset = 0;

      GST_LOG_OBJECT (self, "bound-rect: %d:%d:%d:%d, "
          "client-rect: %d:%d:%d:%d, client-upper-left: %d:%d",
          bound_rect.left, bound_rect.top, bound_rect.right, bound_rect.bottom,
          client_rect.left, client_rect.top, client_rect.right,
          client_rect.bottom, client_pos.x, client_pos.y);

      if (client_pos.x > bound_rect.left)
        x_offset = client_pos.x - bound_rect.left;

      if (client_pos.y > bound_rect.top)
        y_offset = client_pos.y - bound_rect.top;

      box.left += x_offset;
      box.top += y_offset;

      box.right += x_offset;
      box.bottom += y_offset;

      /* left and top is inclusive */
      box.left = MIN (desc.Width - 1, box.left);
      box.top = MIN (desc.Height - 1, box.top);

      box.right = MIN (desc.Width, box.right);
      box.bottom = MIN (desc.Height, box.bottom);
    }
  }

  if (size_changed)
    return GST_LAN_SCREEN_CAPTURE_FLOW_SIZE_CHANGED;

  context_handle = gst_d3d11_device_get_device_context_handle (self->device);
  GstD3D11DeviceLockGuard device_lk (self->device);
  context_handle->CopySubresourceRegion (texture, 0, 0, 0, 0,
      captured_texture.Get (), 0, &box);

  if (info) {
    info->fresh = self->fresh;
    info->content_qpc = self->current_qpc;
  }
  self->fresh = FALSE;

  return GST_FLOW_OK;
}

static void
gst_lan_winrt_capture_on_frame_arrived (GstLanWinRTCapture * self,
    IDirect3D11CaptureFramePool * pool)
{
  ComPtr < IDirect3D11CaptureFrame > newest;
  TimeSpan rel = { 0, };
  gint64 qpc = 0;

  guint64 epoch;
  {
    GstD3D11CSLockGuard lk (&self->lock);
    if (self->stopping || (self->pool_epoch & 1))
      return;
    epoch = self->pool_epoch;
  }

  /* Drain: only the newest frame is of interest, older ones go straight back
   * to the pool */
  for (;;) {
    ComPtr < IDirect3D11CaptureFrame > frame;
    HRESULT hr = pool->TryGetNextFrame (&frame);
    if (FAILED (hr) || !frame)
      break;
    newest = frame;
  }

  if (!newest)
    return;

  /* SystemRelativeTime is in 100ns units on the QueryPerformanceCounter
   * timeline */
  if (SUCCEEDED (newest->get_SystemRelativeTime (&rel))) {
    gint64 freq = gst_lan_qpc_freq ();
    qpc = (rel.Duration / 10000000) * freq +
        (rel.Duration % 10000000) * freq / 10000000;
  }
  if (!qpc)
    qpc = gst_lan_qpc_now ();

  {
    GstD3D11CSLockGuard lk (&self->lock);
    /* 正在拆除：不再写入 pending_frame，newest 在锁外随作用域释放 */
    if (self->stopping || self->pool_epoch != epoch ||
        qpc < self->current_qpc || (*self->pending_frame && qpc < self->pending_qpc))
      return;
    std::swap (*self->pending_frame, newest);
    self->pending_qpc = qpc;
    WakeAllConditionVariable (&self->cond);
  }
  /* the replaced (older) frame, if any, is released here, outside the lock */
}

static GstFlowReturn
gst_lan_winrt_capture_wait_frame (GstLanScreenCapture * capture,
    gint64 timeout_us, GstLanCaptureInfo * info)
{
  GstLanWinRTCapture *self = GST_LAN_WINRT_CAPTURE (capture);
  const gint64 freq = gst_lan_qpc_freq ();
  const gint64 deadline = gst_lan_qpc_now () + timeout_us * freq / 1000000;

  if (info) {
    info->fresh = FALSE;
    info->content_qpc = 0;
  }

  if (!self->event_mode)
    return GST_FLOW_OK;

  GstD3D11CSLockGuard lk (&self->lock);
  for (;;) {
    gint64 remaining_us;

    if (self->stopping || !self->inner)
      return GST_FLOW_FLUSHING;
    if (self->inner->closed)
      return GST_FLOW_ERROR;

    if (self->flushing)
      return GST_FLOW_FLUSHING;

    if (*self->pending_frame) {
      if (info) {
        info->fresh = TRUE;
        info->content_qpc = self->pending_qpc;
      }
      return GST_FLOW_OK;
    }

    remaining_us = (deadline - gst_lan_qpc_now ()) * 1000000 / freq;
    if (remaining_us <= 0)
      return GST_FLOW_OK;

    /* woken by FrameArrived or unlock() */
    SleepConditionVariableCS (&self->cond, &self->lock,
        (DWORD) ((remaining_us + 999) / 1000));
  }
}

GstLanScreenCapture *
gst_lan_winrt_capture_new (GstD3D11Device * device, HMONITOR monitor_handle,
    HWND window_handle, gboolean client_only, gboolean event_mode)
{
  GstLanWinRTCapture *self;

  if (window_handle && !IsWindow (window_handle)) {
    GST_WARNING_OBJECT (device, "Not a valid window handle");
    return nullptr;
  }

  if (!gst_lan_winrt_capture_load_library ())
    return nullptr;

  self = (GstLanWinRTCapture *) g_object_new (GST_TYPE_LAN_WINRT_CAPTURE,
      "d3d11device", device, "monitor-handle", (gpointer) monitor_handle,
      "window-handle", (gpointer) window_handle, "client-only", client_only,
      "event-mode", event_mode, nullptr);

  if (!self->inner) {
    gst_clear_object (&self);
    return nullptr;
  }

  gst_object_ref_sink (self);

  return GST_LAN_SCREEN_CAPTURE_CAST (self);
}
