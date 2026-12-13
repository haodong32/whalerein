"""Migration numbering must stay monotonic and unique."""

from repo.migrations import validate


def test_accepts_monotonic_unique_names():
    assert validate(["001_schema.sql", "002_pending_routes.sql", "010_owner.sql"]) == []


def test_rejects_duplicate_number():
    problems = validate(["001_schema.sql", "001_other.sql"])
    assert problems and "already used" in problems[0]


def test_rejects_non_monotonic_number():
    problems = validate(["002_second.sql", "001_first.sql"])
    assert any("not strictly increasing" in problem for problem in problems)


def test_rejects_bad_name():
    problems = validate(["schema.sql"])
    assert problems and "NNN_snake_case.sql" in problems[0]
