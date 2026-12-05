"""Enforce the repository's top-level component directories."""

import os
import subprocess
from pathlib import Path

COMPONENT_DIRECTORIES = {
    "apps",
    "assets",
    "contracts",
    "crates",
    "deploy",
    "docs",
    "host",
    "proto",
    "services",
    "tests",
    "tools",
    "ui",
}


def unexpected_directories(root: Path) -> list[str]:
    files = subprocess.check_output(
        ["git", "ls-files", "--cached", "--others", "--exclude-standard", "-z"],
        cwd=root,
    )
    directories = {
        directory
        for file in os.fsdecode(files).split("\0")
        if (directory := file.partition("/")[0]) != file and not directory.startswith(".")
    }
    return sorted(directories - COMPONENT_DIRECTORIES)


def main() -> None:
    unexpected = unexpected_directories(Path.cwd())
    if unexpected:
        raise SystemExit("Unexpected top-level component directories: " + ", ".join(unexpected))


if __name__ == "__main__":
    main()
