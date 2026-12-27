"""Native Xcode verification with isolated fixture state and simulator leasing."""

from __future__ import annotations

import hashlib
import json
import os
import plistlib
import re
import shutil
import sys
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path

from ..errors import ToolMissingError
from ..reports import snapshot_html
from ..sources import SourceSelection
from ..verification import Invocation, VerificationError, run_suite

PROJECT_GENERATOR = ("bash", "apps/ios/scripts/generate-project.sh")

PLANS = {
    "ios-unit": "Unit",
    "ios-ui": "UI",
    "ios-ui-smoke": "UI",
    "ios-integration": "Integration",
    "ios-snapshot": "Snapshot",
}
SCHEMES = {
    "ios-unit": "WhaleReinTests",
    "ios-ui": "WhaleRein",
    "ios-ui-smoke": "WhaleRein",
    "ios-integration": "WhaleRein",
    # The snapshot plan has its own scheme so the other plans never build the
    # snapshot target.
    "ios-snapshot": "WhaleReinSnapshot",
}
# Kept in sync with apps/ios/scripts/prepare-bindings.py:INPUTS by test_ci.py.
BINDING_INPUTS = (
    "Cargo.toml",
    "Cargo.lock",
    "rust-toolchain.toml",
    ".cargo",
    "contracts/client-environment/catalog.json",
    "crates/cloud-account",
    "crates/core",
    "crates/crypto",
    "crates/endpoint",
    "crates/stream-markdown-core",
    "proto",
    "apps/ios/scripts/build-catalyst-slice.sh",
    "apps/ios/scripts/prepare-bindings.py",
)
FAST_TEST_COUNT = re.compile(r"(?:Executed|Test run with) (\d+) tests?")
GOLDEN_SIMULATOR_RE = re.compile(r"\bgolden\b", re.IGNORECASE)
POOL_SIMULATOR_RE = re.compile(r"\b(?:pool|golden)\b", re.IGNORECASE)
SIMULATOR_LEASE_WAIT_SECONDS = 600.0
SIMULATOR_LEASE_POLL_SECONDS = 0.5
SMOKE_CASES = {
    "ScenarioSmokeUITests/testIdleReadyScenarioLaunchesIntoConversation",
    "ScenarioSmokeUITests/testModelPickerScenarioLaunchesIntoConversation",
    "ScenarioSmokeUITests/testMultiWorkspaceScenarioOpensSessionSwitcher",
    "ScenarioSmokeUITests/testRunningToolsScenarioLaunchesIntoActiveConversation",
}
STACK_FIELDS = (
    "access_url",
    "ws_url",
    "control_url",
    "control_token",
    "host_id",
    "session_id",
    "teardown_marker",
)


def generate_project(root, runner):
    if sys.platform != "darwin":
        raise ToolMissingError("iOS project generation requires macOS and Xcode")
    runner.out.info("Preparing the iOS Xcode project")
    runner.run(PROJECT_GENERATOR, root, check=True)
    project = root / "apps" / "ios" / "WhaleRein.xcodeproj"
    runner.out.info(f"Xcode project: {project}")
    return {"target": "ios", "project": str(project)}


def _json(result, failure):
    if not result.ok:
        raise VerificationError(failure)
    try:
        return json.loads(result.stdout)
    except ValueError as exc:
        raise VerificationError(failure) from exc


def _is_golden_simulator(device: dict) -> bool:
    return bool(GOLDEN_SIMULATOR_RE.search(device.get("name", "")))


def _is_pool_simulator(device: dict) -> bool:
    return bool(POOL_SIMULATOR_RE.search(device.get("name", "")))


def _available_devices_with_runtime(devices: dict) -> list[tuple[dict, str]]:
    entries = []
    for label, group in devices.items():
        runtime = _runtime_label(label)
        for device in group:
            if device.get("isAvailable"):
                entries.append((device, runtime))
    return entries


