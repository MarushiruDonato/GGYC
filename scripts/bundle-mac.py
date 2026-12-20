"""由 build-mac.sh 调用。只复制控制端所需的 GStreamer 插件及其动态库依赖。"""

import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import tempfile


ROOT = Path(__file__).resolve().parents[1]
# 调试被控版时可单独输出，避免替换正在运行的 .app。
DIST = Path(os.environ.get("GGYC_MAC_DIST_DIR", ROOT / "dist"))
SDK_LIB = Path(os.environ["GGYC_GST_LIB_DIR"])
ARCH = platform.machine()
PLUGINS = (ROOT / "scripts/mac-plugins.txt").read_text().splitlines()
SIGN = os.getenv("GGYC_SIGN_IDENTITY", "-")


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def capture(*args):
    return subprocess.check_output(args, text=True)


def sign(path):
    options = [] if SIGN == "-" else ["--options", "runtime", "--timestamp"]
    run("codesign", "--force", "--sign", SIGN, *options, path)


def make_icon(work, resources):
    icons = work / "GGYC.iconset"
    icons.mkdir()
    for size in (16, 32, 128, 256, 512):
        for scale in (1, 2):
            px = str(size * scale)
            output = icons / f"icon_{size}x{size}{'@2x' if scale == 2 else ''}.png"
            run("sips", "-z", px, px, ROOT / "assets/logo/logo-square.png",
                "--out", output, stdout=subprocess.DEVNULL)
    run("iconutil", "-c", "icns", icons, "-o", resources / "GGYC.icns")


def bundle_libraries(contents, exe):
    frameworks = contents / "Frameworks"
    plugins = contents / "PlugIns"
    frameworks.mkdir()
    plugins.mkdir()
    # SDK 和 /Library 的 rpath 必须移除，避免开发机的库掩盖漏打包。
    paths = re.findall(r"cmd LC_RPATH\s+cmdsize \d+\s+path (.*?) \(offset", capture("otool", "-l", exe))
    for path in paths:
        if path != "@executable_path/../Frameworks":
            run("install_name_tool", "-delete_rpath", path, exe)
    if "@executable_path/../Frameworks" not in paths:
        raise RuntimeError("缺少应用内 Frameworks 搜索路径")

    def copy_lib(source, dest):
        if dest.exists():
            return
        if len(capture("lipo", "-archs", source).split()) > 1:
            run("lipo", source, "-thin", ARCH, "-output", dest)
        else:
            shutil.copy2(source, dest)
        check_deps(dest)
        sign(dest)

    def check_deps(image):
        for line in capture("otool", "-L", image).splitlines()[1:]:
            dep = line.strip().split(" (compatibility version")[0]
            if dep.startswith(("/usr/lib/", "/System/Library/")):
                continue
            if not dep.startswith("@rpath/") or Path(dep).parent != Path("@rpath"):
                raise RuntimeError(f"{image} 依赖外部库 {dep}")
            name = Path(dep).name
            if name != image.name:  # LC_ID_DYLIB
                copy_lib(SDK_LIB / name, frameworks / name)

    check_deps(exe)
    for plugin in PLUGINS:
        name = f"libgst{plugin}.dylib"
        copy_lib(SDK_LIB / "gstreamer-1.0" / name, plugins / name)


def build(work):
    binary = ROOT / "target/release/ggyc"
    version = capture(binary, "--version").strip().split()[-1]
    app = work / "GG远程.app"
    contents = app / "Contents"
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    exe = contents / "MacOS/ggyc"
    exe.parent.mkdir()
    shutil.copy2(binary, exe)
    for name in ("LICENSE", "THIRD-PARTY-NOTICES.txt"):
        shutil.copy2(ROOT / name, resources / name)
    make_icon(work, resources)
    info = dict(CFBundleExecutable="ggyc", CFBundleName="GG远程", CFBundleDisplayName="GG远程",
                CFBundleIdentifier="com.github.marushirudonato.ggyc", CFBundleIconFile="GGYC",
                CFBundlePackageType="APPL", CFBundleInfoDictionaryVersion="6.0",
                CFBundleShortVersionString=version, CFBundleVersion=version,
                LSMinimumSystemVersion=os.environ["MACOSX_DEPLOYMENT_TARGET"],
                NSHighResolutionCapable=True, NSPrincipalClass="NSApplication",
                NSScreenCaptureUsageDescription="允许共享屏幕后，将选定显示器的画面发送给已获准连接此 Mac 的设备。",
                NSLocalNetworkUsageDescription="查找和连接局域网中的 GG远程 电脑，开启屏幕共享后接受连接。")
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    bundle_libraries(contents, exe)
    sign(app)
    run("codesign", "--verify", "--deep", "--strict", app)
    run(exe, "scan-gst-plugins", env={"HOME": str(work), "PATH": "/usr/bin:/bin"})
    archive = DIST / f"GGYC-macOS-{ARCH}-{version}.zip"
    run("ditto", "-c", "-k", "--keepParent", app, archive)
    checksum = hashlib.sha256(archive.read_bytes()).hexdigest()
    archive.with_suffix(".zip.sha256").write_text(f"{checksum}  {archive.name}\n")
    output = DIST / app.name
    if output.exists():
        output.rename(work / "previous.app")
    app.rename(output)
    print(output, archive, sep="\n")


if __name__ == "__main__":
    DIST.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=DIST) as directory:
        build(Path(directory))
