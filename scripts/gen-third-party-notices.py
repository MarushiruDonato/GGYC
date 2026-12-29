"""生成第三方软件许可声明 THIRD-PARTY-NOTICES.txt（仓库根目录）。

内容分三部分：
1. 随程序分发的运行库和插件（GStreamer 等，动态链接），含 LGPL 说明和源码获取方式；
2. 编译进程序的 Rust 库清单（按 cargo 依赖图从 app 出发算，只算 Windows 目标、不含测试依赖）；
3. 许可证全文：运行库的取自 GStreamer 安装目录的 share/licenses，Rust 库的取自各库源码包里的
   LICENSE / COPYING 等文件，完全相同的全文只印一次。

用法（仓库根目录）：python scripts/gen-third-party-notices.py
依赖变了（Cargo.lock、打包的 DLL）就重新生成一次，和代码一起提交。
上面生成的是 Windows 版；Mac 版由 bundle-mac.py 打包时按实际打进去的 dylib 生成，见 write_mac。
"""

import collections
import datetime
import hashlib
import json
import os
import re
import subprocess

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# 优先用仓库里的 third_party/gstreamer（scripts/fetch-gstreamer.ps1 拉下来的），没有时用环境变量指的那份
GST = os.path.join(ROOT, "third_party", "gstreamer")
if not os.path.isdir(os.path.join(GST, "share", "licenses")):
    GST = os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64") or GST
GST_LICENSES = os.path.join(GST, "share", "licenses")
OUT = os.path.join(ROOT, "THIRD-PARTY-NOTICES.txt")
LICENSE_FILE = re.compile(r"^(licen[cs]e|copying|notice|unlicense)([-_.].*)?$", re.I)

