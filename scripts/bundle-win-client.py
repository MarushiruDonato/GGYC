"""打 Windows 免安装包：ggyc.exe、它用到的 GStreamer 运行库、需要的几个官方插件，以及主机用的两个自建插件。

双击包里的 ggyc.exe 进入桌面界面（设备列表、远程控制、允许被控都在里面）；命令行用法照旧，
同一个包既能当控制端（connect）也能当主机（host）。当主机要求那台机器是 AMD 或 NVIDIA 显卡（AMD 用自建的 AMF 插件，NVIDIA 用官方的 nvcodec）。

目标机器不用安装 GStreamer。用法（在仓库根目录，先 cargo build --release -p app）：

    python scripts/bundle-win-client.py

输出 target/ggyc-portable 目录和 target/ggyc-portable.zip。需要 objdump（MSYS2 的 mingw64 里有）。
"""
import os
import re
import shutil
import subprocess
import sys
import zipfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
GST = os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64", r"D:\gstreamer\1.0\msvc_x86_64")
GST_BIN = os.path.join(GST, "bin")
GST_PLUGINS = os.path.join(GST, "lib", "gstreamer-1.0")
OBJDUMP = shutil.which("objdump") or r"C:\msys64\mingw64\bin\objdump.exe"
# 默认打包 target\release\app.exe；那个程序正在运行、没法重新编译时，可以编译到别的目录再用这个变量指过去
EXE = os.environ.get("GGYC_BUNDLE_EXE") or os.path.join(ROOT, "target", "release", "app.exe")
OUT = os.path.join(ROOT, "target", "ggyc-portable")

# 控制端管线用到的元素所在的插件：appsrc、h264parse / h265parse、d3d11 解码和上屏、
# d3d12videosink（显示）、opusdec、audioconvert、audioresample、wasapi2sink
PLUGINS = [
    "gstapp.dll",
    "gstcoreelements.dll",
    "gstvideoparsersbad.dll",
    "gstd3d11.dll",
    "gstd3d12.dll",
    "gstopus.dll",
    "gstaudioconvert.dll",
    "gstaudioresample.dll",
    "gstwasapi2.dll",
    # 主机在 NVIDIA 显卡上用的编码器（nvd3d11h264enc / nvd3d11h265enc）
    "gstnvcodec.dll",
]
# 主机用的自建插件（采集、打过补丁的 AMF 编码），放在包里的 plugins 目录，程序启动时会自己去找。
# 主机用到的官方元素（appsink、d3d11convert、解析器、opusenc、wasapi2src）都在上面这几个插件里。
CUSTOM_DIR = os.path.join(ROOT, "native", "build", "plugins")
CUSTOM_PLUGINS = ["gstlanscreencap.dll", "gstamfcodec.dll"]
SYSTEM_RUNTIME = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"]


def imports(path):
    text = subprocess.run([OBJDUMP, "-p", path], capture_output=True, text=True, errors="replace").stdout
    return {m.lower() for m in re.findall(r"DLL Name: (\S+)", text)}


def main():
    available = {f.lower(): f for f in os.listdir(GST_BIN) if f.lower().endswith(".dll")}
    plugins = [os.path.join(GST_PLUGINS, p) for p in PLUGINS]
    custom = [os.path.join(CUSTOM_DIR, p) for p in CUSTOM_PLUGINS]
    missing = [p for p in plugins + custom if not os.path.isfile(p)]
    if missing:
        sys.exit(f"找不到插件: {missing}")

    seen, queue = set(), [EXE, *plugins, *custom]
    while queue:
        for name in imports(queue.pop()):
            if name in available and name not in seen:
                seen.add(name)
                queue.append(os.path.join(GST_BIN, available[name]))

    # 先在旁边的临时目录里拼好，再换掉旧目录：旧目录里的程序正在运行时文件删不掉，
    # 直接在原地删会留下一个缺文件的半成品。
    stage = OUT + ".new"
    shutil.rmtree(stage, ignore_errors=True)
    os.makedirs(os.path.join(stage, "gst-plugins"))
    os.makedirs(os.path.join(stage, "plugins"))
    for plugin in custom:
        shutil.copy2(plugin, os.path.join(stage, "plugins"))
    shutil.copy2(EXE, os.path.join(stage, "ggyc.exe"))
    for name in sorted(seen):
        shutil.copy2(os.path.join(GST_BIN, available[name]), stage)
    for plugin in plugins:
        shutil.copy2(plugin, os.path.join(stage, "gst-plugins"))
    system32 = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32")
    for name in SYSTEM_RUNTIME:
        src = os.path.join(system32, name)
        if os.path.isfile(src):
            shutil.copy2(src, stage)

    archive = OUT + ".zip"
    top = os.path.basename(OUT)
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED) as zf:
        for folder, _, files in os.walk(stage):
            for name in files:
                full = os.path.join(folder, name)
                zf.write(full, os.path.join(top, os.path.relpath(full, stage)))
    size = os.path.getsize(archive) / 1e6
    print(f"{len(seen)} 个运行库 + {len(plugins)} 个官方插件 + {len(custom)} 个自建插件 → {archive}（{size:.1f} MB）")

    try:
        if os.path.isdir(OUT):
            # 先整体改名：里面有文件被占用时改名会失败，旧目录保持原样
            os.rename(OUT, OUT + ".old")
            shutil.rmtree(OUT + ".old", ignore_errors=True)
        os.rename(stage, OUT)
    except OSError:
        print(f"旧目录 {OUT} 里的程序正在运行，没有替换；新的在 {stage}，压缩包已是新的")


if __name__ == "__main__":
    main()
