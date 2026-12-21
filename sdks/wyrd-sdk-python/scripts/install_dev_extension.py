"""Build and atomically install the editable `wyrd._wyrd` native extension via Cargo."""

from __future__ import annotations

import argparse
import importlib.machinery
import json
import os
import shutil
import stat
import subprocess
import sys
import sysconfig
import tempfile
from pathlib import Path

import tomllib

SDK_DIR = Path(__file__).resolve().parents[1]
REPO_ROOT = SDK_DIR.parents[1]
PYTHON_SRC = SDK_DIR / "python"
PACKAGE_DIR = PYTHON_SRC / "wyrd"


def _host_cdylib_name() -> str:
    if sys.platform == "darwin":
        return "lib_wyrd.dylib"
    if sys.platform.startswith("linux"):
        return "lib_wyrd.so"
    raise RuntimeError(f"unsupported host platform for wyrd-sdk-python: {sys.platform}")


def _extension_filename() -> str:
    if ".abi3.so" in importlib.machinery.EXTENSION_SUFFIXES:
        return "_wyrd.abi3.so"
    suffix = sysconfig.get_config_var("EXT_SUFFIX")
    if not suffix:
        raise RuntimeError("Python interpreter reported no EXT_SUFFIX")
    return f"_wyrd{suffix}"


def _native_wheel_tag() -> str:
    plat = sysconfig.get_platform().replace("-", "_").replace(".", "_")
    return f"cp311-abi3-{plat}"


def _display_path(path: Path) -> str:
    try:
        return str(path.resolve().relative_to(REPO_ROOT.resolve()))
    except ValueError:
        return str(path)


def _atomic_install(src: Path, dst_dir: Path, filename: str) -> Path:
    dst = dst_dir / filename
    for existing in dst_dir.glob("_wyrd*.so"):
        if existing.name != filename:
            existing.unlink()
    for existing in dst_dir.glob("_wyrd*.dylib"):
        if existing.name != filename:
            existing.unlink()
    fd, tmp_name = tempfile.mkstemp(prefix=f".{filename}.", dir=dst_dir)
    os.close(fd)
    tmp_path = Path(tmp_name)
    try:
        shutil.copyfile(src, tmp_path)
        shutil.copymode(src, tmp_path)
        os.replace(tmp_path, dst)
    except BaseException:
        tmp_path.unlink(missing_ok=True)
        raise
    return dst


def _normalize_dist_name(name: str) -> str:
    return name.replace("-", "_")


