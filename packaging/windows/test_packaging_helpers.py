"""Pure checks for Windows packaging helpers. Safe to run outside Windows."""

from __future__ import annotations

import hashlib
import os
import tempfile
import unittest
import zipfile
from pathlib import Path

from build_portaudio import (
    CMAKE_OPTIONS,
    apply_wdmks_free_fix,
    cmake_configure_cmd,
    fetch_with_retry,
    find_built_dll,
)
from build_windows import create_portable_zip, to_numeric_version
from stage_licenses import (
    VENDORED_DIR,
    VENDORED_SHA256,
    license_is_mpl_only,
    license_requires_copyleft,
    normalize_newlines,
    sha256_text_file,
)


class VersionTests(unittest.TestCase):
    def test_plain_version_uses_zero_revision(self) -> None:
        self.assertEqual(to_numeric_version("0.3.2"), "0.3.2.0")
        self.assertEqual(to_numeric_version("0.3.2-beta"), "0.3.2.0")
        self.assertEqual(to_numeric_version("0.3.2-dev.abc1234"), "0.3.2.0")
        self.assertEqual(to_numeric_version("0.4.0-beta.1"), "0.4.0.1")
        self.assertEqual(to_numeric_version("0.4.0b1"), "0.4.0.1")
        self.assertEqual(to_numeric_version("0.4.0-beta.2"), "0.4.0.2")


