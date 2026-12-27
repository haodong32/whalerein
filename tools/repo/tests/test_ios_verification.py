"""Verify the iOS adapter's scope, identity, and private contract handling."""

import hashlib
import importlib.util
import json
import os
import plistlib
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

from repo.process import ProcessResult
from repo.runners import ios
from repo.verification import VerificationError

ROOT = Path(__file__).resolve().parents[3]

pytestmark = pytest.mark.skipif(
    os.name == "nt", reason="iOS orchestration uses POSIX resource leases"
)

DEVICE = "4F88811C-7693-4E14-9CE5-0A92870A580B"
CASE = "WhaleReinTests/TinyTests/checkConnection()"
PLIST = {"TestConfigurations": [{"TestTargets": [{"EnvironmentVariables": {"EXISTING": "yes"}}]}]}


class Xcode:
    def __init__(
        self,
        fault,
        *,
        names=("checkConnection()",),
        device_state="Booted",
        devices=None,
    ):
        self.fault = fault
        self.names = names
        self.device_state = device_state
        self.devices = devices
        self.boot_checks = 0
        self.executed = None
        self.commands = []
        self.seen_contract = None
        self.snapshot_variables = None
        self.inventory_names = ()
        self.out = Messages()

    def require(self, tool):
        return tool

    def run(self, args, cwd, *, env=None, timeout=None, quiet=False):
        args = tuple(map(str, args))
        self.commands.append(args)
        assert quiet and timeout > 0
        if args[:3] == ("xcrun", "simctl", "list"):
            if self.devices is not None:
                return self.result({"devices": self.devices})
            return self.result(
                {
                    "devices": {
                        "com.apple.CoreSimulator.SimRuntime.iOS-27-2": [
                            {
                                "isAvailable": True,
                                "name": "iPhone 17",
                                "udid": DEVICE,
                                "state": self.device_state,
                            }
                        ]
                    }
                }
            )
        if args[:3] == ("xcrun", "simctl", "bootstatus"):
            if self.fault == "boot-fail":
                return self.result(code=1)
            return self.result()
        if args[:3] == ("xcrun", "simctl", "spawn"):
            self.boot_checks += 1
            if self.fault == "boot-retry" and self.boot_checks == 1:
                return self.result(code=1)
            if self.fault == "boot-fail":
                return self.result(code=1)
            return self.result()
        if args[:3] == ("xcrun", "simctl", "shutdown"):
            return self.result()
        if args[0] == "rsync":
            shutil.copytree(args[-2], args[-1], dirs_exist_ok=True)
            # Real rsync creates writable directories even when the frozen
            # source capture is sealed read-only; copytree preserves the seal.
            destination = Path(args[-1])
            for path in [destination, *destination.rglob("*")]:
                if not path.is_symlink():
                    path.chmod(path.stat().st_mode | 0o200)
            return self.result()
        if args[:2] == ("docker", "info"):
            return self.result(raw="aarch64")
        if args[:3] == ("docker", "image", "inspect"):
            return self.result(raw="sha256:fixture-image")
        if args[0] == "pnpm":
            return self.result()
        if args == ("bash", "apps/ios/scripts/generate-project.sh"):
            return self.result(code=int(self.fault == "generate"))
        if args == ("xcodebuild", "-version"):
            return self.result(raw="Xcode 27.3\nBuild version 27C47")
        if args == ("git", "rev-parse", "--short", "HEAD"):
            return self.result(raw="f7889515")
        if args[:2] == ("xcodebuild", "build-for-testing"):
            assert ("bash", "apps/ios/scripts/generate-project.sh") in self.commands
            if self.fault == "compile":
                return self.result(code=1)
            vendor = cwd / "apps/ios/Vendor"
            vendor.mkdir(parents=True, exist_ok=True)
            (vendor / "revision.txt").write_text(
                f"source:{env['WHALEREIN_MOBILE_SOURCE']} core:0.1.0"
            )
            products = Path(args[args.index("-derivedDataPath") + 1]) / "Build/Products"
            app = products / "WhaleRein.app"
            app.mkdir(parents=True, exist_ok=True)
            (app / "WhaleRein").write_bytes(b"test binary")
            (app / "Info.plist").write_bytes(plistlib.dumps({"CFBundleExecutable": "WhaleRein"}))
            scheme = args[args.index("-scheme") + 1]
            plan = args[args.index("-testPlan") + 1]
            (products / f"{scheme}_{plan}_device.xctestrun").write_bytes(plistlib.dumps(PLIST))
            return self.result()
        if args[0] == "cp":
            shutil.copytree(args[-2], args[-1])
            return self.result()
        if "-enumerate-tests" in args:
            inventory = {
                "values": [
                    {
                        "kind": "plan",
                        "name": "Integration",
                        "children": [
                            {
                                "kind": "target",
                                "name": "WhaleReinTests",
                                "children": [
                                    {
                                        "kind": "class",
                                        "name": "TinyTests",
                                        "children": [
                                            {"kind": "test", "name": name} for name in self.names
                                        ],
                                    }
                                ],
                            }
                        ],
                    }
                ]
            }
            Path(args[-1]).write_text(json.dumps(inventory))
            self.inventory_names = tuple(self.names)
            return self.result()
        if args[1].endswith("ios_stack.py"):
            state = Path(args[args.index("--state") + 1]).resolve()
            action = args[2]
            if action == "up":
                state.mkdir()
                binary = cwd / ".data/ios-stack/bin/whalerein-access"
                binary.parent.mkdir(parents=True)
                binary.write_bytes(b"test access")
                (state / "run.marker").write_text("instance")
                return self.result(
                    {"run_id": "instance", **dict.fromkeys(ios.STACK_FIELDS, "fixture")}
                )
            if action == "status":
                return self.result(
                    {
                        "run_id": "stale" if self.fault == "stale" else "instance",
                        "artifacts": {
                            "access": hashlib.sha256(b"test access").hexdigest(),
                        },
                    }
                )
            if action == "invitation":
                return self.result(raw="test-invitation")
            if action == "down":
                shutil.rmtree(state)
                return self.result({"cleaned": True})
        if args[:2] == ("xcodebuild", "test-without-building"):
            contract = Path(args[args.index("-xctestrun") + 1])
            if contract.name == "verification.xctestrun":
                assert contract.stat().st_mode & 0o777 == 0o600
                self.seen_contract = contract
                variables = plistlib.loads(contract.read_bytes())["TestConfigurations"][0][
                    "TestTargets"
                ][0]["EnvironmentVariables"]
                assert variables["EXISTING"] == "yes"
                if "WHALEREIN_SNAPSHOT_REPO_ROOT" in variables:
                    self.snapshot_variables = variables
                else:
                    assert variables["WHALEREIN_IOS_STACK_INVITATION_URI"] == "test-invitation"
            self.executed = [
                arg.removeprefix("-only-testing:")
                for arg in args
                if arg.startswith("-only-testing:")
            ]
            if not self.executed:
                self.executed = [
                    f"WhaleReinTests/TinyTests/{name}" for name in self.inventory_names
                ]
            if self.fault == "cancel":
                return self.result(code=130)
            Path(args[args.index("-resultBundlePath") + 1]).mkdir()
            return self.result()
        if args[:2] == ("xcrun", "xcresulttool"):
            if self.fault == "result-read":
                return self.result(code=124)
            reported_device = "wrong-device" if self.fault == "device" else DEVICE
            if self.fault != "device":
                for cmd in reversed(self.commands):
                    if "-destination" in cmd:
                        dest = cmd[cmd.index("-destination") + 1]
                        if "id=" in dest:
                            reported_device = dest.split("id=", 1)[1]
                            break
            return self.result(
                {
                    "devices": [{"deviceId": reported_device}],
                    "testNodes": []
                    if self.fault == "missing"
                    else [
                        {
                            "nodeType": "Test Case",
                            "result": "Passed",
                            "nodeIdentifierURL": f"test://com.apple.xcode/WhaleRein/{case.removesuffix('()')}",
                        }
                        for case in (
                            self.executed
                            or [f"WhaleReinTests/TinyTests/{name}" for name in self.names]
                        )
                    ],
                }
            )
        raise AssertionError("unexpected invocation")

    @staticmethod
    def result(document=None, *, code=0, raw=None):
        return ProcessResult(
            argv=(),
            cwd=".",
            returncode=code,
            stdout=raw if raw is not None else json.dumps(document),
        )


