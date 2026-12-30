"""Boot the shipped App Server in a disposable, pinned DSH profile."""

import json
import os
import shutil
import socket
import subprocess
from contextlib import ExitStack, contextmanager
from pathlib import Path
from tempfile import TemporaryDirectory

from environment import (
    FIXTURE_PROBE_TIMEOUT,
    FIXTURE_STARTUP_TIMEOUT,
    ROOT,
    Process,
    wait,
)
from native_model import Model

DSH = "/opt/native/node_modules/.bin/dsh"
BUNDLE = ROOT / "host" / "plugins" / "dsh-app-server"
KIT = ROOT / "host" / "plugins" / "app-server-kit"
PROBE = ROOT / "tests" / "integration" / "fixtures" / "dsh_app_server.mjs"
# The installed package must stay small; the container mounts the repository
# read-only, so only the shipped plugin files are copied.
BUNDLE_FILES = ("index.js", "package.json", "cordis.patch.yml", "icon.svg")
BUNDLE_DIRECTORIES = ("src", "locale")


def staged_bundle(destination):
    """Copy the shipped bundle to a writable directory and link its kit dependency.

    DSH keeps a link to the local package it installs, and the container has no
    registry, so the plugin's `@whalerein/app-server-kit` dependency must be
    resolvable from the copied package itself.
    """
    destination.mkdir(parents=True, exist_ok=True)
    if not (destination / "package.json").is_file():
        # A previous App Server context for the same case directory may already
        # have staged a copy; DSH may still hold a link to it.
        for name in BUNDLE_FILES:
            source = BUNDLE / name
            if source.is_file():
                shutil.copy2(source, destination / name)
        for name in BUNDLE_DIRECTORIES:
            source = BUNDLE / name
            if source.is_dir():
                shutil.copytree(source, destination / name)
    kit = destination / "node_modules" / "@whalerein" / "app-server-kit"
    kit.parent.mkdir(parents=True, exist_ok=True)
    if not kit.is_symlink():
        kit.symlink_to(KIT, target_is_directory=True)
    return destination


