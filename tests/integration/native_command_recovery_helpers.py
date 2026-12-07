"""Faults at the Rust Host result boundary, after a real adapter call."""

import sqlite3
from contextlib import closing, contextmanager

from environment import wait


@contextmanager
def fault_command_result(scenario, fault, kind):
    """Apply one fault to a terminal result and retain the admitted intent."""
    if fault == "notification":
        scenario.delivery_replay.before_next_command(
            lambda command: scenario.owner("drop_command_reply", command_id=command),
        )
        yield
        wait(lambda: scenario.owner("dropped_command_replies") == 1, timeout=15, process=scenario.plugin)
        return

    with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=rw", uri=True)) as db:
        literal, = db.execute("SELECT quote(?)", (kind,)).fetchone()
        db.execute(f"""
            CREATE TRIGGER fixture_command_commit_fault BEFORE UPDATE OF state ON journal
            WHEN NEW.kind = {literal} AND NEW.state = 'confirmed'
            BEGIN SELECT RAISE(ABORT, 'fixture command journal failure'); END
        """)
        try:
            yield
        finally:
            db.execute("DROP TRIGGER fixture_command_commit_fault")


def forget_command_receipt(device, request):
    """Leave the original intent so the CLI asks the Host for a terminal result."""
    with closing(sqlite3.connect(device.data_dir / "cache.sqlite3")) as db, db:
        assert db.execute("UPDATE commands SET status='unknown' WHERE request_id=?", (request,)).rowcount == 1


def source_operation_count(scenario, event):
    counters = scenario.directory / "source" / "source-counters"
    return counters.read_text(encoding="utf-8").splitlines().count(event)
