"""Public integration fixtures; cases never start Docker."""

import os
import socket
import threading
import uuid
from contextlib import ExitStack
from pathlib import Path

import pytest
from access_environment import AccessEnvironment
from environment import (
    ACCESS_WS_URL,
    INTERNAL_TOKEN,
    Process,
    device_keyring,
    wait,
)
from sharding import parse_shard, partition

pytest_plugins = ("integration_report",)


def pytest_addoption(parser):
    parser.addoption("--partial-scope", action="store_true")
    parser.addoption("--only", help="Select a pytest case by substring")
    parser.addoption(
        "--shard",
        metavar="INDEX/COUNT",
        help="run only the 0-based deterministic hash shard INDEX of COUNT",
    )


def pytest_collection_modifyitems(config, items):
    from integration_report import validate_descriptions

    try:
        validate_descriptions(items)
    except ValueError as error:
        raise pytest.UsageError(str(error)) from error
    only = config.getoption("--only")
    if only is not None and not only.strip():
        raise pytest.UsageError("--only requires nonempty text")
    shard = config.getoption("--shard")
    if shard is not None:
        try:
            index, count = parse_shard(shard)
        except ValueError as error:
            raise pytest.UsageError(str(error)) from error
    selected = []
    deselected = []
    for item in items:
        (
            selected
            if not only or only in item.nodeid
            else deselected
        ).append(item)
    if len({item.nodeid for item in items}) != len(items):
        raise pytest.UsageError("Duplicate integration case identity")
    sharded = bool(shard is not None)
    if not selected:
        raise pytest.UsageError("No integration cases match the selection")
    if sharded:
        # Sharding applies after path/--only selection and distributes the remaining
        # selection; an empty shard is a legitimate result when COUNT exceeds
        # the number of selected cases.
        selected = partition(selected, index, count)
        selected_ids = {item.nodeid for item in selected}
        deselected = [item for item in items if item.nodeid not in selected_ids]
    config.hook.pytest_deselected(items=deselected)
    items[:] = selected


@pytest.fixture(scope="session", autouse=True)
def container_only():
    if os.environ.get("WHALEREIN_INTEGRATION_CONTAINER") != "1":
        pytest.fail(
            "Run integration cases with ./repo test integration", pytrace=False
        )


@pytest.fixture
def tmp_path(tmp_path_factory):
    # The disposable container owns cleanup. Avoid pytest's outcome-dependent
    # tmp_path finalizer, which can fail if setup is interrupted before a report.
    return tmp_path_factory.mktemp("case")


@pytest.fixture
def transport():
    """The WebSocket endpoint the case's Access fixture serves."""
    return ACCESS_WS_URL


@pytest.fixture(autouse=True)
def device_keyring_scope(tmp_path_factory):
    """Give Device instances a lazy, case-owned Linux Secret Service."""
    from client_environment import isolated_keyring

    with ExitStack() as resources:
        lock = threading.Lock()
        environment = None

        def keyring():
            nonlocal environment
            with lock:
                if environment is None:
                    directory = tmp_path_factory.mktemp("device-keyring")
                    environment = resources.enter_context(isolated_keyring(directory))
                return environment

        token = device_keyring.set(keyring)
        try:
            yield
        finally:
            device_keyring.reset(token)


@pytest.fixture
def access_scenario(tmp_path):
    """Own an Access configuration without starting a Host or source."""
    value = AccessEnvironment(tmp_path, "case_" + uuid.uuid4().hex)
    try:
        yield value
    finally:
        value.close()


@pytest.fixture
def native_app_server(tmp_path):
    from native_app_server import app_server

    with app_server(tmp_path) as running:
        yield running[:4]


