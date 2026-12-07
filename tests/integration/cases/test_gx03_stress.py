"""Safety-bounded reproduction of the intermittent GX-03 native chain failure."""
import json
from pathlib import Path

import pytest
from test_gx_workflows import run_gx03_queue_workflow

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_gx03_native_repeated_same_fixture(rust_scenario, rust_paired_device):
    """Repeat the GX-03 native chain with stage and status-only diagnostics."""
    scenario, device = rust_scenario, rust_paired_device
    events = []
    report = Path("/reports/gx03-stress.json")
    original = device.invoke

    def persist():
        report.write_text(json.dumps({"events":events[-100:], "count":len(events)}))

    def traced(*args, **kwargs):
        expected_success = kwargs.get("success", True)
        result = original(*args, success=False)
        code, envelopes = result
        last = envelopes[-1] if envelopes else {}
        error = last.get("error", {})
        events.append({"kind":"cli", "command":args[0], "exit":code, "error_code":error.get("code"), "status":last.get("data",{}).get("status")})
        persist()
        if expected_success and code != 0:
            raise AssertionError("GX-03 fixture command returned a failure status")
        return result

    device.invoke = traced
    try:
        for iteration in range(12):
            events.append({"kind": "iteration_start", "iteration": iteration})
            persist()
            try:
                before = {item["sessionId"] for item in scenario.native_sessions()}
                created = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]
                assert created["disposition"] == "READY"
                native, = {item["sessionId"] for item in scenario.native_sessions()} - before
                run_gx03_queue_workflow(scenario, device, created["session_id"], native)
            except Exception as error:
                events.append({"kind": "failure", "iteration": iteration, "error_type": type(error).__name__})
                persist()
                raise
            events.append({"kind": "iteration_pass", "iteration": iteration})
            persist()
    finally:
        device.invoke = original
