"""构建、验证并原子发布单个 macOS Installer 安装包。"""

import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import platform
import plistlib
import re
import runpy
import shutil
import subprocess
import tempfile
from xml.etree import ElementTree as ET


ROOT = Path(__file__).resolve().parents[1]
CACHE = ROOT / "target/.mac-installer.noindex"
DIST = Path(os.environ.get("GGYC_MAC_DIST_DIR", ROOT / "dist")).expanduser().resolve()
SDK_LIB = Path(os.environ["GGYC_GST_LIB_DIR"])
ARCH = platform.machine()
MIN_OS = os.environ["MACOSX_DEPLOYMENT_TARGET"]
APP = "GG远程.app"
APP_ID = "com.github.marushirudonato.ggyc"
PACKAGE_ID = APP_ID + ".pkg"
INSTALLER = ROOT / "installer/mac"
LSREGISTER = Path("/System/Library/Frameworks/CoreServices.framework/Frameworks/"
                  "LaunchServices.framework/Support/lsregister")
PLUGINS = (ROOT / "scripts/mac-plugins.txt").read_text().splitlines()
INSTALLER_SIGN = os.getenv("GGYC_INSTALLER_SIGN_IDENTITY")


def run(*args, **kwargs):
    subprocess.run(args, check=True, **kwargs)


def capture(*args):
    return subprocess.check_output(args, text=True)


def signing_identity():
    # 发布环境显式指定的签名优先。本机开发证书只读取当前仓库的私有配置。
    if "GGYC_SIGN_IDENTITY" in os.environ:
        return os.environ["GGYC_SIGN_IDENTITY"], False
    if not (ROOT / ".git").exists():
        return "-", False
    result = subprocess.run(["git", "config", "--local", "--get", "ggyc.macSigningIdentity"],
                            cwd=ROOT, text=True, stdout=subprocess.PIPE)
    if result.returncode == 1:
        return "-", False
    result.check_returncode()
    fingerprint = result.stdout.strip()
    if not re.fullmatch(r"[0-9a-fA-F]{40}", fingerprint):
        raise RuntimeError("ggyc.macSigningIdentity 需要钥匙串中签名证书的完整 SHA-1 指纹")
    return fingerprint, True


SIGN, LOCAL_SIGN = signing_identity()


def sign(path):
    options = [] if SIGN == "-" else ["--options", "runtime",
                                      "--timestamp=none" if LOCAL_SIGN else "--timestamp"]
    run("codesign", "--force", "--sign", SIGN, *options, path)


def designated_requirement(app):
    rules = capture("codesign", "-d", "-r-", app)
    if rules.startswith("# designated => cdhash "):
        return None
    for line in rules.splitlines():
        if line.startswith("designated => "):
            return line[len("designated => "):]
    raise RuntimeError(f"无法读取 {app} 的指定要求，停止发布")


def verify_local_upgrade(app, installed=Path("/Applications") / APP):
    # 首次从临时签名迁移需要重新授权。后续构建必须满足旧版的指定要求。
    if not LOCAL_SIGN:
        return
    current = designated_requirement(app)
    if not current:
        raise RuntimeError("本地签名缺少指定要求，停止发布")
    if not installed.exists():
        return
    previous = designated_requirement(installed)
    if previous is None:
        print("从临时签名切换到开发证书，首次更新可能需要重新授权")
        return
    # 让 codesign 双向验证，避免新旧版本中只有一方能被另一方识别。
    run("codesign", "--verify", "--strict", "-R=" + previous, app)
    run("codesign", "--verify", "--strict", "-R=" + current, installed)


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


