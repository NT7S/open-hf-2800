"""Build native Arch Linux (.pkg.tar.zst) package from a local checkout (used in Arch CI container)."""

from __future__ import annotations

import argparse
import hashlib
from pathlib import Path
import re
import shutil
import subprocess
import tarfile

REPO_ROOT = Path(__file__).resolve().parents[2]
ARCH_DIR = Path(__file__).resolve().parent


def arch_pkgver(version: str) -> str:
    """Convert SemVer (`0.5.0-beta.1`, `0.5.0-dev.abc1234`) to a valid Arch `pkgver`.

    Arch `pkgver` forbids hyphens (`-`), and `vercmp 0.5.0beta1 0.5.0` == `-1` so
    numbered betas upgrade cleanly to final `0.5.0`.
    """
    clean = version.strip().lstrip("vV")
    m = re.match(r"^(\d+(?:\.\d+)*)-([A-Za-z]+)\.?(\d+)$", clean)
    if m:
        return f"{m.group(1)}{m.group(2).lower()}{m.group(3)}"
    # `preview-*` builds append `-<suffix>` to the base version. Map the suffix to a glued
    # `pre<suffix>` segment so `vercmp 0.5.0beta1pre2 0.5.0beta1` == `-1`: a preview sorts below
    # the release it previews (a `.`-separated suffix would sort above it).
    m = re.match(r"^(\d+(?:\.\d+)*)(?:-([A-Za-z]+)\.?(\d+))?-(\d[0-9A-Za-z.]*|[0-9A-Za-z.]+)$", clean)
    if m and (m.group(2) is not None or m.group(4)[0].isdigit()):
        pre = f"{m.group(2).lower()}{m.group(3)}" if m.group(2) is not None else ""
        suffix = re.sub(r"[^0-9A-Za-z]", "", m.group(4)).lower()
        return f"{m.group(1)}{pre}pre{suffix}"
    return re.sub(r"[^0-9A-Za-z._]", ".", clean)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


def render_pkgbuild_for_local_tarball(template_text: str, version: str, tarball_name: str, tarball_sha256: str) -> str:
    tagver = version.strip().lstrip("vV")
    pkgver = arch_pkgver(tagver)
    out = re.sub(r"(?m)^_tagver=.*$", f"_tagver={tagver}", template_text)
    out = re.sub(r"(?m)^pkgver=.*$", f"pkgver={pkgver}", out)
    out = re.sub(r"(?m)^_srcdir=.*$", f"_srcdir={SOURCE_TOP_PREFIX}{tagver}", out)
    out = re.sub(r"(?m)^source=.*$", f'source=("{tarball_name}")', out)
    out = re.sub(r"(?m)^sha256sums=.*$", f"sha256sums=('{tarball_sha256}')", out)
    return out


SOURCE_TOP_PREFIX = "open-hf-2800-"


def tracked_files(repo_root: Path) -> list[str]:
    """Paths git tracks in `repo_root` (working-tree contents, so uncommitted edits are included).

    Untracked files (local logs, inboxes, scratch data) are never packed. `safe.directory` lets the
    unprivileged makepkg user read a checkout owned by another user (the Arch CI container).
    """
    proc = subprocess.run(
        ["git", "-c", f"safe.directory={repo_root}", "ls-files", "-z"],
        cwd=repo_root,
        check=True,
        capture_output=True,
    )
    return [p for p in proc.stdout.decode("utf-8").split("\0") if p]


def create_source_tarball(repo_root: Path, tagver: str, out_tar: Path) -> None:
    """Pack the git-tracked files of the checkout into a source tarball for makepkg."""
    top = f"{SOURCE_TOP_PREFIX}{tagver}"
    with tarfile.open(out_tar, "w:gz", compresslevel=6) as tf:
        for rel in sorted(tracked_files(repo_root)):
            path = repo_root / rel
            if not path.is_file():
                continue  # deleted in the working tree but not yet committed
            tf.add(path, arcname=f"{top}/{rel}", recursive=False)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Build Arch Linux .pkg.tar.zst for open-hf-2800")
    parser.add_argument("--version", required=True, help="Release version string (e.g. 0.5.0-beta.1)")
    parser.add_argument("--work-dir", default="/tmp/ohf-arch-build", help="Writable makepkg work directory")
    parser.add_argument("--out-dir", default="dist/arch/release", help="Release output directory")
    parser.add_argument("--nocheck", action="store_true", help="Pass --nocheck to makepkg")
    args = parser.parse_args(argv)

    tagver = args.version.strip().lstrip("vV")
    work_dir = Path(args.work_dir).resolve()
    release_dir = (REPO_ROOT / args.out_dir).resolve()
    if work_dir.exists():
        shutil.rmtree(work_dir)
    work_dir.mkdir(parents=True, exist_ok=True)
    release_dir.mkdir(parents=True, exist_ok=True)

    tarball_name = f"open-hf-2800-{tagver}.tar.gz"
    tarball_path = work_dir / tarball_name
    print(f"Packing source tarball -> {tarball_path}", flush=True)
    create_source_tarball(REPO_ROOT, tagver, tarball_path)
    tar_sha = sha256_file(tarball_path)

    template = (ARCH_DIR / "PKGBUILD").read_text(encoding="utf-8")
    rendered = render_pkgbuild_for_local_tarball(template, tagver, tarball_name, tar_sha)
    (work_dir / "PKGBUILD").write_text(rendered, encoding="utf-8")

    cmd = ["makepkg", "-f"]
    if args.nocheck:
        cmd.append("--nocheck")
    print(f"+ {' '.join(cmd)} (cwd={work_dir})", flush=True)
    subprocess.run(cmd, cwd=work_dir, check=True)

    pkgs = sorted(p for p in work_dir.glob("open-hf-2800-*.pkg.tar.zst") if "-debug-" not in p.name)
    if not pkgs:
        raise FileNotFoundError(f"No .pkg.tar.zst produced in {work_dir}")

    pkg_src = pkgs[-1]
    dest = release_dir / pkg_src.name
    shutil.copy2(pkg_src, dest)
    checksums = release_dir / "SHA256SUMS-arch-x86_64.txt"
    line = f"{sha256_file(dest)}  {dest.name}"
    checksums.write_text(line + "\n", encoding="utf-8")
    print(f"\nBuilt Arch Linux package:\n  {line}", flush=True)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