class Messages:
    def __init__(self):
        self.infos = []
        self.errors = []

    def info(self, message):
        self.infos.append(str(message))

    def error(self, message):
        self.errors.append(str(message))


@pytest.fixture
def checkout(tmp_path, monkeypatch):
    root = tmp_path / "checkout"
    root.mkdir()
    (root / "input").write_text("test only")
    for command in [
        ["init"],
        ["add", "input"],
        ["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "base"],
    ]:
        subprocess.run(["git", "-C", root, *command], check=True, capture_output=True)
    monkeypatch.setattr(sys, "platform", "darwin")
    monkeypatch.setattr(Path, "home", lambda: tmp_path / "home")
    monkeypatch.delenv("GITHUB_ACTIONS", raising=False)
    return root


@pytest.mark.parametrize(
    ("fault", "exit_code", "error"),
    [
        (None, 0, None),
        ("compile", 1, "xcode-build-failed"),
        ("generate", 1, "xcode-project-generation-failed"),
        ("unmatched", 2, "unmatched-case-filter"),
        ("stale", 1, "runtime-identity-mismatch"),
        ("device", 1, "runtime-identity-mismatch"),
        ("cancel", 130, "interrupted"),
        ("missing", 1, "incomplete-xctest-result"),
        ("result-read", 1, "xctest-result-read-failed"),
    ],
)
def test_ios_adapter_contract(checkout, tmp_path, fault, exit_code, error):
    xcode = Xcode(fault)
    output = tmp_path / "report"
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-integration",
        case_filter="unmatched" if fault == "unmatched" else "checkConnection",
        output=output,
        simulator=DEVICE,
    )
    facts = (output / "report.json").read_text()
    assert "test-invitation" not in facts
    verification = json.loads(facts)["verification"]
    assert result.exit_code == exit_code
    assert verification["error_code"] == error
    assert verification["cleanup"]["status"] == "complete"
    if fault in {"compile", "generate", "unmatched", "stale"}:
        assert xcode.seen_contract is None
        assert not any("-resultBundlePath" in args for args in xcode.commands)
    else:
        assert xcode.seen_contract is not None and not xcode.seen_contract.exists()
    if not fault:
        assert verification["collected_cases"] == [CASE]
        assert xcode.executed == [CASE]
        assert verification["identities"]["xctest-simulator"]["actual"] == [DEVICE]


