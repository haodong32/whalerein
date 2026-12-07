"""APPR-07: approval routing across several authorized Hosts."""

from contextlib import closing

import pytest

from environment import wait
from native_app_server import app_server
from rust_environment import RustScenario

pytestmark = [pytest.mark.chain, pytest.mark.source_approval_probe]


def _resolve_args(approval):
    return (
        approval["approval_id"], "--digest", approval["digest"],
        "--version", str(approval["version"]),
    )


@pytest.mark.description(
    "With two authorized Hosts an approval decision uses the selected default Host or an explicit override and cannot cross Host scope."
)
def test_multihost_approval_uses_default_and_honours_explicit_host(
    rust_scenario, rust_paired_device, rust_session_id
):
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    directory = scenario.directory / "second-host"
    # Both relay Hosts use one Access instance and broker. Give the second
    # one its own DSH store, Host state, and key so a card cannot cross scope.
    with app_server(directory / "source") as (start, _, request, model, runtime):
        with closing(RustScenario(directory, start, runtime, request, model)) as other:
            other.env["WHALEREIN_HOST_PROVISIONING_TOKEN"] = scenario.env[
                "WHALEREIN_HOST_PROVISIONING_TOKEN"
            ]
            other.start_source()
            other.start_plugin()
            other.pair_device(device, other.create_invitation()["pairingUri"])
            assert device.call("status")["default_host"] == other.host
            assert device.sessions(other.host) == []

            scenario.model.plan("tool")
            device.invoke(
                "session", "send", session, "--host", scenario.host, "--detach",
                "--delivery", "start-if-idle", "--", "synthetic approval turn",
            )

            def approving_host_cards():
                return device.call(
                    "session", "approval", "list", session, "--host", scenario.host
                )["approvals"]

            wait(approving_host_cards, timeout=20, process=scenario.plugin)
            card, = approving_host_cards()
            for host in ([], ["--host", other.host]):
                code, envelopes = device.invoke(
                    "session", "approval", "approve", *_resolve_args(card), *host, success=False,
                )
                assert code == 8 and envelopes[-1]["error"]["code"] == "approval_unavailable"
                assert scenario.approval_facts() == []
                assert approving_host_cards() == [card]
            assert device.call("session", "approval", "list", "--host", other.host)["approvals"] == []

            resolved = device.call(
                "session", "approval", "approve", *_resolve_args(card), "--host", scenario.host
            )
            assert resolved["status"] in {"host_accepted", "succeeded"}
            scenario.wait_for_idle(native_id)
            assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]
