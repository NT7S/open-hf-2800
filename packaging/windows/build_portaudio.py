"""Build the Windows x64 PortAudio DLL that ships inside ohf-daemon.

python-sounddevice 0.5.6 bundles a stock PortAudio 19.7.0 DLL. That release
has a bug in its Windows kernel-streaming (WDM/KS) code: when a driver answers
a KSPROPERTY_PIN_DATARANGES query inconsistently, PortAudio frees the address
of a stack variable instead of the heap allocation. Windows then terminates the
process with 0xC0000374 (STATUS_HEAP_CORRUPTION) inside Pa_Initialize(), before
Python can catch anything. FlexRadio DAX endpoints are a known trigger, so the
crash hits `ohf-daemon --list-audio` and GUI start-up on SmartSDR stations.

Upstream report and fix (merged to PortAudio master on 2026-09-17, not yet in a
tagged release):
  https://github.com/PortAudio/portaudio/issues/1176
  https://github.com/PortAudio/portaudio/pull/1177 (commit 17967f3)

This module downloads the official, hash-pinned PortAudio 19.7.0 source,
backports that three-line fix, and builds the DLL with:
  - MME, DirectSound and WASAPI host APIs (unchanged),
  - the WDM/KS *host API* turned off, so PortAudio no longer opens a
    kernel-streaming pin on every audio filter at start-up (the riskiest
    enumeration path, and one no ham digital-mode setup needs),
  - WDM/KS *device info* kept on (patched), so MME/DirectSound still report
    real channel counts,
  - no ASIO (same as the stock DLL we shipped before),
  - the static MSVC runtime (no Visual C++ redistributable needed).
"""

from __future__ import annotations

import argparse
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import time
import urllib.request

PORTAUDIO_VERSION = "19.7.0"
PORTAUDIO_TGZ_NAME = "pa_stable_v190700_20210406.tgz"
PORTAUDIO_URL = f"https://files.portaudio.com/archives/{PORTAUDIO_TGZ_NAME}"
PORTAUDIO_SHA256 = "47efbf42c77c19a05d22e627d42873e991ec0c1357219c0d74ce6a2948cb2def"

DLL_NAME = "libportaudio64bit.dll"

CMAKE_OPTIONS = (
    "-DPA_USE_ASIO=OFF",
    "-DPA_USE_DS=ON",
    "-DPA_USE_WMME=ON",
    "-DPA_USE_WASAPI=ON",
    "-DPA_USE_WDMKS=OFF",
    "-DPA_USE_WDMKS_DEVICE_INFO=ON",
    "-DPA_DLL_LINK_WITH_STATIC_RUNTIME=ON",
    "-DPA_BUILD_STATIC=OFF",
    "-DPA_BUILD_SHARED=ON",
    "-DPA_BUILD_TESTS=OFF",
    "-DPA_BUILD_EXAMPLES=OFF",
    # PortAudio 19.7.0 declares cmake_minimum_required(2.8); CMake 4 needs this.
    "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
    # Reproducible link (no timestamp in the PE header). Passed as a cache variable rather
    # than via LDFLAGS so it applies regardless of the caller's environment or generator.
    "-DCMAKE_SHARED_LINKER_FLAGS=/Brepro",
)

DOWNLOAD_TIMEOUT_SEC = 60.0
DOWNLOAD_ATTEMPTS = 4

# Backport of PortAudio commit 17967f32de95f2179e7f7caa9632a79c5d59a2ea.
# (relative path, buggy text, fixed text, expected occurrences)
_FREE_BUG = "PaUtil_FreeMemory( ksMultipleItem );"
_FREE_FIX = "PaUtil_FreeMemory( *ksMultipleItem );\n{indent}*ksMultipleItem = NULL;"
SOURCE_FIXES = (
    ("src/hostapi/wdmks/pa_win_wdmks.c", 2),
    ("src/os/win/pa_win_wdmks_utils.c", 1),
)