def test_ios_ui_shards_execute_disjoint_inventory_subsets(checkout, tmp_path):
    names = ("testD()", "testC()", "testE()", "testA()", "testB()")
    observed = []
    inventories = []
    for index in range(1, 3):
        xcode = Xcode(None, names=names)
        result = ios.run_ios(
            xcode,
            checkout,
            "ios-ui",
            output=tmp_path / f"shard-{index}",
            simulator=DEVICE,
            shard=(index, 2),
        )
        assert result.exit_code == 0
        report = json.loads((result.report_directory / "report.json").read_text())
        assert report["configuration"]["shard"] == [index, 2]
        assert xcode.executed == report["verification"]["collected_cases"]
        observed.extend(xcode.executed)
        inventories.append(report["verification"]["artifacts"]["xctest-inventory"])

    assert inventories[0] == inventories[1]
    assert inventories[0]["count"] == len(names)
    assert sorted(observed) == [f"WhaleReinTests/TinyTests/{name}" for name in sorted(names)]


def test_recovery_never_unlinks_a_contract_outside_the_run(tmp_path):
    remove_contract = ios.recovery_callbacks(None, tmp_path)["xctest-contract"]
    foreign = tmp_path / "verification.xctestrun"
    foreign.touch()
    with pytest.raises(VerificationError, match="invalid-xctest-contract-owner"):
        remove_contract("xctest-contract", {"path": str(foreign)}, 0)
    assert foreign.exists()
    products = tmp_path / "products"
    products.mkdir()
    owned = products / foreign.name
    owned.touch()
    remove_contract("xctest-contract", {"path": "products/" + owned.name}, 0)
    assert not owned.exists()


