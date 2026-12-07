"""QMQ-08: same-named sessions on two Hosts never leak another Host's state."""

import pytest

from native_creation_helpers import second_native_host, shared_session_alias

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_question_probe
def test_same_named_sessions_use_scoped_model_queue_and_question_reads(rust_scenario, rust_paired_device):
    """Explicit reads stay with their selected Host and implicit reads use the default."""
    scenario, device = rust_scenario, rust_paired_device
    native = "qmq-shared-session"
    with second_native_host(scenario, "qmq-second-native") as other:
        other.pair_device(device, other.create_invitation()["pairingUri"])
        shared = shared_session_alias(scenario, other, device, native)
        assert device.call("status")["default_host"] == other.host

        catalog = scenario.request("model.list")["groups"]
        group = next(group for group in catalog if len(group["models"]) >= 2)
        selections = [model["id"] for model in group["models"][:2]]
        for host, model in zip((scenario, other), selections, strict=True):
            applied = host.request("model.select", session_id=native, provider=group["id"], model=model)
            assert applied["selected"]["model"] == model
            selected = device.call("session", "model", "get", shared, "--host", host.host)
            assert selected["next"]["model"] == model
        assert device.call("session", "model", "get", shared)["next"]["model"] == selections[1]

        try:
            prompts = [{"id": "q1", "question": "Fixture", "options": [{"label": "Yes"}]}]
            scenario.start_question(device, shared, prompts, host=scenario.host)
            other.model.plan(hold=True)
            device.send_confirmed(shared, "synthetic second Host run", delivery="start-if-idle", host=other.host)
            assert other.model.started.wait(timeout=15)
            queued = device.send_confirmed(shared, "synthetic second Host inbox", delivery="enqueue-after-run", host=other.host)
            first_queue = device.call("session", "queue", "list", shared, "--host", scenario.host)
            second_queue = device.call("session", "queue", "list", shared, "--host", other.host)
            assert first_queue["session_id"] == second_queue["session_id"] == shared
            assert first_queue["items"] == []
            assert [item["delivery_id"] for item in second_queue["items"]] == [queued["delivery_id"]]
            pending, = device.call("session", "question", "list", shared, "--host", scenario.host)["batches"]
            assert pending["answerable"] and pending["questions"][0]["id"] == "q1"
            assert device.call("session", "question", "list", shared, "--host", other.host)["batches"] == []
        finally:
            scenario.model.release.set()
            other.model.release.set()
