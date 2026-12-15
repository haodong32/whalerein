"""Validate node-local migration numbering and uniqueness."""

from __future__ import annotations

import re
import sys
from pathlib import Path

MIGRATION_GLOB = "services/access/internal/store/migrations_sqlite/*.sql"
NAME_PATTERN = re.compile(r"^(\d{3})_[a-z0-9_]+\.sql$")


def migration_names(directory: Path) -> list[str]:
    return sorted(path.name for path in directory.glob("*.sql"))


def validate(names: list[str]) -> list[str]:
    """Return one message per numbering violation, in file order."""
    problems: list[str] = []
    numbers: dict[int, str] = {}
    previous = 0
    for name in names:
        match = NAME_PATTERN.match(name)
        if not match:
            problems.append(f"{name}: expected NNN_snake_case.sql")
            continue
        number = int(match.group(1))
        if number in numbers:
            problems.append(f"{name}: number {number:03d} already used by {numbers[number]}")
        numbers[number] = name
        if number <= previous:
            problems.append(f"{name}: number {number:03d} is not strictly increasing")
        previous = max(previous, number)
    return problems


def main() -> None:
    root = Path.cwd()
    directory = root / "services/access/internal/store/migrations_sqlite"
    if not directory.is_dir():
        raise SystemExit(f"missing migration directory: {directory}")
    problems = validate(migration_names(directory))
    if problems:
        sys.stderr.write("Migration numbering is invalid:\n")
        for problem in problems:
            sys.stderr.write(f"  {problem}\n")
        raise SystemExit(1)


if __name__ == "__main__":
    main()