# 随程序分发的运行库和插件。licenses 是 GStreamer 安装目录 share/licenses 下的子目录
BUNDLED = [
    {
        "name": "GStreamer 1.28.7（gstreamer、gst-plugins-base、gst-plugins-bad 中用到的库和插件）",
        "files": "gstreamer-1.0-0.dll、gstbase、gstapp、gstaudio、gstvideo、gstpbutils、gsttag、gstcodecparsers、gstcodecs、"
        "gstd3d11、gstd3d12、gstd3dshader、gstdxva、gstcuda、gstgl、gstwinrt 及 gst-plugins 目录下的插件",
        "license": "LGPL-2.0-or-later",
        "home": "https://gstreamer.freedesktop.org/",
        "source": "https://gstreamer.freedesktop.org/src/（版本 1.28.7）",
        "licenses": ["gstreamer-1.0", "gst-plugins-base-1.0", "gst-plugins-bad-1.0"],
    },
    {
        "name": "GLib（glib、gobject、gmodule）",
        "files": "glib-2.0-0.dll、gobject-2.0-0.dll、gmodule-2.0-0.dll",
        "license": "LGPL-2.1-or-later",
        "home": "https://gitlab.gnome.org/GNOME/glib",
        "source": "https://download.gnome.org/sources/glib/",
        "licenses": ["glib"],
    },
    {
        "name": "proxy-libintl",
        "files": "intl-8.dll",
        "license": "LGPL-2.0-or-later",
        "home": "https://github.com/frida/proxy-libintl",
        "source": "https://github.com/frida/proxy-libintl",
        "licenses": ["proxy-libintl"],
    },
    {
        "name": "libffi",
        "files": "ffi-7.dll",
        "license": "MIT",
        "home": "https://sourceware.org/libffi/",
        "licenses": ["libffi"],
    },
    {
        "name": "Opus",
        "files": "opus-0.dll",
        "license": "BSD-3-Clause",
        "home": "https://opus-codec.org/",
        "licenses": ["opus"],
    },
    {
        "name": "ORC",
        "files": "orc-0.4-0.dll",
        "license": "BSD-2-Clause",
        "home": "https://gitlab.freedesktop.org/gstreamer/orc",
        "licenses": ["orc"],
    },
    {
        "name": "PCRE2",
        "files": "pcre2-8-0.dll",
        "license": "BSD-3-Clause（含 PCRE2 例外条款）",
        "home": "https://github.com/PCRE2Project/pcre2",
        "licenses": ["pcre2"],
    },
    {
        "name": "zlib",
        "files": "z-1.dll",
        "license": "Zlib",
        "home": "https://zlib.net/",
        "licenses": ["zlib"],
    },
    {
        "name": "Microsoft Visual C++ 运行库",
        "files": "msvcp140.dll、vcruntime140.dll、vcruntime140_1.dll",
        "license": "Microsoft Visual Studio 可再发行组件许可",
        "home": "https://learn.microsoft.com/cpp/windows/redistributing-visual-cpp-files",
        "licenses": [],
    },
    {
        "name": "GGYC 屏幕采集插件（基于 GStreamer 的 D3D11 屏幕采集，原作者 Seungha Yang）",
        "files": "plugins/gstlanscreencap.dll",
        "license": "LGPL-2.0-or-later",
        "home": "https://gstreamer.freedesktop.org/",
        "source": "GGYC 源码仓库 native/screencap 目录（相对上游的修改见 upstream.diff）",
        "licenses": [],
        "local": ["native/screencap/COPYING"],
    },
    {
        "name": "GGYC AMF 编码插件（基于 GStreamer 的 amfcodec，原作者 Seungha Yang；含 AMD AMF SDK 头文件）",
        "files": "plugins/gstamfcodec.dll",
        "license": "LGPL-2.0-or-later；AMD AMF SDK 头文件为 MIT",
        "home": "https://gpuopen.com/advanced-media-framework/",
        "source": "GGYC 源码仓库 native/amf 目录（上游源码包 amfcodec-1.28.7-source.tar.xz 和补丁一并附带）",
        "licenses": [],
        "local": ["native/amf/COPYING"],
    },
    {
        "name": "Intel oneVPL 调度库（静态编译在 GStreamer 的 Intel 编码插件里）",
        "files": "gst-plugins/gstqsv.dll",
        "license": "MIT",
        "home": "https://github.com/intel/libvpl",
        "licenses": [],
        "local": ["installer/licenses/libvpl-dispatcher.txt"],
    },
    {
        "name": "Source Han Sans SC（思源黑体简体子集，重命名为 GGYC Sans SC，仅 Windows 版静态嵌入）",
        "files": "assets/fonts/GGYCSansSC-{Regular,Medium,Bold}.otf（静态嵌入 ggyc.exe）",
        "license": "SIL OFL 1.1",
        "home": "https://github.com/adobe-fonts/source-han-sans",
        "licenses": [],
        "local": ["installer/licenses/source-han-sans-ofl.txt"],
    },
]


def mac_item(name, files, license, home, licenses, source=None):
    return {"name": name, "files": files, "license": license, "home": home, "licenses": licenses, "source": source}


# Mac 应用里的 dylib。files 用"、"分隔完整文件名，打包时逐个对照
BUNDLED_MAC = [
    mac_item("GStreamer 1.28.7（gstreamer、gst-plugins-base、gst-plugins-good 中用到的库和插件）",
             "libgstreamer-1.0.0.dylib、libgstbase-1.0.0.dylib、libgstapp-1.0.0.dylib、libgstaudio-1.0.0.dylib、"
             "libgstvideo-1.0.0.dylib、libgstpbutils-1.0.0.dylib、libgsttag-1.0.0.dylib、libgstapp.dylib、"
             "libgstcoreelements.dylib、libgstopus.dylib、libgstaudioconvert.dylib、libgstaudioresample.dylib、"
             "libgstosxaudio.dylib",
             "LGPL-2.0-or-later", "https://gstreamer.freedesktop.org/",
             # 官方 SDK 没有单独带 good 的许可目录，全文和核心库相同
             ["gstreamer-1.0", "gst-plugins-base-1.0"], "https://gstreamer.freedesktop.org/src/（版本 1.28.7）"),
    mac_item("GLib（glib、gobject、gio、gmodule）",
             "libglib-2.0.0.dylib、libgobject-2.0.0.dylib、libgio-2.0.0.dylib、libgmodule-2.0.0.dylib",
             "LGPL-2.1-or-later", "https://gitlab.gnome.org/GNOME/glib", ["glib"],
             "https://download.gnome.org/sources/glib/"),
    mac_item("proxy-libintl", "libintl.8.dylib", "LGPL-2.0-or-later", "https://github.com/frida/proxy-libintl",
             ["proxy-libintl"], "https://github.com/frida/proxy-libintl"),
    mac_item("libffi", "libffi.7.dylib", "MIT", "https://sourceware.org/libffi/", ["libffi"]),
    mac_item("Opus", "libopus.0.dylib", "BSD-3-Clause", "https://opus-codec.org/", ["opus"]),
    mac_item("ORC", "liborc-0.4.0.dylib", "BSD-2-Clause", "https://gitlab.freedesktop.org/gstreamer/orc", ["orc"]),
    mac_item("PCRE2", "libpcre2-8.0.dylib", "BSD-3-Clause（含 PCRE2 例外条款）",
             "https://github.com/PCRE2Project/pcre2", ["pcre2"]),
    mac_item("zlib", "libz.1.dylib", "Zlib", "https://zlib.net/", ["zlib"]),
]