def _candidate_simulators(
    devices: dict,
    selected: str | None,
    *,
    target: str = "ios-unit",
) -> list[tuple[dict, str]]:
    available = _available_devices_with_runtime(devices)
    if selected:
        matches = [entry for entry in available if entry[0]["udid"].lower() == selected.lower()]
        if len(matches) != 1:
            raise VerificationError("unknown-simulator", 2)
        return matches
    phones = [entry for entry in available if entry[0].get("name", "").startswith("iPhone")]
    pool = [entry for entry in phones if _is_pool_simulator(entry[0])]
    if pool:
        prefer_golden = target == "ios-snapshot"
        return sorted(
            pool,
            key=lambda entry: (
                0 if _is_golden_simulator(entry[0]) == prefer_golden else 1,
                0 if entry[0].get("state") == "Booted" else 1,
                entry[0].get("name", ""),
                entry[0].get("udid", ""),
            ),
        )
    booted = [entry for entry in phones if entry[0].get("state") == "Booted"]
    if len(booted) == 1:
        return booted
    if len(phones) == 1:
        return phones
    raise VerificationError("select-simulator-udid", 3)


def _select_simulator_device(devices, selected, *, target="ios-unit"):
    return _candidate_simulators(devices, selected, target=target)[0][0]


def _list_simulators(runner, root, *, ctx=None) -> dict:
    command = ["xcrun", "simctl", "list", "devices", "available", "-j"]
    result = (
        ctx.run(runner, command, root) if ctx is not None else runner.run(command, root, quiet=True)
    )
    return _json(result, "simulator-inventory-failed")["devices"]


def _runtime_label(name):
    match = re.search(r"iOS-(\d+)(?:-(\d+))?", name)
    if match is None:
        return name
    return "iOS " + match.group(1) + (("." + match.group(2)) if match.group(2) else "")


def _lease_directory() -> Path:
    directory = Path.home() / "Library" / "Caches" / "whalerein" / "simulator-leases"
    directory.mkdir(parents=True, exist_ok=True, mode=0o700)
    return directory


def _try_acquire_lease(udid: str):
    import fcntl

    if not re.fullmatch(r"[a-fA-F0-9-]{36}", udid):
        raise VerificationError("invalid-simulator-udid", 2)
    handle = (_lease_directory() / f"{udid.lower()}.lock").open("a")
    try:
        fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        handle.close()
        return None
    return handle


def _acquire_from_candidates(
    candidates: list[tuple[dict, str]],
    *,
    wait_seconds: float,
    out=None,
):
    deadline = time.monotonic() + max(0.0, wait_seconds)
    announced_wait = False
    while True:
        for device, runtime in candidates:
            handle = _try_acquire_lease(device["udid"])
            if handle is not None:
                return device, runtime, handle
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise VerificationError("simulator-leased", 3)
        if not announced_wait and out is not None:
            out.info("All pooled iOS simulators are busy; waiting for an available device")
            announced_wait = True
        time.sleep(min(SIMULATOR_LEASE_POLL_SECONDS, remaining))


def _shutdown_simulator(runner, root, udid: str, timeout: float = 60.0) -> None:
    runner.run(
        ["xcrun", "simctl", "shutdown", udid],
        root,
        timeout=max(1.0, timeout),
        quiet=True,
    )


def _sweep_idle_pool_simulators(runner, root, devices: dict, *, exclude_udid: str) -> list[str]:
    """Shut down booted pool simulators that have no active lease."""
    swept = []
    for device, _ in _available_devices_with_runtime(devices):
        udid = device["udid"]
        if (
            udid.lower() == exclude_udid.lower()
            or not _is_pool_simulator(device)
            or device.get("state") != "Booted"
        ):
            continue
        handle = _try_acquire_lease(udid)
        if handle is None:
            continue
        try:
            _shutdown_simulator(runner, root, udid, timeout=30.0)
            swept.append(udid)
        finally:
            handle.close()
    return swept


def _register_lease(ctx, udid: str, handle) -> None:
    ctx.register_cleanup("simulator-lease", lambda deadline: handle.close())
    ctx.record_resource(
        "simulator",
        {
            "kind": "simulator-lease",
            "udid": udid,
            "lease": ctx.run_directory.name,
        },
    )


def _nodes(document):
    if isinstance(document, list):
        for node in document:
            yield from _nodes(node)
    elif isinstance(document, dict):
        if document.get("nodeType") == "Test Case":
            yield document
        yield from _nodes(document.get("children", []))


def _enumerated(document):
    def visit(node, parents):
        kind = node["kind"]
        parts = parents if kind == "plan" else (*parents, node["name"])
        if kind == "test":
            yield "/".join(parts)
        for child in node.get("children", []):
            yield from visit(child, parts)

    for entry in document.get("values", []):
        yield from visit(entry, ())


