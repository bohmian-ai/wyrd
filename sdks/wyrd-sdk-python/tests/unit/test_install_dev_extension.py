"""Regression tests for editable Python extension installation via host Cargo."""

from __future__ import annotations

import importlib.metadata
import importlib.util
import sys
from pathlib import Path

SDK_DIR = Path(__file__).resolve().parents[2]
SCRIPT_PATH = SDK_DIR / "scripts" / "install_dev_extension.py"


def _load_installer():
    spec = importlib.util.spec_from_file_location("wyrd_install_dev_extension", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def test_install_from_external_target_preserves_metadata_and_native_wheel_tag(
    tmp_path: Path,
) -> None:
    installer = _load_installer()
    ext_target = tmp_path / "external-cargo-target"
    cdylib = ext_target / "debug" / installer._host_cdylib_name()
    cdylib.parent.mkdir(parents=True)
    cdylib.write_bytes(b"fake-cdylib-bytes")

    pkg_dir = tmp_path / "pkg" / "wyrd"
    pkg_dir.mkdir(parents=True)
    site_packages = tmp_path / "site-packages"
    bin_dir = tmp_path / "bin"

    installed, dist_info = installer.install_from_target(
        ext_target,
        "dev",
        package_dir=pkg_dir,
        site_packages=site_packages,
        bin_dir=bin_dir,
    )

    assert installed.read_bytes() == b"fake-cdylib-bytes"
    assert (site_packages / "wyrd_ai.pth").is_file()
    assert (bin_dir / "wyrd").is_file()

    metadata = (dist_info / "METADATA").read_text(encoding="utf-8")
    assert "Author: Wyrd contributors" in metadata
    assert "License: Apache-2.0" in metadata
    assert "Description-Content-Type: text/markdown" in metadata
    assert "Python SDK for Wyrd, the real-time verification system" in metadata

    wheel = (dist_info / "WHEEL").read_text(encoding="utf-8")
    assert "py3-none-any" not in wheel
    assert "Tag: cp311-abi3-" in wheel


def test_installed_editable_distribution_metadata_and_console_script() -> None:
    meta = importlib.metadata.metadata("wyrd-ai")
    assert meta["Author"] == "Wyrd contributors"
    assert meta["License"] == "Apache-2.0"
    assert "Python SDK for Wyrd" in str(meta.json.get("description", ""))
    console_scripts = importlib.metadata.entry_points(group="console_scripts")
    wyrd_eps = [ep for ep in console_scripts if ep.name == "wyrd"]
    assert wyrd_eps and wyrd_eps[0].value == "wyrd.cli:run_wyrd_cli"
    cli_bin = Path(sys.executable).parent / "wyrd"
    assert cli_bin.is_file()