WINDOWS_INTRO = [
    "以下组件以独立的 DLL 文件随程序分发，程序在运行时动态加载。",
    "其中按 LGPL 授权的组件，你可以把对应的 DLL 替换成自己编译的兼容版本；",
    "它们的完整源码可以从下面列出的地址获取，GGYC 修改过的两个插件的源码也会随 GGYC 源码一起提供，",
    "在获取不到时可以向 GGYC 的作者索取。",
]
MAC_INTRO = [
    "以下组件以独立的 dylib 文件放在应用的 Contents/Frameworks 和 Contents/PlugIns 里，程序在运行时动态加载。",
    "其中按 LGPL 授权的组件，你可以把对应的 dylib 替换成自己编译的兼容版本（替换后需要给应用重新签名）；",
    "它们的完整源码可以从下面列出的地址获取。",
]


def read(path):
    with open(path, encoding="utf-8", errors="replace") as f:
        return f.read().replace("\r\n", "\n").strip()


def rust_crates(target):
    """从 app 出发、按目标平台走依赖图，返回用到的第三方库。"""
    meta = json.loads(
        subprocess.run(
            ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
            capture_output=True, text=True, encoding="utf-8", cwd=ROOT, check=True,
        ).stdout
    )
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    pkgs = {p["id"]: p for p in meta["packages"]}
    root = next(p["id"] for p in meta["packages"] if p["name"] == "app")
    seen, stack = set(), [root]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for dep in nodes[cur]["deps"]:
            if any(k["kind"] in (None, "build") for k in dep["dep_kinds"]):
                stack.append(dep["pkg"])
    crates = [pkgs[i] for i in seen if pkgs[i]["source"] is not None]
    crates.sort(key=lambda p: (p["name"].lower(), p["version"]))
    return crates


def crate_license_texts(pkg):
    folder = os.path.dirname(pkg["manifest_path"])
    texts = []
    for name in sorted(os.listdir(folder)):
        path = os.path.join(folder, name)
        if os.path.isfile(path) and LICENSE_FILE.match(name):
            text = read(path)
            if text:
                texts.append(text)
    if pkg.get("license_file"):
        path = os.path.join(folder, pkg["license_file"])
        if os.path.isfile(path):
            text = read(path)
            if text and text not in texts:
                texts.append(text)
    return texts


