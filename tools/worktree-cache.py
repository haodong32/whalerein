#!/usr/bin/env python3
# /// script
# requires-python = ">=3.9"
# dependencies = []
# ///
"""Seed a new worktree's Cargo target directory from the primary checkout."""

import os
import shutil
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory


def copy_target(source: Path, destination: Path) -> None:
    if sys.platform == "darwin":
        subprocess.run(["/bin/cp", "-cRpP", source, destination], check=True)
    elif sys.platform.startswith("linux") and shutil.which("cp"):
        subprocess.run(["cp", "-a", "--reflink=auto", source, destination], check=True)
    else:
        shutil.copytree(source, destination, symlinks=True)


def main() -> None:
    if any(
        os.environ.get(name)
        for name in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_BUILD_DIR")
    ):
        return

    root = Path(__file__).resolve().parents[1]
    worktrees = subprocess.check_output(
        ["git", "worktree", "list", "--porcelain", "-z"], cwd=root
    )
    primary = Path(os.fsdecode(worktrees.split(b"\0", 1)[0].removeprefix(b"worktree ")))
    source = primary / "target"
    target = root / "target"
    if target.exists() or target.is_symlink() or source.is_symlink() or not source.is_dir():
        return

    scratch = root / ".local-docs"
    scratch.mkdir(exist_ok=True)
    with TemporaryDirectory(prefix="cargo-cache-", dir=scratch) as staging:
        staged_target = Path(staging) / "target"
        copy_target(source, staged_target)
        try:
            staged_target.rename(target)
        except OSError:
            if target.exists() or target.is_symlink():
                return
            raise
    print("Seeded the worktree's Cargo target cache from the primary checkout.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.CalledProcessError) as exc:
        sys.exit(f"Could not seed Cargo target cache: {exc}")