@contextmanager
def app_server(
    tmp_path, *, observe_source=False, fork_probe=False, approval_probe=None, model_probe=None,
    wait_probe=False, queue_disabled=False, question_probe=False, timed_questions=False, queue_context=False, creation_probe=False, transcript_probe=False, reasoning=False, compactable=False, launcher=None, provenance=False,
    executable=DSH, control_probe=False, extra_env=None, process_factory=None,
):
    tmp_path.mkdir(parents=True, exist_ok=True)
    with ExitStack() as cleanup:
        model = Model()
        cleanup.callback(model.close)
        # Keep the runtime under /tmp so the generated endpoint fits sockaddr_un
        # even when the pytest case is nested under a long shard directory.
        runtime = cleanup.enter_context(TemporaryDirectory(prefix="wr-as-", dir="/tmp"))
        environment = {
            "DSH_HOME": str(tmp_path / "dsh-home"),
            "DSH_APP_SERVER_RUN_DIR": runtime,
            "NATIVE_MODEL_KEY": "sk-" + "0" * 48,
            **(extra_env or {}),
        }
        patch = tmp_path / "app-server.yml"
        disabled = (
            "hmr",
            "session-title-llm",
            "session-telemetry-otel",
            "otel",
            "llm-deepseek-account",
            "llm-pi-ai",
        )
        reasoning_config = (
            f"    thinking: {'enabled' if reasoning else 'disabled'}\n"
            f"    reasoningEffort: {'high' if reasoning else 'off'}"
        )
        compact_config = """    maxTokens: 1024
    models:
      - id: deepseek-flash
        name: DeepSeek-V4.1-Flash
        contextWindow: 8000
        maxTokens: 512
        systemPromptUpdate: in-history
        toolUpdate: addition-only
""" if compactable else ""
        patch.write_text(
            "".join(f"- id: {plugin}\n  disabled: true\n" for plugin in disabled)
            + f"""- id: llm-deepseek
  config:
    baseURL: http://127.0.0.1:{model.server.server_port}
    apiKeyEnv: NATIVE_MODEL_KEY
{reasoning_config}
{compact_config}""",
            encoding="utf-8",
        )
        if timed_questions:
            with patch.open("a", encoding="utf-8") as overlay:
                overlay.write(
                    "- id: preset-standard\n"
                    "  config:\n"
                    "    id: standard\n"
                    "    order: 1\n"
                    "    plugins:\n"
                    "      - id: tool-ask-user\n"
                    "        name: '@deepseek-ai/dsh-tool-ask-user'\n"
                    "        config:\n"
                    "          mode: timed\n"
                )
        counters = tmp_path / "source-counters"
        def add_fixture(name, file):
            fixture = ROOT / "tests/integration/fixtures" / file
            with patch.open("a", encoding="utf-8") as overlay:
                overlay.write(
                    "- insert:\n"
                    f"    - id: {name}\n"
                    f"      name: {json.dumps(fixture.as_uri())}\n"
                )
        if control_probe:
            environment["WHALEREIN_FIXTURE_CONTROL"] = str(Path(runtime) / "control.local")
            add_fixture("whalerein-local-fixture", "local_fixture.mjs")
        if observe_source:
            environment["WHALEREIN_FIXTURE_SOURCE_COUNTERS"] = str(counters)
            add_fixture("whalerein-source-counters", "source_counters.mjs")
        if transcript_probe:
            environment["WHALEREIN_FIXTURE_TRANSCRIPT"] = str(tmp_path / "transcript")
            add_fixture("whalerein-transcript-probe", "transcript_probe.mjs")
        if creation_probe:
            environment["WHALEREIN_FIXTURE_CREATION_PROBE"] = str(tmp_path / "creation-probe")
            add_fixture("whalerein-creation-probe", "creation_probe.mjs")
        if fork_probe:
            environment["WHALEREIN_FIXTURE_FORK_PROBE"] = str(tmp_path / "fork-probe")
            add_fixture("whalerein-fork-probe", "fork_probe.mjs")
        if model_probe:
            environment["WHALEREIN_FIXTURE_MODEL_PROBE"] = model_probe
            environment["WHALEREIN_FIXTURE_MODEL_FACTS"] = str(tmp_path / "model-facts")
            add_fixture("whalerein-model-probe", "model_probe.mjs")
        if wait_probe:
            environment["WHALEREIN_FIXTURE_WAIT_PROBE"] = str(tmp_path / "wait-probe")
            add_fixture("whalerein-wait-probe", "wait_probe.mjs")
        if queue_context:
            environment["WHALEREIN_FIXTURE_QUEUE_CONTEXT"] = str(tmp_path / "queue-context")
            add_fixture("whalerein-queue-context-probe", "queue_context_probe.mjs")
        if question_probe:
            environment["WHALEREIN_FIXTURE_QUESTION_PROBE"] = str(tmp_path / "question-probe")
            add_fixture("whalerein-question-probe", "question_probe.mjs")
        config = {"pendingQueueEnabled": False} if queue_disabled else {}
        if approval_probe is not None:
            environment["WHALEREIN_FIXTURE_APPROVAL_FACTS"] = str(tmp_path / "approval-facts")
            if approval_probe.get("long_reason"):
                environment["WHALEREIN_FIXTURE_LONG_APPROVAL_REASON"] = "1"
            add_fixture("whalerein-native-approval-tool", "native_approval_tool.mjs")
            if ttl_ms := approval_probe.get("ttl_ms"):
                config["approvalTtlMs"] = ttl_ms
            if approval_probe.get("delegate"):
                config["approvalMode"] = "delegate"
                environment["WHALEREIN_FIXTURE_LOCAL_APPROVAL"] = str(tmp_path / "local-approval")
        if config:
            with patch.open("a", encoding="utf-8") as overlay:
                overlay.write(f"- id: dsh-app-server\n  config: {json.dumps(config)}\n")
        env = {**os.environ, **environment}
        # DSH keeps a link to the installed package and the container mounts the
        # repository read-only, so install from a writable copy that carries the
        # kit dependency as a node_modules symlink.
        installable = staged_bundle(tmp_path / "bundle")
        installed = subprocess.run(
            [str(executable), "plugin", "--profile", "web", "add", str(installable)],
            cwd=tmp_path,
            env=env,
            capture_output=True,
            timeout=FIXTURE_STARTUP_TIMEOUT,
        )
        assert installed.returncode == 0, "Could not install the local App Server bundle"

        def probe(*args, check, input_data=None, timeout=FIXTURE_PROBE_TIMEOUT):
            return subprocess.run(
                ["node", str(PROBE), "web", *args],
                cwd=tmp_path,
                env=env,
                capture_output=True,
                input=input_data,
                check=check,
                text=True,
                timeout=timeout,
            )

        entry = [str(executable)]
        if launcher == "wrapper":
            wrapper = tmp_path / "wrapped-dsh.mjs"
            official = Path(executable).resolve().as_uri()
            wrapper.write_text(f"const {{ runCli }} = await import({json.dumps(official)}); await runCli()\n")
            entry = ["node", str(wrapper)]
        elif launcher == "external":
            external = tmp_path / "external-bin"
            external.mkdir()
            link = external / "dsh"
            link.symlink_to(executable)
            entry = [str(link)]

        if provenance:
            # Apply the module observer only to the live DSH process. The setup
            # and probe clients must not contribute evidence for loaded code.
            loader = PROBE.with_name("app_server_provenance.mjs")
            environment["WHALEREIN_FIXTURE_APP_SERVER_PROVENANCE"] = str(tmp_path / "app-server-provenance.jsonl")
            entry = ["node", "--import", str(loader), str(Path(executable).resolve())]

        @contextmanager
        def start():
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            args = [*entry, "--profile", "web", "--patch", str(patch), "--no-open", "--port", str(port)]
            process = process_factory(args, tmp_path, environment) if process_factory else Process(
                args, tmp_path, environment, cwd=tmp_path, quiet_stdout=control_probe,
            )
            try:
                wait(
                    lambda: (not observe_source or counters.is_file())
                    and (not fork_probe or (tmp_path / "fork-probe.ready").is_file())
                    and (not model_probe or (tmp_path / "model-facts").is_file())
                    and (not wait_probe or (tmp_path / "wait-probe.ready").is_file())
                    and (not question_probe or (tmp_path / "question-probe.ready").is_file())
                    and (approval_probe is None or (tmp_path / "approval-facts").is_file())
                    and any(Path(runtime).glob("*.sock"))
                    and probe("1", check=False).returncode == 0,
                    timeout=FIXTURE_STARTUP_TIMEOUT,
                    process=process,
                )
                process.web_port = port
                yield process
            finally:
                process.close()

        def create_preferred(session_id, client_count):
            result = probe("create-preferred", session_id, str(client_count), check=True)
            return json.loads(result.stdout)

        def request(method, **params):
            result = probe(
                "request",
                check=True,
                input_data=json.dumps({"method": method, "params": params}),
                timeout=900 if method == "fixture.source-turns" else FIXTURE_PROBE_TIMEOUT,
            )
            return json.loads(result.stdout)

        yield start, create_preferred, request, model, runtime
