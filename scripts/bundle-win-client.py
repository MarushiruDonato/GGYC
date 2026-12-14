"""收集 Windows 安装包要装的文件：ggyc.exe（窗口程序）和 ggyc-cli.exe（命令行程序）、它们用到的 GStreamer 运行库、需要的几个官方插件、
主机用的两个自建插件、VC 运行库，以及第三方许可声明 THIRD-PARTY-NOTICES.txt。

同一套文件既能当控制端也能当主机。当主机要求那台机器是 AMD 或 NVIDIA 显卡
（AMD 用自建的 AMF 插件，NVIDIA 用官方的 nvcodec）。目标机器不用安装 GStreamer。

一般不单独运行，由 scripts/build-installer.ps1 调用；单独用法（仓库根目录，先 cargo build --release -p app）：

    python scripts/bundle-win-client.py

输出到 target/ggyc-stage（每次重建）。需要 objdump（MSYS2 的 mingw64 里有）。
2026-12-08 起不再单独发布免安装包，这个目录只是安装包的原料。
"""
import os
import re
import shutil
import subprocess
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
# 优先用仓库里的 third_party/gstreamer（scripts/fetch-gstreamer.ps1 拉下来的），没有时用环境变量指的那份
GST = os.path.join(ROOT, "third_party", "gstreamer")
if not os.path.isdir(os.path.join(GST, "bin")):
    GST = os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64") or GST
GST_BIN = os.path.join(GST, "bin")
GST_PLUGINS = os.path.join(GST, "lib", "gstreamer-1.0")
OBJDUMP = shutil.which("objdump") or r"C:\msys64\mingw64\bin\objdump.exe"
# 默认打包 target\release 下的 ggyc.exe 和 ggyc-cli.exe（两个是同一份代码，只是 Windows 程序类型不同）；
# 那里的程序正在运行、没法重新编译时，可以编译到别的目录再用这个变量指过去
EXE_DIR = os.environ.get("GGYC_BUNDLE_DIR") or os.path.join(ROOT, "target", "release")
EXE = os.path.join(EXE_DIR, "ggyc.exe")
CLI_EXE = os.path.join(EXE_DIR, "ggyc-cli.exe")
OUT = os.path.join(ROOT, "target", "ggyc-stage")
NOTICES = os.path.join(ROOT, "THIRD-PARTY-NOTICES.txt")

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
    # 主机在 Intel 显卡（核显、Arc）上用的编码器（qsvh264enc / qsvh265enc）
    "gstqsv.dll",
    # Windows 自带的 Media Foundation 编码器（mfh264enc 等）：AMD 核显这类没有自家编码接口可用的显卡用它
    "gstmediafoundation.dll",
    # 测试画面（videotestsrc）：`host --source test` 和编码器诊断 `probe-encoders` 用
    "gstvideotestsrc.dll",
]
# 主机用的自建插件（采集、打过补丁的 AMF 编码），放在包里的 plugins 目录，程序启动时会自己去找。
# 主机用到的官方元素（appsink、d3d11convert、解析器、opusenc、wasapi2src）都在上面这几个插件里。
CUSTOM_DIR = os.path.join(ROOT, "native", "build", "plugins")
CUSTOM_PLUGINS = ["gstlanscreencap.dll", "gstamfcodec.dll"]
SYSTEM_RUNTIME = ["vcruntime140.dll", "vcruntime140_1.dll", "msvcp140.dll"]


def imports(path):
    try:
        result = subprocess.run(
            [OBJDUMP, "-p", path], capture_output=True, text=True, errors="replace",
            check=True, timeout=60,
        )
    except subprocess.CalledProcessError as exc:
        sys.exit(f"objdump 无法读取 {path}（退出码 {exc.returncode}）: {exc.stderr.strip()}")
    except (OSError, subprocess.TimeoutExpired) as exc:
        sys.exit(f"无法执行 {OBJDUMP} 检查 {path}: {exc}")
    names = {name.lower() for name in re.findall(r"DLL Name:\s+(\S+)", result.stdout)}
    if not names:
        sys.exit(f"objdump 未从 {path} 读到任何 DLL 依赖，请检查工具和文件格式")
    return names


def main():
    available = {f.lower(): f for f in os.listdir(GST_BIN) if f.lower().endswith(".dll")}
    plugins = [os.path.join(GST_PLUGINS, p) for p in PLUGINS]
    custom = [os.path.join(CUSTOM_DIR, p) for p in CUSTOM_PLUGINS]
    missing = [p for p in [EXE, CLI_EXE] + plugins + custom if not os.path.isfile(p)]
    if missing:
        sys.exit(f"找不到插件: {missing}")

    seen, queue = set(), [EXE, CLI_EXE, *plugins, *custom]
    while queue:
        for name in imports(queue.pop()):
            if name in available and name not in seen:
                seen.add(name)
                queue.append(os.path.join(GST_BIN, available[name]))

    if not os.path.isfile(NOTICES):
        sys.exit("找不到 THIRD-PARTY-NOTICES.txt，先运行 python scripts/gen-third-party-notices.py")

    if os.path.lexists(OUT):
        if os.path.islink(OUT) or (hasattr(os.path, "isjunction") and os.path.isjunction(OUT)):
            sys.exit(f"暂存目录不能是链接: {OUT}")
        shutil.rmtree(OUT)
    os.makedirs(os.path.join(OUT, "gst-plugins"))
    os.makedirs(os.path.join(OUT, "plugins"))
    for plugin in custom:
        shutil.copy2(plugin, os.path.join(OUT, "plugins"))
    shutil.copy2(EXE, os.path.join(OUT, "ggyc.exe"))
    shutil.copy2(CLI_EXE, os.path.join(OUT, "ggyc-cli.exe"))
    shutil.copy2(NOTICES, OUT)
    for name in sorted(seen):
        shutil.copy2(os.path.join(GST_BIN, available[name]), OUT)
    for plugin in plugins:
        shutil.copy2(plugin, os.path.join(OUT, "gst-plugins"))
    system32 = os.path.join(os.environ.get("SystemRoot", r"C:\Windows"), "System32")
    for name in SYSTEM_RUNTIME:
        src = os.path.join(system32, name)
        if os.path.isfile(src):
            shutil.copy2(src, OUT)

    size = sum(os.path.getsize(os.path.join(d, f)) for d, _, fs in os.walk(OUT) for f in fs) / 1e6
    print(f"{len(seen)} 个运行库 + {len(plugins)} 个官方插件 + {len(custom)} 个自建插件 → {OUT}（{size:.1f} MB）")


if __name__ == "__main__":
    main()
