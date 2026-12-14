"""从本机安装的官方 GStreamer 1.28.7（MSVC 64 位，runtime + devel）里挑出构建和运行 GGYC 要用的部分，
打成压缩包，供 scripts/fetch-gstreamer.ps1 下载到仓库的 third_party/gstreamer。

只有换 GStreamer 版本、或者 GGYC 用到的插件变了才需要重新打包。用法（仓库根目录）：

    python scripts/pack-gstreamer.py [GStreamer 安装目录]

不给目录时用环境变量 GSTREAMER_1_0_ROOT_MSVC_X86_64。输出 target/gstreamer-<版本>-msvc-x86_64.zip，
并打印 SHA-256。把压缩包传到 GitHub Release（标签 gstreamer-<版本>），再把 SHA-256 填进 fetch-gstreamer.ps1。
需要 objdump（MSYS2 的 mingw64 里有）。

包里有什么：
- 头文件：GStreamer 和 GLib 的（编译 native/ 下两个自建插件用）
- 导入库（lib/*.lib）和 pkg-config 文件（Rust 的 gstreamer 绑定链接用），不含静态库（*.a）
- 下面 PLUGINS 列出的官方插件、它们依赖的运行库，以及几个命令行工具
- share/licenses 里的许可证文本
官方安装包里按 GPL 授权的插件和库（x264、x265 等）不在其中。
"""
import hashlib
import importlib.util
import os
import shutil
import sys
import zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
VERSION = "1.28.7"

# 插件清单和读 DLL 依赖的函数跟安装包收集脚本共用，两边不会走样
_spec = importlib.util.spec_from_file_location("bundle", os.path.join(ROOT, "scripts", "bundle-win-client.py"))
bundle = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(bundle)

# Rust 代码和自建插件直接链接的库（程序还没编译出来，没法从它的依赖里读，所以写在这里）
CORE_DLLS = [
    "gstreamer-1.0-0.dll", "gstbase-1.0-0.dll", "gstapp-1.0-0.dll", "gstvideo-1.0-0.dll", "gstaudio-1.0-0.dll",
    "gstd3d11-1.0-0.dll", "gstd3dshader-1.0-0.dll", "gstcodecs-1.0-0.dll", "gstcodecparsers-1.0-0.dll",
    "glib-2.0-0.dll", "gobject-2.0-0.dll", "gmodule-2.0-0.dll", "gio-2.0-0.dll",
]
# 只有测试用到、不随安装包分发的官方插件
TEST_PLUGINS = ["gstaudiotestsrc.dll"]
TOOLS = ["pkg-config.exe", "gst-inspect-1.0.exe", "gst-launch-1.0.exe"]
LIBEXEC = [os.path.join("libexec", "gstreamer-1.0", "gst-plugin-scanner.exe")]
# GLib 的头文件会包含它
HEADERS = [os.path.join("include", "libintl.h")]
# 整个目录照搬
TREES = [
    os.path.join("include", "gstreamer-1.0"),
    os.path.join("include", "glib-2.0"),
    os.path.join("lib", "glib-2.0", "include"),
    os.path.join("lib", "gstreamer-1.0", "include"),
    os.path.join("lib", "pkgconfig"),
    os.path.join("share", "licenses"),
]


def main():
    gst = sys.argv[1] if len(sys.argv) > 1 else os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64")
    if not gst:
        sys.exit("用法: python scripts/pack-gstreamer.py <GStreamer 安装目录>")
    gst = os.path.abspath(gst)
    gst_bin = os.path.join(gst, "bin")
    pc = os.path.join(gst, "lib", "pkgconfig", "gstreamer-1.0.pc")
    if not os.path.isfile(pc):
        sys.exit(f"{gst} 不像是装了 devel 包的 GStreamer（找不到 {pc}）")
    with open(pc, encoding="utf-8") as f:
        if f"Version: {VERSION}" not in f.read():
            sys.exit(f"{gst} 不是 GStreamer {VERSION}")

    files = set()  # 相对安装目录的路径

    def add(rel):
        if not os.path.isfile(os.path.join(gst, rel)):
            sys.exit(f"找不到 {os.path.join(gst, rel)}")
        files.add(rel)

    for tree in TREES:
        top = os.path.join(gst, tree)
        if not os.path.isdir(top):
            sys.exit(f"找不到目录 {top}")
        for folder, _, names in os.walk(top):
            for name in names:
                files.add(os.path.relpath(os.path.join(folder, name), gst))
    for name in os.listdir(os.path.join(gst, "lib")):
        if name.lower().endswith(".lib"):
            files.add(os.path.join("lib", name))

    roots = [os.path.join("lib", "gstreamer-1.0", p) for p in bundle.PLUGINS + TEST_PLUGINS]
    roots += [os.path.join("bin", n) for n in CORE_DLLS + TOOLS] + LIBEXEC
    for rel in roots + HEADERS:
        add(rel)

    # 这些文件依赖的运行库，一层层找全
    available = {f.lower(): f for f in os.listdir(gst_bin) if f.lower().endswith(".dll")}
    seen, queue = set(), [os.path.join(gst, rel) for rel in roots]
    while queue:
        for name in bundle.imports(queue.pop()):
            if name in available and name not in seen:
                seen.add(name)
                queue.append(os.path.join(gst_bin, available[name]))
                files.add(os.path.join("bin", available[name]))

    out_dir = os.path.join(ROOT, "target")
    os.makedirs(out_dir, exist_ok=True)
    out = os.path.join(out_dir, f"gstreamer-{VERSION}-msvc-x86_64.zip")
    tmp = out + ".tmp"
    with zipfile.ZipFile(tmp, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
        for rel in sorted(files):
            z.write(os.path.join(gst, rel), rel.replace(os.sep, "/"))
        z.write(os.path.join(ROOT, "THIRD-PARTY-NOTICES.txt"), "THIRD-PARTY-NOTICES.txt")
        z.writestr("VERSION", VERSION + "\n")
    shutil.move(tmp, out)

    sha = hashlib.sha256()
    with open(out, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            sha.update(chunk)
    raw = sum(os.path.getsize(os.path.join(gst, rel)) for rel in files) / 1e6
    print(f"{len(files)} 个文件（{raw:.0f} MB）→ {out}（{os.path.getsize(out) / 1e6:.0f} MB）")
    print(f"SHA-256: {sha.hexdigest()}")


if __name__ == "__main__":
    main()