def main(out_path=OUT, bundled=BUNDLED, intro=WINDOWS_INTRO, target="x86_64-pc-windows-msvc",
         gst_licenses=GST_LICENSES, newline="\r\n"):
    version = re.search(r'^version\s*=\s*"([^"]+)"', read(os.path.join(ROOT, "Cargo.toml")), re.M).group(1)
    crates = rust_crates(target)

    # 许可证全文编号：相同内容只印一次
    texts = {}  # hash -> (编号, 标题, 全文)

    def ref(title, text):
        key = hashlib.sha256(re.sub(r"\s+", " ", text).encode()).hexdigest()
        if key not in texts:
            texts[key] = (len(texts) + 1, title, text)
        return texts[key][0]

    out = []
    w = out.append
    w("GG远程（GGYC）第三方软件许可声明")
    w(f"适用版本：{version}　生成日期：{datetime.date.today().isoformat()}")
    w("")
    w("GG远程使用了下列第三方开源软件。这些软件的版权归各自的作者所有，按各自的许可证授权给你使用；")
    w("它们的许可证不受 GG远程本身许可条款的限制。各许可证的全文见第三部分。")
    w("")
    w("=" * 78)
    w("第一部分　随程序分发的运行库和插件")
    w("=" * 78)
    w("")
    out.extend(intro)
    w("")
    for i, item in enumerate(bundled, 1):
        refs = []
        for sub in item["licenses"]:
            folder = os.path.join(gst_licenses, sub)
            if not os.path.isdir(folder):
                raise SystemExit(f"找不到 {folder}，请确认 GStreamer 安装目录")
            for name in sorted(os.listdir(folder)):
                if name.startswith("README-LICENSE-INFO"):
                    continue
                refs.append(ref(f"{item['name']} — {name}", read(os.path.join(folder, name))))
        for rel in item.get("local", []):
            refs.append(ref(f"{item['name']} — {os.path.basename(rel)}", read(os.path.join(ROOT, rel))))
        w(f"{i}. {item['name']}")
        w(f"   文件：{item['files']}")
        w(f"   许可：{item['license']}")
        w(f"   主页：{item['home']}")
        if item.get("source"):
            w(f"   源码：{item['source']}")
        if refs:
            w("   许可全文：" + "、".join(f"[{n}]" for n in sorted(set(refs))))
        w("")

    w("=" * 78)
    w(f"第二部分　编译进程序的 Rust 开源库（共 {len(crates)} 个）")
    w("=" * 78)
    w("")
    by_license = collections.Counter()
    missing = []
    for pkg in crates:
        lic = pkg.get("license") or "见许可文件"
        by_license[lic] += 1
        refs = sorted({ref(f"Rust 库 {pkg['name']} 的许可文件", t) for t in crate_license_texts(pkg)})
        line = f"{pkg['name']} {pkg['version']}　许可：{lic}"
        if pkg.get("repository"):
            line += f"　{pkg['repository']}"
        w(line)
        if refs:
            w("    许可全文：" + "、".join(f"[{n}]" for n in refs))
        else:
            missing.append(pkg["name"])
            w(f"    （源码包未附许可文件；许可全文见 https://spdx.org/licenses/ 中的 {lic}）")
    w("")
    w("按许可统计：" + "；".join(f"{lic} {n} 个" for lic, n in by_license.most_common()))
    w("")

    w("=" * 78)
    w("第三部分　许可证全文")
    w("=" * 78)
    for number, title, text in sorted(texts.values()):
        w("")
        w("-" * 78)
        w(f"[{number}] {title}")
        w("-" * 78)
        w(text)
    w("")

    with open(out_path, "w", encoding="utf-8", newline=newline) as f:
        f.write("\n".join(out))
    size = os.path.getsize(out_path) / 1024
    print(f"{out_path}：{len(bundled)} 个运行库/插件，{len(crates)} 个 Rust 库，{len(texts)} 份不同的许可全文，{size:.0f} KB")
    if missing:
        print(f"未附许可文件的 Rust 库 {len(missing)} 个：{', '.join(missing[:20])}{' …' if len(missing) > 20 else ''}")


def write_mac(out_path, gst_licenses, dylibs, arch):
    """生成 Mac 应用附带的声明。dylibs 是实际打进应用的文件名，有没列进来的就不让打包。"""
    listed = {name for item in BUNDLED_MAC for name in item["files"].split("、")}
    unlisted = sorted(set(dylibs) - listed)
    if unlisted:
        raise SystemExit(f"这些库没有许可声明，请补到 BUNDLED_MAC：{'、'.join(unlisted)}")
    target = {"arm64": "aarch64-apple-darwin", "x86_64": "x86_64-apple-darwin"}[arch]
    main(out_path, BUNDLED_MAC, MAC_INTRO, target, str(gst_licenses), "\n")


if __name__ == "__main__":
    main()
