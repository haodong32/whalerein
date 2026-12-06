"""Native DSH integration scenarios for lifecycle."""

import hashlib
import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from subprocess import CalledProcessError

import pytest

from environment import http, wait
from hub_settings_browser import hub_settings_browser
from native_browser import native_web_url, run_browser
from native_creation_helpers import arm_creation_fault, native_workspace
from native_history_helpers import public_cut_facts, public_history_page

from _native_dsh_support import events, text_fields

pytestmark = pytest.mark.__getattr__("native-dsh")


@pytest.mark.source_creation_probe
def test_native_nested_attachment_error_never_confirms_wrong_identity(rust_scenario):
    """An attachment failure naming a different session cannot confirm an identity."""
    scenario = rust_scenario
    placement = native_workspace(scenario)
    facts = arm_creation_fault(scenario, "nested-attachment")
    with pytest.raises(CalledProcessError) as failure:
        scenario.request(
            "session.create", preferred_session_id="fixture-actual-session",
            workspace_id=placement["workspaceId"], preset=placement["presetId"],
        )
    assert "probe failed: -32012 " in failure.value.stderr
    assert json.loads(facts.read_text(encoding="utf-8")) == {"persisted": True}
    assert scenario.model.calls == 0


def test_native_pair_send_revoke(rust_scenario, rust_paired_device, rust_session_id):
    """When an isolated actual DSH Session receives a CLI prompt, it settles one native reply and revocation denies the old transport credential."""
    scenario, paired_device = rust_scenario, rust_paired_device
    assert any(
        item["session_id"] == rust_session_id for item in paired_device.sessions(scenario.host)
    )
    native_id = scenario.only_native_session()
    scenario.model.plan()
    paired_device.send_confirmed(
        rust_session_id, "native integration fixture", delivery="start-if-idle"
    )
    assert len(scenario.wait_for_assistant(native_id)) == 1
    assert scenario.model.calls == 1
    with scenario.fixture_bearer(paired_device) as bearer:
        paired_device.revoke()
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)