def build_app(work):
    binary = CACHE / "release/ggyc"
    version = capture(binary, "--version").strip().split()[-1]
    app = work / "root" / APP
    contents = app / "Contents"
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    exe = contents / "MacOS/ggyc"
    exe.parent.mkdir()
    shutil.copy2(binary, exe)
    shutil.copy2(ROOT / "LICENSE", resources / "LICENSE")
    make_icon(work, resources)
    info = dict(CFBundleExecutable="ggyc", CFBundleName="GG远程", CFBundleDisplayName="GG远程",
                CFBundleIdentifier=APP_ID, CFBundleIconFile="GGYC",
                CFBundlePackageType="APPL", CFBundleInfoDictionaryVersion="6.0",
                CFBundleShortVersionString=version, CFBundleVersion=version,
                LSMinimumSystemVersion=MIN_OS,
                NSHighResolutionCapable=True, NSPrincipalClass="NSApplication",
                NSScreenCaptureUsageDescription="允许共享屏幕后，将选定显示器的画面发送给已获准连接此 Mac 的设备。",
                NSAudioCaptureUsageDescription="开启共享系统声音后，允许已连接的设备收听 Mac 的系统输出，不采集麦克风。",
                NSLocalNetworkUsageDescription="查找和连接局域网中的 GG远程 电脑，开启屏幕共享后接受连接。")
    (contents / "Info.plist").write_bytes(plistlib.dumps(info))
    bundle_libraries(contents, exe)
    # 仓库根目录那份声明是 Windows 版的
    notices = runpy.run_path(str(ROOT / "scripts/gen-third-party-notices.py"))
    dylibs = [path.name for folder in ("Frameworks", "PlugIns") for path in (contents / folder).iterdir()]
    notices["write_mac"](resources / "THIRD-PARTY-NOTICES.txt", SDK_LIB.parent / "share/licenses", dylibs, ARCH)
    sign(app)
    run("codesign", "--verify", "--deep", "--strict", app)
    return version


def build_installer(work, version, package):
    # 固定安装位置。upgrade 整体替换旧应用，update 会保留已移除的插件且无法首次安装。
    components = work / "components.plist"
    components.write_bytes(plistlib.dumps([dict(
        RootRelativeBundlePath=APP, BundleIsRelocatable=False, BundleIsVersionChecked=True,
        BundleHasStrictIdentifier=True, BundleOverwriteAction="upgrade",
    )]))
    # 安装脚本有管理员权限，只收录指定文件，避免带入本地临时文件。
    scripts = work / "scripts"
    scripts.mkdir()
    for name in ("preinstall", "postinstall"):
        script = scripts / name
        shutil.copyfile(INSTALLER / "scripts" / name, script)
        script.chmod(0o755)
        run("/bin/sh", "-n", script)
    component = work / "GGYC.pkg"
    run("pkgbuild", "--root", work / "root", "--component-plist", components,
        "--install-location", "/Applications", "--identifier", PACKAGE_ID, "--version", version,
        "--ownership", "recommended", "--min-os-version", MIN_OS, "--compression", "latest",
        "--scripts", scripts, component)

    requirements = work / "requirements.plist"
    requirements.write_bytes(plistlib.dumps(dict(arch=[ARCH], os=[MIN_OS])))
    distribution = work / "Distribution"
    run("productbuild", "--synthesize", "--product", requirements,
        "--package", component, distribution)
    xml = ET.parse(distribution)
    root = xml.getroot()
    ET.SubElement(root, "title").text = f"GG远程 {version}"
    for choice in root.findall("choice"):
        choice.set("title", "GG远程")
    ET.SubElement(root, "domains", enable_anywhere="false", enable_currentUserHome="false",
                  enable_localSystem="true")
    ET.SubElement(root, "welcome", file="Welcome.html", **{"mime-type": "text/html"})
    # 不加 must-close：它会在输密码之前就关掉应用，远程更新到这一步就断线了。
    # 旧进程由 postinstall 在新版就位后重启。
    xml.write(distribution, encoding="utf-8", xml_declaration=True)
    options = ["--sign", INSTALLER_SIGN, "--timestamp"] if INSTALLER_SIGN else []
    run("productbuild", "--distribution", distribution, "--package-path", work,
        "--resources", INSTALLER / "resources", "--identifier", PACKAGE_ID, "--version", version,
        *options, package)