def test_ios_listing_collects_before_starting_fixture(checkout, tmp_path):
    xcode = Xcode(None)
    output = tmp_path / "list"
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-integration",
        output=output,
        simulator=DEVICE,
        list_only=True,
    )
    report = json.loads((output / "report.json").read_text())
    assert result.exit_code == 0
    assert report["scopes"][0]["tests"] == [{"id": CASE, "status": "todo"}]
    assert not any("-resultBundlePath" in args or "up" in args for args in xcode.commands)


def test_ios_unit_uses_unit_scheme_and_boots_shutdown_simulator_after_compile(checkout, tmp_path):
    xcode = Xcode(None, device_state="Shutdown")
    output = tmp_path / "unit"
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-unit",
        output=output,
        simulator=DEVICE,
    )
    assert result.exit_code == 0
    build_idx = next(
        i for i, cmd in enumerate(xcode.commands) if cmd[:2] == ("xcodebuild", "build-for-testing")
    )
    boot_idx = next(
        i for i, cmd in enumerate(xcode.commands) if cmd[:3] == ("xcrun", "simctl", "bootstatus")
    )
    assert boot_idx > build_idx
    build_cmd = xcode.commands[build_idx]
    assert build_cmd[build_cmd.index("-scheme") + 1] == "WhaleReinTests"
    assert "-clonedSourcePackagesDirPath" in build_cmd


def test_ios_simulator_boot_retries_and_reports_failure(checkout, tmp_path):
    retry_xcode = Xcode("boot-retry", device_state="Shutdown")
    ok = ios.run_ios(
        retry_xcode,
        checkout,
        "ios-unit",
        output=tmp_path / "retry",
        simulator=DEVICE,
    )
    assert ok.exit_code == 0
    assert any(cmd[:3] == ("xcrun", "simctl", "shutdown") for cmd in retry_xcode.commands)

    fail_xcode = Xcode("boot-fail", device_state="Shutdown")
    bad = ios.run_ios(
        fail_xcode,
        checkout,
        "ios-unit",
        output=tmp_path / "fail",
        simulator=DEVICE,
    )
    assert bad.exit_code == 1
    verification = json.loads((tmp_path / "fail" / "report.json").read_text())["verification"]
    assert verification["error_code"] == "simulator-boot-failed"


PNG = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
    "0000000a49444154789c6360000002000154a24f5f0000000049454e44ae426082"
)
SNAPSHOT_ID = "ios/01-root/component/connection-status/online__iphone_light"
SNAPSHOT_REFERENCE = (
    "apps/ios/WhaleReinSnapshotTests/__Snapshots__/01-root/component/"
    "connection-status/online__iphone_light.png"
)
SNAPSHOT_RESULT = {
    "id": SNAPSHOT_ID,
    "platform": "ios",
    "bucket": "01-root",
    "kind": "component",
    "component": "connection-status",
    "state": "online",
    "variant": "iphone_light",
    "status": "matched",
    "reference": SNAPSHOT_REFERENCE,
    "actual": (
        ".local-docs/snapshots/latest/01-root/component/connection-status/online__iphone_light.png"
    ),
    "diff": None,
    "test": "ConnectionStatusSnapshots/test_online",
    "recordedAt": "2026-12-20T10:00:00Z",
}


def _snapshot_artifacts(root):
    artifacts = root / ".local-docs/snapshots"
    actual = artifacts / "latest/01-root/component/connection-status/online__iphone_light.png"
    actual.parent.mkdir(parents=True)
    actual.write_bytes(PNG)
    reference = root / SNAPSHOT_REFERENCE
    reference.parent.mkdir(parents=True)
    reference.write_bytes(PNG)
    (artifacts / "results.jsonl").write_text(json.dumps(SNAPSHOT_RESULT) + "\n")
    (artifacts / "run.json").write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "platform": "ios",
                "mode": "verify",
                "runConfiguration": {"displayScale": 2.0},
            }
        )
    )
    return artifacts


