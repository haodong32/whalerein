"""Check that an unconfirmed native admission cannot cause a second prompt."""

import sqlite3
from contextlib import closing
from uuid import uuid4

from native_queue_helpers import native_user_messages


def assert_unconfirmed_delivery_recovery(scenario, device, session, kind, *, delivery):
    native = scenario.only_native_session()
    assert not native_user_messages(scenario, native)
    counters = scenario.directory / "source" / "source-counters"
    counters.with_name("source-counters.unconfirmed-prompt").write_text(kind, encoding="utf-8")
    scenario.model.plan()
    request = uuid4().hex
    prompt = "synthetic delivery"
    options = ("--delivery", delivery) if delivery else ()
    code, envelopes = device.invoke(
        "session", "send", session, "--detach", *options, "--operation-id", request, "--", prompt, success=False,
    )
    code, outcome = device.settle_detached_delivery(code, envelopes[-1], session, prompt, delivery)
    assert code == 7 and outcome["error"]["code"] == "unknown"
    scenario.wait_for_assistant(native)
    scenario.wait_for_idle(native)
    submitted, = native_user_messages(scenario, native)
    command = submitted["source"]["rpcId"]

    def journal_state():
        with closing(sqlite3.connect(scenario.hub_database.as_uri() + "?mode=ro", uri=True)) as db:
            return db.execute("SELECT state FROM journal WHERE operation_id = ?", (command,)).fetchall()

    def assert_one_native_submission():
        assert [item["source"]["rpcId"] for item in native_user_messages(scenario, native)] == [command]
        facts = counters.read_text(encoding="utf-8").splitlines()
        assert facts.count("prompt") == facts.count("prompt-admitted") == scenario.model.calls == 1

    assert journal_state() == [("unknown",)]
    assert_one_native_submission()
    scenario.restart_source()
    assert journal_state() == [("unknown",)]
    status, replay = scenario.replay_command(device)
    assert status in (200, 202) and replay["commandId"] == command
    code, envelopes = device.invoke("operation", "recover", request, success=False)
    assert code == 7 and envelopes[-1]["error"]["code"] == "unknown"
    assert journal_state() == [("unknown",)]
    assert_one_native_submission()
