"""Native DSH integration scenarios for wait."""

import json

import pytest

from environment import wait

pytestmark = pytest.mark.__getattr__("native-dsh")


def native_wait_remote_question_over_encrypted_chain(outcome, scenario, device, session):
    """Native question input disappears after an actual answer or native expiry."""
    native_id = scenario.only_native_session()
    expires = outcome == "expire"
    scenario.model.plan("text" if expires else "question-held", hold=True)
    try:
        device.send_confirmed(session, "synthetic waiting question", delivery="start-if-idle")
        assert scenario.model.started.wait(timeout=15)
        marker = scenario.directory / "source" / "wait-probe"
        if expires:
            marker.with_suffix(".expiring-question").touch(exist_ok=False)
            assert scenario.request("session.state", session_id=native_id)["state"]["running"]

        def questions():
            return scenario.request("question.list", session_id=native_id)["items"]

        wait(questions, timeout=15)
        question, = questions()
        result = device.call("session", "wait", session, "--timeout", "3")
        assert result["reason"] == "input_required"
        assert "question" in result["state"]["pending_input"]
        assert result["state"]["running"]
        if outcome == "settle":
            result = scenario.request(
                "question.answer", question_id=question["question_id"], guard=question["guard"],
                answer={"answers": [{"id": question["questions"][0]["id"], "selected": ["Yes"]}]},
            )
            assert result["outcome"] == "confirmed"
        if expires:
            result_file = marker.with_suffix(".question-expiry")
            wait(result_file.is_file, timeout=12)
            assert json.loads(result_file.read_text()) is True
        else:
            wait(lambda: scenario.model.calls >= 2, timeout=18)
        assert all(item["state"] != "open" for item in questions())
        result = device.call("session", "wait", session, "--timeout", "2")
        assert result["reason"] == "timeout" and result["state"]["pending_input"] == []
    finally:
        scenario.model.release.set()


def test_native_wait_remote_question_settled(rust_scenario, rust_paired_device, rust_session_id):
    """An answered native Remote question disappears from the encrypted wait state."""
    native_wait_remote_question_over_encrypted_chain(
        "settle", rust_scenario, rust_paired_device, rust_session_id,
    )