def test_ios_snapshot_plan_uses_its_own_scheme_and_injects_the_environment(checkout, tmp_path):
    artifacts = _snapshot_artifacts(checkout)
    xcode = Xcode(None)
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-snapshot",
        output=tmp_path / "snapshot-run",
        simulator=DEVICE,
    )
    assert result.exit_code == 0
    build = next(args for args in xcode.commands if args[:2] == ("xcodebuild", "build-for-testing"))
    assert build[build.index("-scheme") + 1] == "WhaleReinSnapshot"
    assert build[build.index("-testPlan") + 1] == "Snapshot"
    variables = xcode.snapshot_variables
    assert variables is not None
    assert variables["WHALEREIN_SNAPSHOT_REFERENCE_ROOT"] == str(
        checkout / "apps/ios/WhaleReinSnapshotTests/__Snapshots__"
    )
    assert variables["WHALEREIN_SNAPSHOT_ARTIFACT_ROOT"] == str(checkout / ".local-docs/snapshots")
    assert variables["WHALEREIN_SNAPSHOT_REPO_ROOT"] == str(checkout)
    assert variables["WHALEREIN_SNAPSHOT_RECORD"] == "0"
    configuration = json.loads(variables["WHALEREIN_SNAPSHOT_RUN_CONFIG"])
    assert configuration == {
        "xcode": "Xcode 27.3 (27C47)",
        "simulator": "iPhone 17",
        "runtime": "iOS 27.2",
        "arch": configuration["arch"],
        "gitCommit": "f7889515",
    }
    assert configuration["arch"]
    assert xcode.seen_contract is not None and not xcode.seen_contract.exists()
    gallery = artifacts / "index.html"
    assert gallery.is_file()
    assert SNAPSHOT_ID in gallery.read_text()


def test_ios_snapshot_recording_requests_the_record_flag(checkout, tmp_path, monkeypatch):
    _snapshot_artifacts(checkout)
    xcode = Xcode(None)
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-snapshot",
        output=tmp_path / "record-run",
        simulator=DEVICE,
        record=True,
    )
    assert result.exit_code == 0
    assert xcode.snapshot_variables["WHALEREIN_SNAPSHOT_RECORD"] == "1"

    monkeypatch.setenv("RECORD_SNAPSHOTS", "yes")
    environment = Xcode(None)
    result = ios.run_ios(
        environment,
        checkout,
        "ios-snapshot",
        output=tmp_path / "environment-run",
        simulator=DEVICE,
    )
    assert result.exit_code == 0
    assert environment.snapshot_variables["WHALEREIN_SNAPSHOT_RECORD"] == "1"


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        ("1", True),
        ("true", True),
        ("YES", True),
        ("on", True),
        ("0", False),
        ("false", False),
        ("", False),
    ],
)
def test_record_requests_accept_truthy_environment_values(value, expected):
    with pytest.MonkeyPatch.context() as patch:
        patch.setenv("RECORD_SNAPSHOTS", value)
        assert ios._record_requested({}) is expected
    assert ios._record_requested({"record": True}) is True


def test_snapshot_plan_uses_its_own_scheme():
    assert ios.PLANS["ios-snapshot"] == "Snapshot"
    assert ios.SCHEMES["ios-snapshot"] == "WhaleReinSnapshot"
    # Other plans keep their existing schemes; only the snapshot plan is new.
    assert ios.SCHEMES["ios-unit"] == "WhaleReinTests"
    assert ios.SCHEMES["ios-ui"] == "WhaleRein"
    assert ios.SCHEMES["ios-integration"] == "WhaleRein"
    assert ios._runtime_label("com.apple.CoreSimulator.SimRuntime.iOS-27-2") == "iOS 27.2"
    assert ios._runtime_label("iOS 18") == "iOS 18"


def test_ios_snapshot_refreshes_the_gallery_after_a_failed_run(checkout, tmp_path):
    artifacts = _snapshot_artifacts(checkout)
    xcode = Xcode("compile")
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-snapshot",
        output=tmp_path / "failed-run",
        simulator=DEVICE,
    )
    assert result.exit_code == 1
    gallery = artifacts / "index.html"
    assert gallery.is_file()
    assert SNAPSHOT_ID in gallery.read_text()