class PortableZipTests(unittest.TestCase):
    def test_pre_1980_crate_timestamp_is_clamped(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "stage" / "licenses"
            stage.mkdir(parents=True)
            src = stage / "LICENSE"
            src.write_bytes(b"mit\n")
            os.utime(src, (1, 1))
            out = Path(tmp) / "out.zip"
            create_portable_zip(stage.parent, "bundle", out)
            with zipfile.ZipFile(out) as zf:
                self.assertEqual(zf.read("bundle/licenses/LICENSE"), b"mit\n")
                self.assertGreaterEqual(zf.getinfo("bundle/licenses/LICENSE").date_time[0], 1980)


class PortAudioFixTests(unittest.TestCase):
    BUGGY = (
        "    if( result != paNoError )\r\n    {{\r\n        PaUtil_FreeMemory( ksMultipleItem );\r\n    }}\r\n"
    )

    def _tree(self, root: Path, wdmks_sites: int, utils_sites: int) -> None:
        for rel, n in (
            ("src/hostapi/wdmks/pa_win_wdmks.c", wdmks_sites),
            ("src/os/win/pa_win_wdmks_utils.c", utils_sites),
        ):
            path = root / rel
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(("/* x */\r\n" + self.BUGGY.format() * n).encode())

    def test_backport_frees_the_allocation_and_clears_out_param(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._tree(root, 2, 1)
            apply_wdmks_free_fix(root)
            text = (root / "src/hostapi/wdmks/pa_win_wdmks.c").read_bytes().decode()
            self.assertNotIn("PaUtil_FreeMemory( ksMultipleItem );", text)
            self.assertEqual(text.count("PaUtil_FreeMemory( *ksMultipleItem );\r\n        *ksMultipleItem = NULL;\r\n"), 2)
            # PA_USE_WDMKS=OFF still compiles pa_win_wdmks_utils.c (WDM-KS device info), so it must be patched too.
            utils = (root / "src/os/win/pa_win_wdmks_utils.c").read_bytes().decode()
            self.assertNotIn("PaUtil_FreeMemory( ksMultipleItem );", utils)
            self.assertEqual(utils.count("PaUtil_FreeMemory( *ksMultipleItem );\r\n        *ksMultipleItem = NULL;\r\n"), 1)

    def test_backport_refuses_unexpected_source(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            self._tree(root, 1, 1)
            with self.assertRaises(RuntimeError):
                apply_wdmks_free_fix(root)


class PortAudioBuildTests(unittest.TestCase):
    def test_brepro_is_a_cmake_cache_option_not_ldflags(self) -> None:
        self.assertIn("-DCMAKE_SHARED_LINKER_FLAGS=/Brepro", CMAKE_OPTIONS)

    def test_arch_flag_only_for_visual_studio_generators(self) -> None:
        src, bld = Path("src"), Path("bld")
        default = cmake_configure_cmd("cmake", src, bld, {})
        self.assertIn("-A", default)
        vs = cmake_configure_cmd("cmake", src, bld, {"CMAKE_GENERATOR": "Visual Studio 17 2022"})
        self.assertIn("-A", vs)
        ninja = cmake_configure_cmd("cmake", src, bld, {"CMAKE_GENERATOR": "Ninja"})
        self.assertNotIn("-A", ninja)
        self.assertIn("-DCMAKE_BUILD_TYPE=Release", ninja)
        plat = cmake_configure_cmd("cmake", src, bld, {"CMAKE_GENERATOR_PLATFORM": "x64"})
        self.assertNotIn("-A", plat)

    def test_find_built_dll_multi_and_single_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bld = Path(tmp)
            (bld / "portaudio.dll").write_bytes(b"x")
            self.assertEqual(find_built_dll(bld), bld / "portaudio.dll")
            (bld / "Release").mkdir()
            (bld / "Release" / "portaudio.dll").write_bytes(b"y")
            self.assertEqual(find_built_dll(bld), bld / "Release" / "portaudio.dll")

    def test_download_retries_with_timeout_then_succeeds(self) -> None:
        import io

        calls: list[float] = []

        def opener(url: str, timeout: float):
            calls.append(timeout)
            if len(calls) < 3:
                raise TimeoutError("stalled")
            return io.BytesIO(b"payload")

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "f.part"
            fetch_with_retry("https://example.invalid/x", dest, attempts=4, timeout_sec=5.0, opener=opener, sleep=lambda _s: None)
            self.assertEqual(dest.read_bytes(), b"payload")
        self.assertEqual(calls, [5.0, 5.0, 5.0])

    def test_download_gives_up_after_attempts(self) -> None:
        def opener(url: str, timeout: float):
            raise TimeoutError("stalled")

        with tempfile.TemporaryDirectory() as tmp:
            dest = Path(tmp) / "f.part"
            with self.assertRaises(RuntimeError):
                fetch_with_retry("https://example.invalid/x", dest, attempts=2, opener=opener, sleep=lambda _s: None)
            self.assertFalse(dest.exists())


class SmokeLineReaderTests(unittest.TestCase):
    def test_deadline_is_respected_when_child_writes_no_newline(self) -> None:
        import time

        from smoke_test import LineReader

        r_fd, w_fd = os.pipe()
        reader_stream = os.fdopen(r_fd, "r")
        writer = os.fdopen(w_fd, "w")
        try:
            writer.write("first\npartial-without-newline")
            writer.flush()
            start = time.monotonic()
            got = list(LineReader(reader_stream).lines_until(start + 1.0))
            self.assertEqual(got, ["first\n"])
            self.assertLess(time.monotonic() - start, 3.0)
        finally:
            writer.close()


class LicenseExpressionTests(unittest.TestCase):
    def test_dual_mit_apache_is_accepted(self) -> None:
        self.assertFalse(license_requires_copyleft("MIT OR Apache-2.0"))
        self.assertFalse(license_requires_copyleft("Apache-2.0 OR MIT"))
        self.assertFalse(license_requires_copyleft("MIT/Apache-2.0"))

    def test_mit_or_gpl_is_accepted(self) -> None:
        self.assertFalse(license_requires_copyleft("MIT OR GPL-3.0-only"))

    def test_gpl_only_is_rejected(self) -> None:
        self.assertTrue(license_requires_copyleft("GPL-2.0-or-later"))
        self.assertTrue(license_requires_copyleft("LGPL-2.1-or-later"))
        self.assertTrue(license_requires_copyleft("MIT AND GPL-3.0-only"))
        self.assertTrue(license_requires_copyleft(""))

    def test_font_and_expression_is_accepted(self) -> None:
        spdx = "(MIT OR Apache-2.0) AND OFL-1.1 AND Ubuntu-font-1.0"
        self.assertFalse(license_requires_copyleft(spdx))

    def test_mpl_only(self) -> None:
        self.assertTrue(license_is_mpl_only("MPL-2.0"))
        self.assertFalse(license_is_mpl_only("MIT OR MPL-2.0"))
        self.assertFalse(license_requires_copyleft("MPL-2.0"))

    def test_crlf_checkout_matches_lf_license_hash(self) -> None:
        rel = "portaudio/LICENSE.txt"
        path = VENDORED_DIR / rel
        self.assertEqual(sha256_text_file(path), VENDORED_SHA256[rel])
        crlf = path.read_bytes().replace(b"\n", b"\r\n")
        self.assertEqual(hashlib.sha256(normalize_newlines(crlf)).hexdigest(), VENDORED_SHA256[rel])


if __name__ == "__main__":
    unittest.main()
