"""Regression tests for the Windows packaging dependency scan."""
import runpy
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

imports = runpy.run_path(str(Path(__file__).parents[1] / "bundle-win-client.py"))["imports"]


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
