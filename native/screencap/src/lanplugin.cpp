/*
 * lan-stream: plugin registration for lanscreencapsrc.
 * LGPL-2.1-or-later, see ../COPYING.
 */
#ifdef HAVE_CONFIG_H
#include "config.h"
#endif

#include "lancapturesrc.h"

GST_DEBUG_CATEGORY (gst_lan_screen_capture_debug);

static gboolean
plugin_init (GstPlugin * plugin)
{
  GST_DEBUG_CATEGORY_INIT (gst_lan_screen_capture_debug, "lanscreencapsrc", 0,
      "lanscreencapsrc");

  return gst_element_register (plugin, "lanscreencapsrc", GST_RANK_NONE,
      GST_TYPE_LAN_SCREEN_CAPTURE_SRC);
}

GST_PLUGIN_DEFINE (GST_VERSION_MAJOR, GST_VERSION_MINOR, lanscreencap,
    "lan-stream tick/event driven Direct3D11 desktop capture", plugin_init,
    VERSION, "LGPL", GST_PACKAGE_NAME, GST_PACKAGE_ORIGIN)