# Host API names compiled into the DLL. Used by smoke_test.py as well.
REQUIRED_HOST_API_STRINGS = (b"MME", b"Windows DirectSound", b"Windows WASAPI")
FORBIDDEN_HOST_API_STRINGS = (b"Windows WDM-KS", b"ASIO")


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def apply_wdmks_free_fix(source_root: Path) -> None:
    """Backport PortAudio #1177. Refuses to build if the source is not as expected."""
    for rel, expected in SOURCE_FIXES:
        path = source_root / rel
        lines = path.read_bytes().decode("utf-8").splitlines(keepends=True)
        out: list[str] = []
        hits = 0
        for line in lines:
            stripped = line.strip()
            if stripped == _FREE_BUG:
                indent = line[: len(line) - len(line.lstrip())]
                eol = "\r\n" if line.endswith("\r\n") else "\n"
                out.append(indent + _FREE_FIX.format(indent=indent).replace("\n", eol) + eol)
                hits += 1
            else:
                out.append(line)
        if hits != expected:
            raise RuntimeError(f"{rel}: expected {expected} WDM/KS free bug site(s), found {hits}")
        path.write_bytes("".join(out).encode("utf-8"))
        if _FREE_BUG in path.read_bytes().decode("utf-8"):
            raise RuntimeError(f"{rel}: WDM/KS free bug still present after patching")


def fetch_with_retry(
    url: str,
    dest: Path,
    attempts: int = DOWNLOAD_ATTEMPTS,
    timeout_sec: float = DOWNLOAD_TIMEOUT_SEC,
    opener=urllib.request.urlopen,
    sleep=time.sleep,
) -> None:
    """Download `url` to `dest` with a per-request socket timeout and exponential back-off.

    `urlretrieve` has no timeout, so a stalled server could hang CI until the job limit.
    """
    last: Exception | None = None
    for attempt in range(1, attempts + 1):
        print(f"Downloading {url} (attempt {attempt}/{attempts})...", flush=True)
        try:
            with opener(url, timeout=timeout_sec) as resp, dest.open("wb") as out:
                shutil.copyfileobj(resp, out, 1024 * 1024)
            return
        except Exception as exc:  # URLError, socket timeout, HTTP errors, truncated reads
            last = exc
            dest.unlink(missing_ok=True)
            print(f"  download failed: {exc}", flush=True)
            if attempt < attempts:
                sleep(min(30.0, 2.0 ** attempt))
    raise RuntimeError(f"could not download {url} after {attempts} attempts: {last}")


def cmake_configure_cmd(cmake: str, source_root: Path, build_dir: Path, env: dict[str, str]) -> list[str]:
    """CMake configure command. `-A x64` is only valid for Visual Studio generators, so it is
    passed only when no other generator was requested via CMAKE_GENERATOR; single-config
    generators (Ninja, NMake) get CMAKE_BUILD_TYPE=Release instead."""
    cmd = [cmake, "-S", str(source_root), "-B", str(build_dir)]
    generator = env.get("CMAKE_GENERATOR", "").strip()
    if not generator or generator.startswith("Visual Studio"):
        if not env.get("CMAKE_GENERATOR_PLATFORM", "").strip():
            cmd += ["-A", "x64"]
    else:
        cmd.append("-DCMAKE_BUILD_TYPE=Release")
    return cmd + list(CMAKE_OPTIONS)


def find_built_dll(build_dir: Path) -> Path:
    """Multi-config generators put the DLL in Release/, single-config ones in the build root."""
    built = sorted(build_dir.glob("Release/portaudio*.dll")) or sorted(build_dir.glob("portaudio*.dll"))
    if len(built) != 1:
        raise FileNotFoundError(f"expected one PortAudio DLL in {build_dir}, found {built}")
    return built[0]