@pytest.mark.relay_directory
def test_native_stream_prefix_and_fixed_cut(rust_scenario, rust_paired_device, rust_session_id):
    """An intact streamed prefix matches the full committed message and the frozen cut excludes later work."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native = scenario.only_native_session()
    scenario.model.plan("large", hold=True)
    watcher = device.start_watch("session", "watch", session, "--host", scenario.host, "--timeout", "45")
    ready = scenario.directory / "source-watch-ready"
    with ThreadPoolExecutor(max_workers=1) as executor:
        try:
            watcher.wait_for_baseline(session, host=scenario.host)
            source_watch = executor.submit(
                scenario.request, "fixture.watch-assistant-facts", session_id=native, ready=str(ready),
            )
            wait(ready.is_file, timeout=8)
            device.send_confirmed(session, "synthetic large transcript", delivery="start-if-idle")
            assert scenario.model.started.wait(timeout=15)

            def preview(value):
                return value.get("data", {}).get("event", {}).get("type") == "preview"

            watcher.wait(preview, timeout=15)
            scenario.model.release.set()

            def assistant(value):
                event = value.get("data", {}).get("event", {})
                return event.get("type") == "message" and event.get("role") == "ASSISTANT"

            watcher.wait(assistant, timeout=25)
        finally:
            scenario.model.release.set()
            watcher.close()
        source_facts = source_watch.result(timeout=10)

    observed = events(watcher.values)
    final = [item for item in observed if item.get("type") == "message" and item.get("role") == "ASSISTANT"]
    assert len({item["message_id"] for item in final}) == 1
    body = max(text_fields(final), key=len)
    scenario.wait_for_idle(native)
    history = scenario.request("session.history", session_id=native)["events"]
    native_message, = [event for event in history if event["type"] == "assistant/message"]
    native_body = max(text_fields(native_message["data"]["message"]["content"]), key=len)
    assert len(native_body) == 80015
    assert hashlib.sha256(native_body.encode()).hexdigest() == "a2f5e1b62155cd7b3d1a2736527c8ac8273767af6a0985291a605681868e163c"
    assert source_facts["bytes"] == len(native_body)
    assert source_facts["sha256"] == hashlib.sha256(native_body.encode()).hexdigest()
    assert all(block["block_id"] != "truncated" for item in final for block in item["blocks"])
    assert len(body) == len(native_body)
    assert hashlib.sha256(body.encode()).digest() == hashlib.sha256(native_body.encode()).digest()

    prefixes = {}
    intact = False
    for item in observed[:observed.index(final[0])]:
        if item.get("type") != "preview":
            continue
        key = (item["live_epoch"], item["attempt_id"], item["block_id"])
        accumulated = item["text"] if item["replace"] else prefixes.get(key, "") + item["text"]
        prefixes[key] = accumulated
        if not item["incomplete"]:
            intact = True
            matches = body.startswith(accumulated)
            assert matches, "Native preview prefix diverged"
    assert intact and 0 < max(map(len, prefixes.values())) <= len(body)

    before = {item["message_id"] for item in device.history(session)["messages"]}
    assert {item["message_id"] for item in final} <= before
    first = public_history_page(device, session, messages=1)
    assert first["continuation"] and not first["complete"]
    scenario.model.plan()
    device.send_confirmed(session, "synthetic later turn", delivery="start-if-idle")
    scenario.wait_for_assistant(native, count=2)
    scenario.wait_for_idle(native)
    frozen, _ = public_cut_facts(device, session, first, messages=1)
    assert frozen == before
    moving = public_history_page(device, session, messages=1)
    current, _ = public_cut_facts(device, session, moving, messages=1)
    assert before < current


def test_native_cold_restart(rust_scenario, rust_paired_device, rust_session_id):
    """When the actual DSH process restarts after an idle turn, cold history preserves cursor/message identity and query recovery starts no new model request."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    scenario.model.plan()
    paired_device.send_confirmed(session, "native restart fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native_id)
    paired_device.observe_history(session)
    before = paired_device.cached_history_state(scenario.host, session)
    calls = scenario.model.calls
    scenario.restart_source()
    assert scenario.only_native_session() == native_id
    paired_device.observe_history(session)
    assert paired_device.cached_history_state(scenario.host, session) == before
    assert scenario.model.calls == calls
    scenario.model.plan()
    paired_device.send_confirmed(session, "native post-restart continuation fixture", delivery="start-if-idle")
    scenario.wait_for_assistant(native_id, count=2)
    paired_device.observe_history(session)
    after = paired_device.cached_history_state(scenario.host, session)
    assert after[0] != before[0] and after[1][: len(before[1])] == before[1]
    assert len(after[1]) == len(set(after[1])) > len(before[1])
    scenario.access.close()
    scenario.start_access()
    assert any(
        item["session_id"] == session for item in paired_device.sessions(scenario.host)
    )


@pytest.mark.source_approval_probe
@pytest.mark.parametrize(
    "decision,expected,effects",
    [
        pytest.param(
            "approve",
            "allowed-once",
            1,
            marks=pytest.mark.description(
                "When remote claim approves an actual native permission question, one decision grants exactly one fixture effect and a repeated approval cannot execute it again."
            ),
        ),
        pytest.param(
            "reject",
            "rejected",
            0,
            marks=pytest.mark.description(
                "When remote claim rejects an actual native permission question, one rejection settles the turn without executing the fixture effect."
            ),
        ),
    ],
)
def test_native_approval(
    rust_scenario, rust_paired_device, rust_session_id, decision, expected, effects
):
    """Native decision and exact fixture effect count agree."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    assert approval["session_id"] == session
    device.resolve(decision, approval)
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": expected, "effect": bool(effects)}]
    assert device.approvals(session) == []
    code, values = device.invoke(
        "session", "approval", "approve", approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]), success=False,
    )
    assert code == 8 and values[-1]["error"]["code"] == "approval_already_resolved"
    assert scenario.approval_facts() == [{"decision": expected, "effect": bool(effects)}]


@pytest.mark.source_approval_probe
def test_native_approval_refuses_a_stale_guard(rust_scenario, rust_paired_device, rust_session_id):
    """A wrong digest or version authorizes nothing, and the same approval still resolves with its exact guard."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    for digest, version, error in (
        ("00" * 32, approval["version"], "payload_digest_mismatch"),
        (approval["digest"], approval["version"] + 1, "approval_version_mismatch"),
    ):
        code, values = device.invoke(
            "session", "approval", "approve", approval["approval_id"],
            "--digest", digest, "--version", str(version), success=False,
        )
        assert code == 8 and values[-1]["error"]["code"] == error
        assert values[-1].get("data") is None
        assert scenario.approval_facts() == []
        assert device.approvals(session) == [approval]
    device.resolve("approve", approval)
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]