def _test_id(node):
    url = node.get("nodeIdentifierURL", "")
    path = url.partition("/WhaleRein/")[2]
    if path:
        return path
    raise VerificationError("xctest-case-id-missing")


def _write_contract(pristine, private, variables):
    plist = plistlib.loads(pristine.read_bytes())
    configurations = plist.get("TestConfigurations", [plist])
    targets = [
        target for configuration in configurations for target in configuration["TestTargets"]
    ]
    if not targets:
        raise VerificationError("missing-xctest-target")
    for target in targets:
        target.setdefault("EnvironmentVariables", {}).update(variables)
    fd = os.open(private, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as handle:
        plistlib.dump(plist, handle)


def _derived_contract(ctx, pristine, variables):
    """Publish a private xctestrun carrying per-run environment variables."""
    test_run = pristine.with_name("verification.xctestrun")
    ctx.register_cleanup("xctest-contract", lambda deadline: test_run.unlink(missing_ok=True))
    ctx.record_resource(
        "xctest-contract",
        {
            "kind": "xctest-contract",
            "path": str(test_run.relative_to(ctx.run_directory)),
        },
    )
    _write_contract(pristine, test_run, variables)
    return test_run


def _record_requested(configuration):
    value = os.environ.get("RECORD_SNAPSHOTS", "")
    return bool(configuration.get("record")) or value.strip().lower() in {
        "1",
        "true",
        "yes",
        "on",
    }


def _xcode_version(ctx, runner, root):
    result = ctx.run(runner, ["xcodebuild", "-version"], root)
    if not result.ok:
        return "unknown"
    lines = [line.strip() for line in result.stdout.splitlines() if line.strip()]
    name = lines[0] if lines else ""
    build = next(
        (line.partition("Build version")[2].strip() for line in lines if "Build version" in line),
        "",
    )
    if name and build:
        return f"{name} ({build})"
    return name or "unknown"


def _git_commit(ctx, runner, root):
    result = ctx.run(runner, ["git", "rev-parse", "--short", "HEAD"], root)
    return result.stdout.strip() if result.ok and result.stdout.strip() else "unknown"


def _snapshot_environment(ctx, runner, root, device, runtime, record):
    """Absolute worktree paths plus the run configuration for the harness."""
    root = Path(root).resolve()
    configuration = {
        "xcode": _xcode_version(ctx, runner, root),
        "simulator": device.get("name", "unknown"),
        "runtime": runtime,
        "arch": platform_machine(),
        "gitCommit": _git_commit(ctx, runner, root),
    }
    return {
        "WHALEREIN_SNAPSHOT_REFERENCE_ROOT": str(snapshot_html.reference_root(root)),
        "WHALEREIN_SNAPSHOT_ARTIFACT_ROOT": str(snapshot_html.artifact_root(root)),
        "WHALEREIN_SNAPSHOT_REPO_ROOT": str(root),
        "WHALEREIN_SNAPSHOT_RECORD": "1" if record else "0",
        "WHALEREIN_SNAPSHOT_RUN_CONFIG": json.dumps(configuration, sort_keys=True),
    }


def platform_machine():
    import platform

    return platform.machine() or "unknown"


def _refresh_snapshot_gallery(runner, root):
    """Regenerate the offline gallery; a render failure never masks the run."""
    try:
        outcome = snapshot_html.render(root)
    except Exception as exc:
        runner.out.error(f"Snapshot gallery could not be rendered: {exc}")
        return None
    runner.out.info("Snapshot gallery: " + outcome["html"])
    return outcome


def _stack_root():
    # The Docker daemon must share the directory with the native macOS stack.
    # Keep the path short enough for the fixture's Unix-domain sockets.
    return Path.home().resolve() / ".whalerein-ios-runs"


def _start_stack(ctx, runner, source, revision):
    stack_root = _stack_root()
    stack_root.mkdir(exist_ok=True, mode=0o700)
    short = Path(tempfile.mkdtemp(prefix="wr-ios-", dir=stack_root))
    state_dir = short / "stack"
    prefix = [sys.executable, str(source / "tools/ios-stack/ios_stack.py")]
    ownership = {"kind": "ios-stack", "path": str(state_dir)}
    ctx.register_cleanup(
        "ios-stack",
        lambda deadline: _stop_stack(
            runner,
            source,
            "ios-stack",
            ownership,
            deadline,
        ),
    )
    ctx.record_resource("ios-stack", ownership)
    contract = _json(
        ctx.run(runner, [*prefix, "up", "--state", str(state_dir)], source),
        "ios-stack-start-failed",
    )
    status = _json(
        ctx.run(runner, [*prefix, "status", "--state", str(state_dir), "--json"], source),
        "ios-stack-not-ready",
    )
    ctx.record_identity("ios-stack", contract["run_id"], status["run_id"])
    runtime_artifacts = status["artifacts"]
    ctx.record_identity(
        "ios-access",
        _digest(source / ".data/ios-stack/bin/whalerein-access"),
        runtime_artifacts["access"],
    )
    ctx.record_artifact("ios-stack", runtime_artifacts)
    ownership["instance"] = contract["run_id"]
    ctx.record_resource("ios-stack", ownership)
    invitation = ctx.run(
        runner,
        [*prefix, "invitation", "--state", str(state_dir), "--refresh"],
        source,
    )
    if not invitation.ok or not invitation.stdout.strip():
        raise VerificationError("ios-stack-invitation-failed")
    return {
        **{f"WHALEREIN_IOS_STACK_{key.upper()}": contract[key] for key in STACK_FIELDS},
        "WHALEREIN_IOS_STACK_INVITATION_URI": invitation.stdout.strip(),
        "WHALEREIN_IOS_STACK_EXPECTED_REVISION": revision,
    }


@contextmanager
def _build_workspace(ctx, runner, root):
    import fcntl

    workspace = root / ".data" / "ios-build"
    workspace.mkdir(parents=True, exist_ok=True)
    with (workspace / "lock").open("a") as handle:
        with ctx.phase("lock-wait"):
            while True:
                try:
                    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    time.sleep(min(0.1, ctx.remaining()))
        with ctx.phase("environment-preparation"):
            source = ctx.sources["public"].root
            mirror = workspace / "source"
            mirror.mkdir(exist_ok=True)
            result = ctx.run(
                runner,
                [
                    "rsync",
                    "-rlc",
                    "--delete",
                    "--exclude=/target/",
                    "--exclude=/apps/ios/Vendor/",
                    str(source) + "/",
                    str(mirror) + "/",
                ],
                root,
            )
            if not result.ok:
                raise VerificationError("ios-source-mirror-failed")
            # macOS openrsync does not apply --chmod consistently. Preserve
            # executable bits without changing mtimes for identical files.
            for original in source.rglob("*"):
                if original.is_file() and not original.is_symlink():
                    copy = mirror / original.relative_to(source)
                    mode = (original.stat().st_mode & 0o777) | 0o200
                    if copy.stat().st_mode & 0o777 != mode:
                        copy.chmod(mode)
        yield mirror, workspace / "derived-data", workspace / "source-packages"


def _binding_fingerprint(source: Path) -> str:
    digest = hashlib.sha256()
    for relative in BINDING_INPUTS:
        path = source / relative
        files = sorted(p for p in path.rglob("*") if p.is_file()) if path.is_dir() else [path]
        for file in files:
            if file.is_file():
                digest.update(os.fsencode(file.relative_to(source)) + b"\0")
                digest.update(hashlib.sha256(file.read_bytes()).digest())
    return digest.hexdigest()


def _ensure_simulator_booted(ctx, runner, root, device, *, on_boot=None) -> None:
    if device.get("state") == "Booted":
        return
    if on_boot is not None:
        on_boot()
    udid = device["udid"]
    with ctx.phase("simulator-boot"):
        boot = ctx.run(runner, ["xcrun", "simctl", "bootstatus", udid, "-b"], root, timeout=240)
        ready = (
            boot.ok
            and ctx.run(
                runner, ["xcrun", "simctl", "spawn", udid, "launchctl", "list"], root, timeout=60
            ).ok
        )
        if not ready:
            ctx.run(runner, ["xcrun", "simctl", "shutdown", udid], root, timeout=60)
            boot = ctx.run(runner, ["xcrun", "simctl", "bootstatus", udid, "-b"], root, timeout=240)
            ready = (
                boot.ok
                and ctx.run(
                    runner,
                    ["xcrun", "simctl", "spawn", udid, "launchctl", "list"],
                    root,
                    timeout=60,
                ).ok
            )
            if not ready:
                raise VerificationError("simulator-boot-failed")


def _digest(path):
    with path.open("rb") as handle:
        return hashlib.file_digest(handle, "sha256").hexdigest()


def _product_digests(products):
    identities = {}
    for info in products.rglob("Info.plist"):
        if info.parent.suffix not in {".app", ".xctest", ".framework"}:
            continue
        bundle = plistlib.loads(info.read_bytes())
        executable = info.parent / bundle["CFBundleExecutable"]
        if not executable.is_file() or not executable.resolve().is_relative_to(products):
            raise VerificationError("missing-xcode-bundle-executable")
        identities[executable.relative_to(products).as_posix()] = _digest(executable)
    if not identities:
        raise VerificationError("empty-xcode-products")
    return identities


def _build(ctx, runner, root, captured, target, plan, destination):
    scheme = SCHEMES[target]
    with _build_workspace(ctx, runner, root) as (source, derived, spm_packages):
        ios = source / "apps" / "ios"
        binding_source = _binding_fingerprint(source)
        with ctx.phase("compilation"):
            generation = ctx.run(runner, PROJECT_GENERATOR, source)
            if not generation.ok:
                raise VerificationError("xcode-project-generation-failed")
            result = ctx.run(
                runner,
                [
                    "xcodebuild",
                    "build-for-testing",
                    "-project",
                    str(ios / "WhaleRein.xcodeproj"),
                    "-scheme",
                    scheme,
                    "-destination",
                    destination,
                    "-testPlan",
                    plan,
                    "-derivedDataPath",
                    str(derived),
                    "-clonedSourcePackagesDirPath",
                    str(spm_packages),
                ],
                source,
                env={"WHALEREIN_MOBILE_SOURCE": binding_source},
            )
            if not result.ok:
                raise VerificationError("xcode-build-failed")
            revision = (ios / "Vendor" / "revision.txt").read_text().strip()
            ctx.record_artifact("mobile-bindings", revision)
            if not revision.startswith(f"source:{binding_source} "):
                raise VerificationError("mobile-bindings-identity-mismatch")
        with ctx.phase("artifact-publication"):
            products = derived / "Build" / "Products"
            runs = list(products.glob(f"{scheme}_{plan}_*.xctestrun"))
            if not runs:
                runs = list(products.glob(f"*_{plan}_*.xctestrun"))
            if len(runs) != 1:
                raise VerificationError("ambiguous-xctestrun")
            published = ctx.run_directory / "products"
            copy = ctx.run(runner, ["cp", "-cR", str(products), str(published)], root)
            if not copy.ok:
                raise VerificationError("xctest-publication-failed")
            pristine = published / runs[0].name
            ctx.record_artifact(
                "xctestrun",
                {
                    "sha256": _digest(pristine),
                    "source": captured.fingerprint,
                },
            )
            ctx.record_artifact(
                "xcode-products",
                {
                    "source": captured.fingerprint,
                    "binaries": _product_digests(published),
                },
            )
    return pristine, revision


def _run_platform(ctx, runner, root, target, simulator, shard):
    if sys.platform != "darwin":
        raise VerificationError("requires-macos", 3)
    plan = PLANS[target]
    captured = ctx.sources["public"]
    with ctx.phase("platform-preparation"):
        for tool in ("xcodebuild", "xcrun", "rsync", "cargo", "rustup", "lipo", "protoc"):
            runner.require(tool)
        if target == "ios-integration":
            for tool in ("docker", "go", "node", "pnpm"):
                runner.require(tool)
            if not ctx.run(runner, ["docker", "info", "--format", "{{.Architecture}}"], root).ok:
                raise VerificationError("docker-unavailable", 3)
        devices = _list_simulators(runner, root, ctx=ctx)
        candidates = _candidate_simulators(devices, simulator, target=target)
        wait_seconds = (
            min(ctx.remaining(), SIMULATOR_LEASE_WAIT_SECONDS)
            if simulator is None and any(_is_pool_simulator(item) for item, _ in candidates)
            else 0.0
        )
        with ctx.phase("lock-wait"):
            device, runtime, lease_handle = _acquire_from_candidates(
                candidates,
                wait_seconds=wait_seconds,
                out=runner.out,
            )
            udid = device["udid"]
            _register_lease(ctx, udid, lease_handle)
        should_shutdown = [_is_pool_simulator(device) and device.get("state") == "Booted"]

        def _cleanup_simulator(deadline):
            if should_shutdown[0]:
                _shutdown_simulator(
                    runner,
                    root,
                    udid,
                    timeout=max(1.0, deadline - time.monotonic()),
                )

        # Registered after simulator-lease so LIFO cleanup shuts down before releasing the lock.
        ctx.register_cleanup("simulator-shutdown", _cleanup_simulator)
        _sweep_idle_pool_simulators(runner, root, devices, exclude_udid=udid)
    destination = f"platform=iOS Simulator,id={udid}"
    pristine, revision = _build(ctx, runner, root, captured, target, plan, destination)
    _ensure_simulator_booted(
        ctx,
        runner,
        root,
        device,
        on_boot=lambda: should_shutdown.__setitem__(0, True),
    )
    source = captured.root
    command = [
        "xcodebuild",
        "test-without-building",
        "-destination",
        destination,
        "-parallel-testing-enabled",
        "NO",
    ]
    with ctx.phase("collection"):
        inventory_path = ctx.run_directory / "xctest-inventory.json"
        result = ctx.run(
            runner,
            [
                *command,
                "-xctestrun",
                str(pristine),
                "-enumerate-tests",
                "-test-enumeration-format",
                "json",
                "-test-enumeration-output-path",
                str(inventory_path),
            ],
            source,
        )
        if not result.ok or not inventory_path.is_file():
            raise VerificationError("xctest-inventory-failed")
        inventory = set(_enumerated(json.loads(inventory_path.read_text())))
        selected = sorted(
            identifier
            for identifier in inventory
            if ctx.invocation.case_filter is None or ctx.invocation.case_filter in identifier
        )
        if target == "ios-ui-smoke":
            selected = [
                case for case in selected if case.split("/", 1)[1].removesuffix("()") in SMOKE_CASES
            ]
            if len(selected) != len(SMOKE_CASES):
                raise VerificationError("incomplete-ios-smoke-inventory")
        if shard is not None:
            ctx.record_artifact(
                "xctest-inventory",
                {
                    "count": len(inventory),
                    "sha256": hashlib.sha256("\n".join(sorted(inventory)).encode()).hexdigest(),
                },
            )
            index, count = shard
            selected = selected[index - 1 :: count]
            if not selected:
                raise VerificationError("empty-ios-ui-shard", 2)
        if not selected:
            if inventory:
                raise VerificationError("unmatched-case-filter", 2)
            raise VerificationError("empty-xctest-inventory")
        ctx.record_collection(selected)
        if ctx.invocation.configuration["list_only"]:
            ctx.record_scope(
                {
                    "suite_id": target,
                    "project": target,
                    "kind": "integration",
                    "language": "swift",
                    "completeness": "complete",
                    "exit_code": 0,
                    "tests": [{"id": case, "status": "todo"} for case in selected],
                }
            )
            return
    test_run = pristine
    if target == "ios-snapshot":
        with ctx.phase("snapshot-configuration"):
            record = _record_requested(ctx.invocation.configuration)
            variables = _snapshot_environment(ctx, runner, root, device, runtime, record)
            test_run = _derived_contract(ctx, pristine, variables)
    if target == "ios-integration":
        with ctx.phase("readiness"):
            source = ctx.run_directory / "ios-build"
            shutil.copytree(captured.root, source, symlinks=True)
            for path in [source, *source.rglob("*")]:
                if not path.is_symlink():
                    path.chmod(path.stat().st_mode | 0o200)
            install = ctx.run(
                runner,
                ["pnpm", "install", "--frozen-lockfile", "--ignore-scripts"],
                source,
                env={"CI": "true"},
            )
            if not install.ok:
                raise VerificationError("ios-stack-node-dependencies-failed")
            environment = _start_stack(ctx, runner, source, revision)
            test_run = _derived_contract(ctx, pristine, environment)
    bundle = ctx.run_directory / "native.xcresult"
    only_cases = (
        [f"-only-testing:{identifier}" for identifier in selected]
        if ctx.invocation.case_filter or target == "ios-ui-smoke" or shard is not None
        else []
    )
    retry_args = (
        ["-retry-tests-on-failure", "-test-iterations", "2"]
        if target in {"ios-ui", "ios-ui-smoke"}
        else []
    )
    with ctx.phase("execution"):
        run = runner.run(
            [
                *command,
                "-xctestrun",
                str(test_run),
                "-test-timeouts-enabled",
                "YES",
                "-default-test-execution-time-allowance",
                "300",
                *retry_args,
                "-resultBundlePath",
                str(bundle),
                *only_cases,
            ],
            source,
            timeout=ctx.remaining(),
            quiet=True,
        )
        observed = {}
        if bundle.is_dir():
            result = ctx.run(
                runner,
                [
                    "xcrun",
                    "xcresulttool",
                    "get",
                    "test-results",
                    "tests",
                    "--path",
                    str(bundle),
                ],
                source,
            )
            document = _json(result, "xctest-result-read-failed")
            actual_devices = sorted({device["deviceId"] for device in document["devices"]})
            ctx.record_identity("xctest-simulator", [udid], actual_devices)
            for node in _nodes(document.get("testNodes", [])):
                identifier = _test_id(node)
                # XCTest drops the trailing parentheses in result URLs;
                # Swift Testing keeps them. The enumeration defines the scope.
                if identifier not in inventory and identifier + "()" in inventory:
                    identifier += "()"
                outcomes = {"Passed": "passed", "Skipped": "skipped"}
                status = outcomes.get(node.get("result"), "failed")
                observed[identifier] = status
                ctx.record_case(identifier, status)
        complete = set(observed) == set(selected)
        ctx.record_scope(
            {
                "suite_id": target,
                "project": target,
                "kind": "integration",
                "language": "swift",
                "completeness": "complete" if complete else "incomplete",
                "exit_code": run.returncode,
                "tests": [
                    {"id": case, "status": observed.get(case, "not_run")} for case in selected
                ],
            }
        )
        if run.returncode == 130:
            raise KeyboardInterrupt
        if not complete:
            raise VerificationError("incomplete-xctest-result")
        if not run.ok:
            raise VerificationError("xctest-failed")
        if not any(status == "passed" for status in observed.values()):
            raise VerificationError("no-xctest-case-passed")


def run_ios_fast(runner, root, *, case_filter=None, simulator=None):
    """Fast local incremental iOS unit run directly against the working tree."""
    if sys.platform != "darwin":
        raise ToolMissingError("iOS unit tests require macOS and Xcode")
    for tool in ("xcodebuild", "xcrun"):
        runner.require(tool)
    devices = _list_simulators(runner, root)
    try:
        candidates = _candidate_simulators(devices, simulator, target="ios-unit")
    except VerificationError:
        if simulator:
            raise
        phones = [
            entry
            for entry in _available_devices_with_runtime(devices)
            if entry[0].get("name", "").startswith("iPhone")
        ]
        if not phones:
            raise
        candidates = sorted(
            phones,
            key=lambda entry: (
                0 if entry[0].get("state") == "Booted" else 1,
                entry[0].get("name", ""),
                entry[0].get("udid", ""),
            ),
        )
    wait_seconds = (
        SIMULATOR_LEASE_WAIT_SECONDS
        if simulator is None and any(_is_pool_simulator(item) for item, _ in candidates)
        else 0.0
    )
    device, _, lease_handle = _acquire_from_candidates(
        candidates,
        wait_seconds=wait_seconds,
        out=runner.out,
    )
    udid = device["udid"]
    try:
        _sweep_idle_pool_simulators(runner, root, devices, exclude_udid=udid)
        project = root / "apps" / "ios" / "WhaleRein.xcodeproj"
        if not project.is_dir():
            generate_project(root, runner)
        only_target = f"WhaleReinTests/{case_filter}" if case_filter else "WhaleReinTests"
        argv = [
            "xcodebuild",
            "test",
            "-project",
            str(project),
            "-scheme",
            "WhaleRein",
            "-destination",
            f"id={udid}",
            "-parallel-testing-enabled",
            "NO",
            f"-only-testing:{only_target}",
        ]
        runner.out.info(f"ios-unit --fast ({device['name']}, {udid}): {only_target}")
        result = runner.run(argv, root, timeout=1800)
    finally:
        try:
            if _is_pool_simulator(device) or device.get("state") != "Booted":
                _shutdown_simulator(runner, root, udid, timeout=30.0)
        finally:
            lease_handle.close()
    if not result.ok:
        runner.out.error(result.tail())
    elif _fast_test_count(result.output) == 0:
        runner.out.error(
            f"ios-unit --fast matched no tests for {only_target}; "
            "check the Swift Testing --only filter"
        )
        data = {
            "target": "ios-unit",
            "fast": True,
            "simulator": udid,
            "only": only_target,
            "ok": False,
            "error": "unmatched-case-filter",
        }
        return data, 2
    else:
        runner.out.info(f"ios-unit --fast PASS ({only_target})")
    data = {
        "target": "ios-unit",
        "fast": True,
        "simulator": udid,
        "only": only_target,
        "ok": bool(result.ok),
    }
    return data, (0 if result.ok else 1)


def _fast_test_count(output: str) -> int:
    """Return the largest executed-test count reported by xcodebuild."""
    return max((int(match.group(1)) for match in FAST_TEST_COUNT.finditer(output)), default=0)


def run_ios(
    runner,
    root,
    target,
    case_filter=None,
    output=None,
    simulator=None,
    *,
    list_only=False,
    shard=None,
    record=False,
):
    ci = os.environ.get("GITHUB_ACTIONS") == "true"
    try:
        return run_suite(
            Invocation(
                "ci" if ci else "local",
                target,
                (SourceSelection("public", root, revision="HEAD" if ci else None),),
                case_filter=case_filter,
                output=output,
                timeout=3600,
                configuration={"list_only": list_only, "shard": shard, "record": record},
            ),
            lambda ctx: _run_platform(ctx, runner, root, target, simulator, shard),
        )
    finally:
        # A gallery refresh must not mask the test or verification outcome.
        if target == "ios-snapshot":
            _refresh_snapshot_gallery(runner, root)


def _stop_stack(runner, source, name, ownership, deadline):
    state = Path(ownership.get("path", ""))
    if (
        name != "ios-stack"
        or state.name != "stack"
        or state.parent.parent != _stack_root()
        or not re.fullmatch(r"wr-ios-[a-z0-9_]{8}", state.parent.name)
        or state.parent.is_symlink()
    ):
        raise VerificationError("invalid-ios-stack-ownership")
    if not state.parent.exists():
        return
    if state.parent.stat().st_uid != os.getuid() or state.is_symlink():
        raise VerificationError("ios-stack-ownership-conflict")
    token = state / "run.marker"
    if ownership.get("instance") and (
        not token.is_file() or token.read_text().strip() != ownership["instance"]
    ):
        raise VerificationError("ios-stack-ownership-conflict")
    result = runner.run(
        [
            sys.executable,
            str(source / "tools/ios-stack/ios_stack.py"),
            "down",
            "--state",
            str(state),
        ],
        source,
        timeout=max(0.1, deadline - time.monotonic()),
        quiet=True,
    )
    if not result.ok or not json.loads(result.stdout).get("cleaned"):
        raise VerificationError("ios-stack-cleanup-failed")
    shutil.rmtree(state.parent)


def recovery_callbacks(runner, directory):
    def remove_contract(name, ownership, deadline):
        relative = Path(ownership.get("path", ""))
        path = (directory / relative).resolve()
        if (
            name != "xctest-contract"
            or not path.is_relative_to(directory / "products")
            or path.name != "verification.xctestrun"
        ):
            raise VerificationError("invalid-xctest-contract-owner")
        path.unlink(missing_ok=True)

    def release_lease(name, ownership, deadline):
        # The kernel released this process's advisory lock when it abandoned the run.
        # A newer run may hold the same lock. Recovery must never touch the device.
        if name != "simulator" or ownership.get("lease") != directory.name:
            raise VerificationError("invalid-simulator-lease-owner")

    return {
        "ios-stack": lambda name, ownership, deadline: _stop_stack(
            runner,
            directory / "ios-build",
            name,
            ownership,
            deadline,
        ),
        "xctest-contract": remove_contract,
        "simulator-lease": release_lease,
    }