def verify_installer(work, package, version, test):
    # 直接检查最终发布的包，不能误用本机已有的应用或 SDK。
    expanded = work / "expanded"
    run("pkgutil", "--expand-full", package, expanded)
    component = expanded / "GGYC.pkg"
    meta = ET.parse(component / "PackageInfo").getroot()
    distribution = ET.parse(expanded / "Distribution").getroot()
    app = component / "Payload" / APP
    if (meta.get("identifier") != PACKAGE_ID or meta.get("version") != version
            or meta.get("install-location") != "/Applications"
            or meta.get("relocatable") != "false" or meta.findall("relocate/*")
            or list(app.parent.iterdir()) != [app] or list(expanded.rglob("*.app")) != [app]
            or any(meta.find(f"{key}/bundle[@id='{APP_ID}']") is None
                   for key in ("upgrade-bundle", "strict-identifier", "bundle-version"))):
        raise RuntimeError("安装包内的应用、版本或原位升级规则不正确")
    if (distribution.find(".//must-close") is not None
            or distribution.find(f"options[@hostArchitectures='{ARCH}']") is None
            or distribution.find("domains[@enable_localSystem='true'][@enable_anywhere='false']"
                                 "[@enable_currentUserHome='false']") is None):
        raise RuntimeError("安装目标或架构不正确，或安装器会提前关闭应用")
    for name in ("preinstall", "postinstall"):
        script = component / "Scripts" / name
        if (not os.access(script, os.X_OK) or meta.find(f"scripts/{name}") is None
                or script.read_bytes() != (INSTALLER / "scripts" / name).read_bytes()):
            raise RuntimeError(f"安装脚本异常：{name}")
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    if info["CFBundleIdentifier"] != APP_ID or info["CFBundleVersion"] != version:
        raise RuntimeError("应用标识或版本和安装包不一致")
    run("codesign", "--verify", "--deep", "--strict", app)
    verify_local_upgrade(app)
    exe = app / "Contents/MacOS/ggyc"
    run("lipo", exe, "-verify_arch", ARCH)
    try:
        run(exe, "scan-gst-plugins", env={"HOME": str(work), "PATH": "/usr/bin:/bin"})
        if not test:
            return
        # 只让系统安装器解析选项，不安装到开发机。
        run("/usr/sbin/installer", "-showChoicesXML", "-pkg", package, "-target", "/",
            stdout=subprocess.DEVNULL)
        # 使用已打包的 libopus 检查双声道 PCM 和帧时钟。测试只用合成数据。
        run("/bin/bash", ROOT / "scripts/tests/mac-media.sh", app / "Contents/Frameworks")
        env = dict(os.environ, GGYC_TEST_BIN=str(exe))
        for args in [("mac_host", "paired_host_decode_and_reconnect"), ("mac_loopback",)]:
            run("cargo", "test", "--release", "--locked", "-p", "app", "--test", *args,
                "--", "--ignored", "--nocapture", env=env)
    finally:
        # .noindex 能阻止 Spotlight 索引，但 AppKit 窗口仍会登记到 Launch Services。
        # 只注销这次临时解包的绝对路径，不能按同名应用或标识批量清理。
        if LSREGISTER.is_file():
            result = subprocess.run([LSREGISTER, "-u", app], text=True, stdout=subprocess.PIPE,
                                    stderr=subprocess.STDOUT)
            # 只运行命令行自检时，系统可能从未登记该路径（kLSApplicationNotFoundErr）。
            if result.returncode and not re.search(r": -10814\s*$", result.stdout, re.MULTILINE):
                raise RuntimeError(f"无法注销临时应用 {app}，{result.stdout.strip()}")


def build(test):
    # 私有缓存只复用依赖。清理 app 不会改动开发者常用的 target/release。
    os.environ["CARGO_TARGET_DIR"] = str(CACHE)
    try:
        run("cargo", "build", "--locked", "--release", "-p", "app", "--bin", "ggyc")
        # 同卷临时目录保证原子替换。发布前失败时保留上一次可用的安装包。
        with tempfile.TemporaryDirectory(dir=DIST, prefix=".ggyc-", suffix=".noindex") as tmp:
            work = Path(tmp)
            package = work / f"GGYC-macOS-{ARCH}.pkg"
            version = build_app(work)
            build_installer(work, version, package)
            shutil.rmtree(work / "root")
            verify_installer(work, package, version, test)
            checksum = hashlib.sha256(package.read_bytes()).hexdigest()
            output = DIST / package.name
            package.replace(output)
            print(f"GG远程 {version}  {ARCH}\n{output}\nSHA-256  {checksum}")
    finally:
        run("cargo", "clean", "--release", "--locked", "--offline", "-p", "app")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test", action="store_true", help="用安装包内的应用做合成画面回环测试")
    args = parser.parse_args()
    CACHE.mkdir(parents=True, exist_ok=True)
    DIST.mkdir(parents=True, exist_ok=True)
    with (CACHE / "package.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        build(args.test)