@pytest.mark.short_approvals
@pytest.mark.source_approval_probe(ttl_ms=8_000)
def test_native_approval_refuses_an_expired_guard(rust_scenario, rust_paired_device, rust_session_id):
    """An approval past its lifetime authorizes nothing even with its exact digest and version."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    wait(lambda: bool(scenario.approval_facts()), timeout=20, process=scenario.source_process)
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]
    assert device.approvals(session) == []
    code, values = device.invoke(
        "session", "approval", "approve", approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]), success=False,
    )
    assert code == 8 and values[-1]["error"]["code"] == "approval_expired"
    assert values[-1].get("data") is None
    scenario.wait_for_idle(native_id)
    assert scenario.approval_facts() == [{"decision": "unavailable", "effect": False}]


@pytest.mark.source_approval_probe
def test_native_interrupt_cancels_approval(rust_scenario, rust_paired_device, rust_session_id):
    """When interruption cancels an actual native approval, a late remote approval is rejected and the protected fixture effect never executes."""
    scenario, device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    approval = scenario.start_approval(device, session)
    device.interrupt(session)
    scenario.wait_for_idle(native_id)
    wait(lambda: bool(scenario.approval_facts()), timeout=10, process=scenario.source_process)
    code, _ = device.invoke(
        "session", "approval", "approve", approval["approval_id"],
        "--digest", approval["digest"], "--version", str(approval["version"]), success=False,
    )
    assert code != 0
    assert device.approvals(session) == []
    assert scenario.approval_facts() == [{"decision": "cancelled", "effect": False}]


def test_native_browser_settings_persist(rust_scenario, rust_paired_device, rust_session_id, hub_settings_browser):
    """Saved settings survive reopening the Hub view and a DSH restart preserves the grant."""
    scenario, device = rust_scenario, rust_paired_device
    device_id = device.identity["device_id"]
    grant = scenario.active_grant(device_id)
    assert grant
    hub_settings_browser("test_native_browser_settings_persist")
    scenario.restart_source()
    assert scenario.active_grant(device_id) == grant
    assert [row["session_id"] for row in device.sessions(scenario.host)] == [rust_session_id]


def test_native_browser_bad_draft_is_read_only(rust_scenario, rust_paired_device, rust_session_id, hub_settings_browser):
    """Rejected Hub configuration leaves existing settings and DSH delivery working."""
    scenario, device = rust_scenario, rust_paired_device
    grant = scenario.active_grant(device.identity["device_id"])
    assert grant
    hub_settings_browser("test_native_browser_bad_draft_is_read_only")
    native = scenario.only_native_session()
    accepted = device.send_confirmed(rust_session_id, "synthetic delivery after rejected settings", delivery="start-if-idle")
    assert accepted["status"] == "succeeded"
    scenario.wait_for_assistant(native)
    assert scenario.active_grant(device.identity["device_id"]) == grant


def test_native_browser_invitation_and_revoke(rust_scenario, rust_paired_device):
    """Owner-only invitations and revocation stay outside the native DSH browser."""
    scenario, device = rust_scenario, rust_paired_device
    source = scenario.source_process
    run_browser(native_web_url(source, source.web_port), "app-server-owner-boundary")
    assert scenario.host in {row["host_id"] for row in device.hosts()}
    assert scenario.active_grant(device.identity["device_id"])
    with scenario.fixture_bearer(device) as bearer:
        scenario.revoke_from_host(device)
        wait(lambda: scenario.sql(
            f"SELECT revoked_at IS NOT NULL FROM grants WHERE host_id='{scenario.host}' "
            f"AND device_id='{device.identity['device_id']}'"
        ) == "1", timeout=20, process=scenario.access)
        with pytest.raises(RuntimeError, match=r"HTTP (401|403)"):
            http("/v1/hosts", token=bearer)


@pytest.mark.source_creation_probe
@pytest.mark.source_approval_probe
def test_native_browser_claim_ownership(rust_scenario, rust_paired_device):
    """A remote decision settles the same request visible to the DSH browser exactly once."""
    scenario, device = rust_scenario, rust_paired_device
    native_workspace(scenario)
    source = scenario.source_process
    url = native_web_url(source, source.web_port)
    files = {name + "File": str(scenario.directory / (name + ".signal")) for name in ("ready", "pending", "prompt", "checked", "done")}

    def stage(name, browser):
        marker = Path(files[name + "File"])
        wait(lambda: marker.is_file() or browser.done(), timeout=30)
        if browser.done():
            browser.result()
        assert marker.is_file()
        return marker

    with ThreadPoolExecutor(max_workers=1) as executor:
        browser = executor.submit(run_browser, url, "claim-owner", **files)
        try:
            native = json.loads(stage("ready", browser).read_text())["sessionId"]
            row, = device.sessions(scenario.host)
            session = row["session_id"]
            card = scenario.start_approval(device, session)
            Path(files["pendingFile"]).touch(mode=0o600)
            stage("prompt", browser)
            stage("checked", browser)
            assert device.resolve("approve", card)["status"] in {"host_accepted", "succeeded"}
            scenario.wait_for_idle(native)
            assert device.approvals(session) == []
            assert scenario.approval_facts() == [{"decision": "allowed-once", "effect": True}]
        finally:
            Path(files["doneFile"]).touch(mode=0o600)
        browser.result(timeout=30)


def test_native_interrupt_stream(rust_scenario, rust_paired_device, rust_session_id):
    """When the actual native model stream is interrupted before its held completion, the turn stops and read-only recovery starts no replacement model call."""
    scenario, paired_device, session = rust_scenario, rust_paired_device, rust_session_id
    native_id = scenario.only_native_session()
    scenario.model.plan(hold=True)
    paired_device.send(session, "native stream cancellation fixture", delivery="start-if-idle")
    assert scenario.model.started.wait(timeout=15)
    paired_device.interrupt(session)
    wait(
        lambda: not scenario.request("session.state", session_id=native_id)["state"]["running"],
        process=scenario.plugin,
    )
    calls = scenario.model.calls
    scenario.model.release.set()
    paired_device.observe_history(session)
    assert scenario.model.calls == calls == 1


def test_native_first_pair_after_access_restart(rust_scenario):
    """When Access restarts before the first pairing, the native host recovers framed transport capability without a previously paired client priming it."""
    scenario = rust_scenario
    scenario.access.close()
    scenario.start_access()
    invitation = scenario.owner("invite")["pairingUri"]
    device = scenario.pair(invitation=invitation)
    session = device.call("session", "create", "--host", scenario.host)["lifecycle_receipt"]["session_id"]
    assert any(item["session_id"] == session for item in device.sessions(scenario.host))
