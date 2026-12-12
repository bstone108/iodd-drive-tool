#!/usr/bin/env python3
"""Cross-platform CLI test harness.

Runs, in order:

1. ``scripts/next-version --self-test``
2. ``cargo test`` (unit tests, ``tests/images.rs``, and ``tests/regression.rs``)
3. A debug build of ``iodd-drive-tool``, then headless smoke checks in a temp
   directory: create ``.ima`` / ``.vhd`` / ``.rmd``, inspect them, convert a
   VHD to raw ``.dsk`` with and without ``--clear-space``, and print fragment reports.

Usage: ``python3 scripts/run-test-harness.py`` from the repository root.
"""

from __future__ import annotations

import os
import subprocess
import sys
import tempfile
from pathlib import Path


ROOT = Path(__file__).resolve().parent.parent


def run(argv: list[str], cwd: Path | None = None) -> str:
    print("+", " ".join(argv), flush=True)
    completed = subprocess.run(
        argv,
        cwd=cwd or ROOT,
        check=False,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    if completed.stdout:
        print(completed.stdout, end="" if completed.stdout.endswith("\n") else "\n")
    if completed.returncode != 0:
        raise SystemExit(completed.returncode)
    return completed.stdout


def binary_path() -> Path:
    name = "iodd-drive-tool.exe" if os.name == "nt" else "iodd-drive-tool"
    path = ROOT / "target" / "debug" / name
    if not path.is_file():
        raise SystemExit(f"Missing CLI binary: {path}")
    return path


def field(text: str, key: str) -> str:
    prefix = f"{key}:"
    for line in text.splitlines():
        if line.startswith(prefix):
            return line[len(prefix) :].strip()
    raise SystemExit(f"Smoke output is missing {prefix}\n{text}")


def smoke(binary: Path) -> None:
    with tempfile.TemporaryDirectory(prefix="iodd-harness-") as temp:
        folder = Path(temp)
        created = run(
            [
                str(binary),
                "create",
                "--kind",
                "floppy",
                "--output-dir",
                str(folder),
                "--name",
                "boot",
            ]
        )
        ima = Path(field(created, "created"))
        assert ima.is_file(), ima
        assert ima.stat().st_size == 1_474_560, ima.stat().st_size
        assert "fragments:" in created

        created = run(
            [
                str(binary),
                "create",
                "--kind",
                "hard",
                "--size",
                "1 MiB",
                "--output-dir",
                str(folder),
                "--name",
                "disk",
            ]
        )
        vhd = Path(field(created, "created"))
        assert vhd.suffix == ".vhd"
        assert vhd.stat().st_size == 1024 * 1024 + 512

        created = run(
            [
                str(binary),
                "create",
                "--kind",
                "flash",
                "--size",
                "1 MiB",
                "--output-dir",
                str(folder),
                "--name",
                "stick",
            ]
        )
        rmd = Path(field(created, "created"))
        assert rmd.suffix == ".rmd"
        assert rmd.stat().st_size == 1024 * 1024 + 512

        inspected = run([str(binary), "inspect", str(vhd)])
        assert field(inspected, "format") == "Fixed VHD"
        assert field(inspected, "virtual-size") == str(1024 * 1024)
        assert "fragments:" in inspected

        converted = run(
            [
                str(binary),
                "convert",
                str(vhd),
                "--op",
                "to-dsk",
                "--output-dir",
                str(folder),
                "--name",
                "disk",
                "--no-clear-space",
            ]
        )
        dsk = Path(field(converted, "wrote"))
        assert dsk.is_file()
        assert dsk.stat().st_size == 1024 * 1024
        assert field(converted, "clear-space") == "off"
        assert vhd.is_file(), "conversion must keep the original"
        assert vhd.stat().st_size == 1024 * 1024 + 512

        cleared = run(
            [
                str(binary),
                "convert",
                str(vhd),
                "--op",
                "to-dsk",
                "--output-dir",
                str(folder),
                "--name",
                "disk-cleared",
                "--clear-space",
            ]
        )
        cleared_dsk = Path(field(cleared, "wrote"))
        assert cleared_dsk.is_file()
        assert cleared_dsk.stat().st_size == 1024 * 1024
        assert field(cleared, "clear-space") in {"ready", "skipped"}
        assert vhd.is_file(), "pre-clear must not modify the source image"
        assert vhd.stat().st_size == 1024 * 1024 + 512

        fragments = run([str(binary), "fragments", str(ima)])
        assert field(fragments, "fragments")
        assert field(fragments, "extents")
        assert field(fragments, "contiguous") in {"yes", "no"}
        print("CLI smoke checks passed")


def main() -> int:
    python = sys.executable
    run([python, str(ROOT / "scripts" / "next-version"), "--self-test"])
    run(["cargo", "test"])
    run(["cargo", "build", "--bin", "iodd-drive-tool"])
    smoke(binary_path())
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