def _ensure_editable_metadata(
    site_packages: Path | None = None,
    bin_dir: Path | None = None,
) -> Path:
    pyproject = tomllib.loads((SDK_DIR / "pyproject.toml").read_text(encoding="utf-8"))
    project = pyproject["project"]
    name: str = project["name"]
    version: str = project["version"]
    dist_name = _normalize_dist_name(name)

    site_packages = site_packages or Path(sysconfig.get_paths()["purelib"])
    bin_dir = bin_dir or Path(sysconfig.get_paths()["scripts"])
    site_packages.mkdir(parents=True, exist_ok=True)

    pth_path = site_packages / f"{dist_name}.pth"
    pth_content = f"{PYTHON_SRC.resolve()}\n"
    if not pth_path.exists() or pth_path.read_text(encoding="utf-8") != pth_content:
        pth_path.write_text(pth_content, encoding="utf-8")

    for old_info in site_packages.glob(f"{dist_name}-*.dist-info"):
        if old_info.name != f"{dist_name}-{version}.dist-info":
            shutil.rmtree(old_info)

    dist_info = site_packages / f"{dist_name}-{version}.dist-info"
    dist_info.mkdir(parents=True, exist_ok=True)

    metadata_lines = [
        "Metadata-Version: 2.1",
        f"Name: {name}",
        f"Version: {version}",
        f"Summary: {project.get('description', '')}",
    ]
    authors = [
        author["name"]
        for author in project.get("authors", [])
        if isinstance(author, dict) and author.get("name")
    ]
    if authors:
        metadata_lines.append(f"Author: {', '.join(authors)}")
    license_field = project.get("license")
    if isinstance(license_field, dict) and license_field.get("text"):
        metadata_lines.append(f"License: {license_field['text']}")
    elif isinstance(license_field, str) and license_field:
        metadata_lines.append(f"License: {license_field}")
    metadata_lines.append(f"Requires-Python: {project.get('requires-python', '>=3.11')}")
    for dep in project.get("dependencies", []):
        metadata_lines.append(f"Requires-Dist: {dep}")
    for extra, deps in project.get("optional-dependencies", {}).items():
        metadata_lines.append(f"Provides-Extra: {extra}")
        for dep in deps:
            metadata_lines.append(f"Requires-Dist: {dep} ; extra == '{extra}'")

    readme = project.get("readme")
    readme_body = ""
    if isinstance(readme, dict):
        content_type = readme.get("content-type")
        if content_type:
            metadata_lines.append(f"Description-Content-Type: {content_type}")
        if readme.get("text"):
            readme_body = str(readme["text"])
        elif readme.get("file"):
            readme_body = (SDK_DIR / str(readme["file"])).read_text(encoding="utf-8")
    elif isinstance(readme, str):
        readme_body = (SDK_DIR / readme).read_text(encoding="utf-8")

    metadata_text = "\n".join(metadata_lines) + "\n"
    if readme_body:
        metadata_text += "\n" + readme_body.rstrip("\n") + "\n"
    (dist_info / "METADATA").write_text(metadata_text, encoding="utf-8")

    (dist_info / "WHEEL").write_text(
        "Wheel-Version: 1.0\n"
        "Generator: wyrd-dev-cargo\n"
        "Root-Is-Purelib: false\n"
        f"Tag: {_native_wheel_tag()}\n",
        encoding="utf-8",
    )
    (dist_info / "INSTALLER").write_text("wyrd-dev-cargo\n", encoding="utf-8")
    (dist_info / "direct_url.json").write_text(
        json.dumps({"url": SDK_DIR.resolve().as_uri(), "dir_info": {"editable": True}}) + "\n",
        encoding="utf-8",
    )

    scripts = project.get("scripts", {})
    record_entries: list[str] = [
        f"{dist_name}.pth,,",
        f"{dist_info.name}/METADATA,,",
        f"{dist_info.name}/WHEEL,,",
        f"{dist_info.name}/INSTALLER,,",
        f"{dist_info.name}/direct_url.json,,",
        f"{dist_info.name}/RECORD,,",
    ]
    if scripts:
        ep_lines = ["[console_scripts]"]
        for cmd, target in scripts.items():
            ep_lines.append(f"{cmd}={target}")
        (dist_info / "entry_points.txt").write_text("\n".join(ep_lines) + "\n", encoding="utf-8")
        record_entries.append(f"{dist_info.name}/entry_points.txt,,")

        bin_dir.mkdir(parents=True, exist_ok=True)
        for cmd, target in scripts.items():
            module_name, func_name = target.split(":", 1)
            wrapper = bin_dir / cmd
            wrapper.write_text(
                f"#!{sys.executable}\n"
                "import sys\n"
                f"from {module_name} import {func_name}\n"
                "if __name__ == '__main__':\n"
                f"    sys.exit({func_name}())\n",
                encoding="utf-8",
            )
            mode = wrapper.stat().st_mode
            wrapper.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
            rel_bin = os.path.relpath(wrapper, site_packages)
            record_entries.append(f"{rel_bin},,")
    (dist_info / "RECORD").write_text("\n".join(record_entries) + "\n", encoding="utf-8")
    return dist_info


def install_from_target(
    target_dir: Path,
    profile: str,
    package_dir: Path = PACKAGE_DIR,
    site_packages: Path | None = None,
    bin_dir: Path | None = None,
) -> tuple[Path, Path]:
    """Install an already-built cdylib from `target_dir` and update editable metadata."""
    profile_dir = "debug" if profile == "dev" else "release"
    built = target_dir / profile_dir / _host_cdylib_name()
    if not built.is_file():
        raise FileNotFoundError(f"expected built Python extension at {built}")
    installed = _atomic_install(built, package_dir, _extension_filename())
    dist_info = _ensure_editable_metadata(site_packages=site_packages, bin_dir=bin_dir)
    print(f"installed {_display_path(installed)} from {_display_path(built)}")
    return installed, dist_info


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--features",
        default="testing",
        help="Comma-separated Cargo features to enable on wyrd-sdk-python (default: testing)",
    )
    parser.add_argument(
        "--profile",
        default="dev",
        choices=("dev", "release"),
        help="Cargo build profile (default: dev)",
    )
    args = parser.parse_args()

    cmd = ["cargo", "build", "--locked", "-p", "wyrd-sdk-python", "--features", args.features]
    if args.profile == "release":
        cmd.append("--release")

    subprocess.run(cmd, cwd=REPO_ROOT, check=True)

    target_dir = Path(os.environ.get("CARGO_TARGET_DIR") or (REPO_ROOT / "target"))
    if not target_dir.is_absolute():
        target_dir = REPO_ROOT / target_dir
    install_from_target(target_dir, args.profile)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