@pytest.fixture
def rust_scenario(tmp_path, request):
    """Start the current Host and DSH stack for a migrated case."""
    from native_app_server import app_server
    from rust_environment import RustScenario

    fork_probe = request.node.get_closest_marker("source_fork_probe") is not None
    fork_privacy = fork_probe and request.node.get_closest_marker("privacy_debug_logging") is not None
    approval_marker = request.node.get_closest_marker("source_approval_probe")
    approval_probe = dict(approval_marker.kwargs) if approval_marker else {} if fork_privacy else None
    model_marker = request.node.get_closest_marker("source_model_probe")
    queue_disabled = request.node.get_closest_marker("source_queue_disabled") is not None
    launcher = next(
        (kind for kind in ("wrapper", "external") if request.node.get_closest_marker(f"{kind}_launcher") is not None),
        None,
    )
    with ExitStack() as cleanup:
        start_source, _, source_request, model, runtime = cleanup.enter_context(
            app_server(
                tmp_path / "source",
                observe_source=queue_disabled or any(
                    request.node.get_closest_marker(marker) is not None
                    for marker in (
                        "source_create_counter", "source_history_gate", "source_queue_probe", "source_prompt_receipt",
                        "source_operation_counter",
                    )
                ),
                fork_probe=fork_probe,
                approval_probe=approval_probe,
                model_probe=model_marker.args[0] if model_marker else None,
                wait_probe=request.node.get_closest_marker("source_wait_probe") is not None,
                question_probe=request.node.get_closest_marker("source_question_probe") is not None,
                timed_questions=request.node.get_closest_marker("timed_questions") is not None,
                queue_disabled=queue_disabled,
                queue_context=request.node.get_closest_marker("source_queue_context") is not None,
                creation_probe=request.node.get_closest_marker("source_creation_probe") is not None,
                transcript_probe=request.node.get_closest_marker("source_transcript_probe") is not None,
                reasoning=request.node.get_closest_marker("native_reasoning") is not None,
                compactable=request.node.get_closest_marker("native_compaction") is not None,
                launcher=launcher,
                provenance=request.node.get_closest_marker("source_provenance") is not None,
            )
        )
        value = RustScenario(tmp_path, start_source, runtime, source_request, model)
        if "host_ws_relay" in request.fixturenames:
            relay = request.getfixturevalue("host_ws_relay")
            value.set_public_ws_url(f"ws://127.0.0.1:{relay.port}/v1/ws")
        if policy := request.node.get_closest_marker("attachment_policy"):
            value.attachment_policy = dict(policy.kwargs)
        if relay := request.node.get_closest_marker("relay_directory"):
            value.configure_relay_directory(**relay.kwargs)
        if request.node.get_closest_marker("host_metrics") is not None:
            value.metrics_address = "127.0.0.1:19464"
        if fork_privacy:
            value.metrics_address = "127.0.0.1:19464"
        if fork_privacy or request.node.get_closest_marker("privacy_access_info_logging") is not None:
            config = value.config.read_text()
            value.config.write_text(config.replace("log:\n  level: error", "log:\n  level: info", 1))
        tls = request.node.get_closest_marker("tls")
        if tls is not None:
            from tls_environment import certificate

            kind = tls.args[0] if tls.args else "server"
            material = certificate(kind)
            value.configure_tls(material["cert"], material["key"])
            value.ws_ca = material["ca"]
        cleanup.callback(value.close)
        value.start_source()
        value.start_access_process()
        value.wait_access_ready()
        value.start_plugin()
        yield value


@pytest.fixture
def rust_paired_device(rust_scenario, request):
    if request.node.get_closest_marker("capture_delivery_replay") is None:
        yield rust_scenario.pair()
        return

    from native_delivery_receipt_helpers import DeliveryReplay

    replay = DeliveryReplay(rust_scenario.host)
    rust_scenario.delivery_replay = replay
    try:
        invitation = replay.proxy.route(rust_scenario.create_invitation()["pairingUri"])
        yield rust_scenario.pair(invitation=invitation)
    finally:
        replay.proxy.close()


@pytest.fixture
def rust_session_id(rust_scenario, rust_paired_device):
    receipt = rust_paired_device.call(
        "session", "create", "--host", rust_scenario.host
    )["lifecycle_receipt"]
    assert receipt["disposition"] == "READY"
    return receipt["session_id"]