@pytest.mark.parametrize(("fault", "exit_code"), [(None, 0), ("compile", 1)])
def test_snapshot_gallery_failure_does_not_mask_the_run_outcome(
    checkout, tmp_path, monkeypatch, fault, exit_code
):
    _snapshot_artifacts(checkout)

    def broken(root, **kwargs):
        raise RuntimeError("boom")

    monkeypatch.setattr(ios.snapshot_html, "render", broken)
    xcode = Xcode(fault)
    result = ios.run_ios(
        xcode,
        checkout,
        "ios-snapshot",
        output=tmp_path / "run",
        simulator=DEVICE,
    )
    assert result.exit_code == exit_code
    assert any("Snapshot gallery could not be rendered" in message for message in xcode.out.errors)


def _prepare_bindings_module():
    script = ROOT / "apps/ios/scripts/prepare-bindings.py"
    spec = importlib.util.spec_from_file_location("prepare_bindings", script)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


def test_binding_fingerprints_cover_the_preparation_script(tmp_path):
    """Changing the script that produces the bindings must invalidate cached outputs."""
    prepare = _prepare_bindings_module()
    script = tmp_path / "apps/ios/scripts/prepare-bindings.py"
    script.parent.mkdir(parents=True)
    script.write_text("# first preparation script\n")
    source_before = ios._binding_fingerprint(tmp_path)
    stamp_before = prepare.inputs_fingerprint(tmp_path)

    script.write_text("# second preparation script\n")
    source_after = ios._binding_fingerprint(tmp_path)
    stamp_after = prepare.inputs_fingerprint(tmp_path)

    assert source_after != source_before, (
        "the mobile binding source identity must change when its preparation script changes"
    )
    assert stamp_after != stamp_before, (
        "the binding stamp and CI cache key must change when its preparation script changes"
    )


POOL_GOLDEN = "94800F8D-8517-4DCC-AA86-11CD82BEB72A"
POOL_ONE = "B24B69FB-6178-4E0E-9825-2B9E8B6C8BEF"
POOL_TWO = "519357E0-35E6-43DE-A561-A3CBF0691B1E"
PERSONAL = "11111111-2222-3333-4444-555555555555"


def _pool_devices(
    *,
    golden_state="Shutdown",
    pool1_state="Shutdown",
    pool2_state="Shutdown",
    personal_state=None,
):
    group = [
        {
            "isAvailable": True,
            "name": "iPhone 17 Golden",
            "udid": POOL_GOLDEN,
            "state": golden_state,
        },
        {"isAvailable": True, "name": "iPhone 17 Pool-1", "udid": POOL_ONE, "state": pool1_state},
        {"isAvailable": True, "name": "iPhone 17 Pool-2", "udid": POOL_TWO, "state": pool2_state},
    ]
    if personal_state is not None:
        group.append(
            {
                "isAvailable": True,
                "name": "iPhone 17 Personal",
                "udid": PERSONAL,
                "state": personal_state,
            }
        )
    return {"com.apple.CoreSimulator.SimRuntime.iOS-27-3": group}


def test_simulator_pool_selection_prioritizes_golden_for_snapshots_and_rotates_past_busy(
    checkout, tmp_path
):
    devices = _pool_devices()
    snap_order = [
        d["udid"] for d, _ in ios._candidate_simulators(devices, None, target="ios-snapshot")
    ]
    unit_order = [d["udid"] for d, _ in ios._candidate_simulators(devices, None, target="ios-unit")]
    assert snap_order == [POOL_GOLDEN, POOL_ONE, POOL_TWO]
    assert unit_order == [POOL_ONE, POOL_TWO, POOL_GOLDEN]

    # Hold a real lease on Pool-1 and verify ios-unit automatically rotates to Pool-2,
    # boots it, and shuts it down on cleanup.
    busy = ios._try_acquire_lease(POOL_ONE)
    assert busy is not None
    try:
        xcode = Xcode(None, devices=devices)
        result = ios.run_ios(
            xcode,
            checkout,
            "ios-unit",
            output=tmp_path / "rotate",
        )
        assert result.exit_code == 0
        report = json.loads((tmp_path / "rotate" / "report.json").read_text())
        assert report["verification"]["identities"]["xctest-simulator"]["actual"] == [POOL_TWO]
        assert ("xcrun", "simctl", "shutdown", POOL_TWO) in xcode.commands
    finally:
        busy.close()