def download_source(cache_dir: Path) -> Path:
    cache_dir.mkdir(parents=True, exist_ok=True)
    tgz = cache_dir / PORTAUDIO_TGZ_NAME
    if tgz.is_file() and sha256_file(tgz) == PORTAUDIO_SHA256:
        print(f"Using cached {tgz}", flush=True)
        return tgz
    part = tgz.with_suffix(".tgz.part")
    fetch_with_retry(PORTAUDIO_URL, part)
    digest = sha256_file(part)
    if digest != PORTAUDIO_SHA256:
        part.unlink(missing_ok=True)
        raise RuntimeError(
            f"PortAudio SHA-256 mismatch for {PORTAUDIO_TGZ_NAME}: expected {PORTAUDIO_SHA256}, got {digest}"
        )
    part.replace(tgz)
    return tgz


def check_dll_host_apis(dll: Path) -> None:
    data = dll.read_bytes()
    missing = [s.decode() for s in REQUIRED_HOST_API_STRINGS if s not in data]
    present = [s.decode() for s in FORBIDDEN_HOST_API_STRINGS if s in data]
    if missing or present:
        raise RuntimeError(f"{dll.name}: missing host APIs {missing}, unexpected host APIs {present}")


def build_portaudio(work_dir: Path, cache_dir: Path) -> Path:
    tgz = download_source(cache_dir)
    src_parent = work_dir / "portaudio-src"
    build_dir = work_dir / "portaudio-build"
    for d in (src_parent, build_dir):
        if d.exists():
            shutil.rmtree(d)
    src_parent.mkdir(parents=True)
    with tarfile.open(tgz, "r:gz") as tf:
        tf.extractall(src_parent, filter="data")
    source_root = src_parent / "portaudio"
    apply_wdmks_free_fix(source_root)

    env = os.environ.copy()
    cmake = shutil.which("cmake") or "cmake"
    cmd = cmake_configure_cmd(cmake, source_root, build_dir, env)
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True, env=env)
    cmd = [cmake, "--build", str(build_dir), "--config", "Release"]
    print("+ " + " ".join(cmd), flush=True)
    subprocess.run(cmd, check=True, env=env)

    out = work_dir / DLL_NAME
    shutil.copy2(find_built_dll(build_dir), out)
    check_dll_host_apis(out)
    print(f"Built {out} sha256={sha256_file(out)}", flush=True)
    return out


def replace_bundled_dll(daemon_dir: Path, dll: Path) -> Path:
    """Swap python-sounddevice's stock DLL in the frozen daemon for ours."""
    targets = [p for p in daemon_dir.rglob(DLL_NAME) if "portaudio-binaries" in p.as_posix()]
    if len(targets) != 1:
        raise FileNotFoundError(f"expected one bundled {DLL_NAME} in {daemon_dir}, found {targets}")
    shutil.copy2(dll, targets[0])
    if sha256_file(targets[0]) != sha256_file(dll):
        raise RuntimeError("bundled PortAudio DLL was not replaced")
    return targets[0]


def build_info_text(dll: Path) -> str:
    return "\n".join(
        [
            f"libportaudio64bit.dll in this package is PortAudio {PORTAUDIO_VERSION} built from source.",
            f"Source: {PORTAUDIO_URL}",
            f"Source SHA-256: {PORTAUDIO_SHA256}",
            "Change: backport of PortAudio commit 17967f32de95f2179e7f7caa9632a79c5d59a2ea",
            "  (WDMKS: free the allocation, not the caller's pointer; PortAudio issue #1176).",
            "CMake options: " + " ".join(CMAKE_OPTIONS),
            "Host APIs: MME, Windows DirectSound, Windows WASAPI (no WDM-KS host API, no ASIO).",
            f"DLL SHA-256: {sha256_file(dll)}",
            "",
        ]
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out-dir", default="dist/windows")
    args = parser.parse_args(argv)
    out_root = Path(args.out_dir).resolve()
    build_portaudio(out_root / "work", out_root / "cache")
    return 0


if __name__ == "__main__":
    sys.exit(main())
