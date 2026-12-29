"""打包脚本的测试：Windows 依赖扫描和 Mac 许可声明。"""
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

imports = runpy.run_path(str(Path(__file__).parents[1] / "bundle-win-client.py"))["imports"]
notices = runpy.run_path(str(Path(__file__).parents[1] / "gen-third-party-notices.py"))
write_mac = notices["write_mac"]


class BundleTests(unittest.TestCase):
    @patch("subprocess.run")
    def test_dependency_names_are_case_insensitive(self, run):
        run.return_value.stdout = "DLL Name: TEST.DLL\nDLL Name: test.dll\n"
        self.assertEqual(imports("example.exe"), {"test.dll"})
        self.assertTrue(run.call_args.kwargs["check"])

    @patch("subprocess.run")
    def test_unreadable_files_abort_packaging(self, run):
        for failure in (subprocess.CalledProcessError(1, "objdump", stderr="bad file"),
                        FileNotFoundError(), subprocess.TimeoutExpired("objdump", 60)):
            run.side_effect = failure
            with self.assertRaisesRegex(SystemExit, "example.exe"):
                imports("example.exe")

    @patch("subprocess.run")
    def test_empty_output_is_not_a_successful_scan(self, run):
        run.return_value.stdout = ""
        with self.assertRaisesRegex(SystemExit, "example.exe"):
            imports("example.exe")


class MacNoticesTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        for item in notices["BUNDLED_MAC"]:
            for sub in item["licenses"]:
                (self.root / sub).mkdir(exist_ok=True)
                (self.root / sub / "COPYING").write_text(f"{sub} license", encoding="utf-8")
        self.out = self.root / "THIRD-PARTY-NOTICES.txt"

    def test_lists_only_what_the_mac_app_ships(self):
        targets = []
        with patch.dict(write_mac.__globals__, {"rust_crates": lambda target: targets.append(target) or []}), \
                patch("builtins.print"):
            write_mac(self.out, self.root, ["libgstreamer-1.0.0.dylib", "libgstosxaudio.dylib"], "arm64")
        text = self.out.read_text(encoding="utf-8")
        self.assertEqual(targets, ["aarch64-apple-darwin"])
        for shipped in ("libopus.0.dylib", "libgio-2.0.0.dylib", "opus license"):
            self.assertIn(shipped, text)
        for windows_only in (".dll", "AMF", "oneVPL", "Source Han", "Visual C++"):
            self.assertNotIn(windows_only, text)

    def test_an_unlisted_library_stops_packaging(self):
        with self.assertRaisesRegex(SystemExit, "libx264"):
            write_mac(self.out, self.root, ["libx264.164.dylib"], "arm64")
        self.assertFalse(self.out.exists())