def test_simulator_pool_waits_for_released_lease_and_times_out_when_exhausted(
    checkout, monkeypatch
):
    import threading

    monkeypatch.setattr(ios, "SIMULATOR_LEASE_POLL_SECONDS", 0.01)
    devices = _pool_devices()
    candidates = ios._candidate_simulators(devices, None, target="ios-unit")
    handles = [ios._try_acquire_lease(d["udid"]) for d, _ in candidates]
    assert all(h is not None for h in handles)
    out = Messages()
    try:
        with pytest.raises(VerificationError, match="simulator-leased"):
            ios._acquire_from_candidates(candidates, wait_seconds=0.03, out=out)
        assert any("waiting for an available device" in msg for msg in out.infos)

        def release_one():
            import time as _time

            _time.sleep(0.03)
            handles[1].close()
            handles[1] = None

        thread = threading.Thread(target=release_one)
        thread.start()
        device, _, acquired = ios._acquire_from_candidates(candidates, wait_seconds=1.0, out=out)
        thread.join()
        try:
            assert device["udid"] == POOL_TWO
        finally:
            acquired.close()
    finally:
        for handle in handles:
            if handle is not None:
                handle.close()


def test_simulator_pool_sweeps_orphaned_booted_devices_and_shuts_down_booted_pool_device(
    checkout, tmp_path
):
    # Pool-1 is already Booted (simulating a previous SIGKILL crash),
    # Pool-2 is Booted without a lease (orphan -> must be swept),
    # Golden is Booted WITH an active lease (in use -> must NOT be touched),
    # Personal is non-pool Booted (user debugging -> must NOT be touched).
    devices = _pool_devices(
        golden_state="Booted",
        pool1_state="Booted",
        pool2_state="Booted",
        personal_state="Booted",
    )
    golden_lease = ios._try_acquire_lease(POOL_GOLDEN)
    assert golden_lease is not None
    try:
        xcode = Xcode(None, devices=devices)
        result = ios.run_ios(xcode, checkout, "ios-unit", output=tmp_path / "sweep")
        assert result.exit_code == 0
        shutdowns = [cmd[3] for cmd in xcode.commands if cmd[:3] == ("xcrun", "simctl", "shutdown")]
        assert POOL_TWO in shutdowns
        assert POOL_ONE in shutdowns
        assert POOL_GOLDEN not in shutdowns
        assert PERSONAL not in shutdowns
    finally:
        golden_lease.close()


def test_run_ios_fast_rotates_pool_disables_parallel_clones_and_shuts_down(checkout, tmp_path):
    devices = _pool_devices(pool2_state="Booted")
    calls = []

    class FastRunner:
        out = Messages()

        def require(self, tool):
            return tool

        def run(self, argv, cwd, **kwargs):
            calls.append(tuple(map(str, argv)))
            if argv[:3] == ["xcrun", "simctl", "list"]:
                return ProcessResult(
                    argv=tuple(argv),
                    cwd=str(cwd),
                    returncode=0,
                    stdout=json.dumps({"devices": devices}),
                )
            if argv[:3] == ["xcrun", "simctl", "shutdown"]:
                return ProcessResult(argv=tuple(argv), cwd=str(cwd), returncode=0, stdout="")
            return ProcessResult(
                argv=tuple(argv),
                cwd=str(cwd),
                returncode=0,
                stdout="Test run with 2 tests in 1 suite passed",
            )

    (checkout / "apps/ios/WhaleRein.xcodeproj").mkdir(parents=True)
    # Pool-2 is Booted (preferred over Shutdown Pool-1), lock Pool-2 so fast rotates to Pool-1.
    busy = ios._try_acquire_lease(POOL_TWO)
    assert busy is not None
    try:
        data, code = ios.run_ios_fast(FastRunner(), checkout, case_filter="TinyTests")
        assert code == 0
        assert data["simulator"] == POOL_ONE
        xcode_cmd = next(cmd for cmd in calls if cmd[:2] == ("xcodebuild", "test"))
        assert "-parallel-testing-enabled" in xcode_cmd
        assert xcode_cmd[xcode_cmd.index("-parallel-testing-enabled") + 1] == "NO"
        assert ("xcrun", "simctl", "shutdown", POOL_ONE) in calls
        assert ("xcrun", "simctl", "shutdown", POOL_TWO) not in calls
    finally:
        busy.close()
