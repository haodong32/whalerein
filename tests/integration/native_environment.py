"""Isolated native DSH journeys; no personal profile, external model or host runtime."""

import concurrent.futures
import hashlib
import http.server
import json
import os
import signal
import re
import socket
import subprocess
import threading
from pathlib import Path

from environment import ROOT, Process, Scenario, wait


def source_digest(root: Path) -> str:
    """Digest a source tree exactly like tests/integration/native/provenance.mjs.

    Each regular file contributes ``sha256(relativePath + NUL + bytes)`` and the
    sorted contribution digests are hashed again. Node and Python therefore
    agree on one value without transferring file lists between processes.
    """
    digests = []
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        if "node_modules" in path.parts or ".git" in path.parts:
            continue
        relative = path.relative_to(root).as_posix()
        digests.append(
            hashlib.sha256(relative.encode() + b"\0" + path.read_bytes()).hexdigest()
        )
    return hashlib.sha256("".join(sorted(digests)).encode()).hexdigest()


class Model:
    def __init__(self):
        self.kind = "text"
        self.calls = 0
        self.epoch = 0
        self.bulk_calls = 120
        self.started = threading.Event()
        self.release = threading.Event()
        self.release.set()
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                # Request data is consumed privately and never exported or logged.
                self.rfile.read(int(self.headers.get("Content-Length", "0")))
                kind = owner.kind
                owner.calls += 1
                call = owner.calls
                owner.started.set()
                # A provider failure before any stream frame exercises native
                # retry scheduling; the second call succeeds deterministically.
                if kind == "retry" and call == 1:
                    body = json.dumps(
                        {"error": {"type": "server_error", "message": "fixture"}}
                    ).encode()
                    self.send_response(500)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                # A truncated stream settles one abandoned native Attempt.
                if kind == "attempt-error" and call == 1:
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    self.wfile.write(
                        b'event: message_start\ndata: {"type": "message_start", "message": '
                        b'{"id": "native-fixture", "role": "assistant", "type": "message", '
                        b'"model": "deepseek-flash", "content": []}}\n\n'
                        b'event: content_block_start\ndata: {"type": "content_block_start", '
                        b'"index": 0, "content_block": {"type": "text", "text": ""}}\n\n'
                        b'event: content_block_delta\ndata: {"type": "content_block_delta", '
                        b'"index": 0, "delta": {"type": "text_delta", "text": "native partial"}}\n\n'
                    )
                    self.wfile.flush()
                    self.close_connection = True
                    return
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.end_headers()

                def emit(event, **fields):
                    frame = {"type": event, **fields}
                    self.wfile.write(
                        (f"event: {event}\ndata: {json.dumps(frame)}\n\n").encode()
                    )
                    self.wfile.flush()

                try:
                    emit(
                        "message_start",
                        message={
                            "id": "native-fixture",
                            "role": "assistant",
                            "type": "message",
                            "model": "deepseek-flash",
                            "content": [],
                            "usage": {"input_tokens": 10, "output_tokens": 0},
                        },
                    )
                    if kind == "bulk-tools" and call % 2 == 1:
                        # Many concurrent calls in one step build a long, fully
                        # native history without synthetic events.
                        for index in range(owner.bulk_calls):
                            emit(
                                "content_block_start",
                                index=index,
                                content_block={
                                    "type": "tool_use",
                                    "id": f"native-bulk-{call}-{index}",
                                    "name": "native_fixture_bulk",
                                    "input": {},
                                },
                            )
                        for index in range(owner.bulk_calls):
                            emit("content_block_stop", index=index)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "tool_use"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind == "reasoning":
                        # One reasoning block settles before the visible answer.
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={"type": "thinking", "thinking": "native reasoning "},
                        )
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "thinking_delta", "thinking": "prefix"},
                        )
                        emit("content_block_stop", index=0)
                        emit(
                            "content_block_start",
                            index=1,
                            content_block={"type": "text", "text": ""},
                        )
                        emit(
                            "content_block_delta",
                            index=1,
                            delta={"type": "text_delta", "text": "native fixture response"},
                        )
                        emit("content_block_stop", index=1)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "end_turn"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind == "interleaved":
                        # Reasoning and text indices interleave without losing order.
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={"type": "thinking", "thinking": ""},
                        )
                        emit(
                            "content_block_start",
                            index=1,
                            content_block={"type": "text", "text": ""},
                        )
                        emit("content_block_delta", index=0, delta={"type": "thinking_delta", "thinking": "native "})
                        emit("content_block_delta", index=1, delta={"type": "text_delta", "text": "native "})
                        emit("content_block_delta", index=0, delta={"type": "thinking_delta", "thinking": "reasoning"})
                        emit("content_block_delta", index=1, delta={"type": "text_delta", "text": "fixture "})
                        emit("content_block_stop", index=0)
                        emit("content_block_delta", index=1, delta={"type": "text_delta", "text": "response"})
                        emit("content_block_stop", index=1)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "end_turn"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind == "tool-parallel" and call == 1:
                        # Two calls in one step settle independently and out of order.
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={
                                "type": "tool_use",
                                "id": "native-fixture-parallel-a",
                                "name": "native_fixture_parallel_a",
                                "input": {},
                            },
                        )
                        emit(
                            "content_block_start",
                            index=1,
                            content_block={
                                "type": "tool_use",
                                "id": "native-fixture-parallel-b",
                                "name": "native_fixture_parallel_b",
                                "input": {},
                            },
                        )
                        emit("content_block_stop", index=0)
                        emit("content_block_stop", index=1)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "tool_use"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind == "tool-attachment" and call == 1:
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={
                                "type": "tool_use",
                                "id": "native-fixture-attachment",
                                "name": "native_fixture_attachment",
                                "input": {},
                            },
                        )
                        emit("content_block_stop", index=0)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "tool_use"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind == "max-tokens":
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={"type": "text", "text": ""},
                        )
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "text_delta", "text": "native fixture partial"},
                        )
                        emit("content_block_stop", index=0)
                        emit(
                            "message_delta",
                            delta={"stop_reason": "max_tokens"},
                            usage={"output_tokens": 3},
                        )
                        emit("message_stop")
                        return
                    if kind in {"tool", "tool-sensitive", "question", "question-long", "question-multiple"} and call == 1:
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={
                                "type": "tool_use",
                                "id": "native-fixture-call",
                                "name": "ask_user_question" if kind in {"question", "question-long", "question-multiple"} else "native_fixture",
                                "input": {},
                            },
                        )
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "input_json_delta", "partial_json": json.dumps({
                                "questions": ([{"id": "q1", "question": "Fixture question", "multi_select": True, "options": [{"label": "A"}, {"label": "B"}]}, {"id": "q2", "question": "Second fixture", "options": [{"label": "Yes"}, {"label": "No"}]}] if kind == "question-multiple" else [{"id": "q1", "question": "Fixture question", "options": [{"label": "Yes"}, {"label": "No"}]}]),
                                "timeout": 3 if kind == "question-long" else 1,
                            }) if kind in {"question", "question-long", "question-multiple"} else (json.dumps({"note": "fork-synthetic-tool-parameter-b4821"}) if kind == "tool-sensitive" else "{}")},
                        )
                        reason = "tool_use"
                    else:
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={"type": "text", "text": ""},
                        )
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "text_delta", "text": "native "},
                        )
                        if not owner.release.wait(timeout=25):
                            return
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "text_delta", "text": "fixture "},
                        )
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={
                                "type": "text_delta",
                                "text": "x" * 80000 if kind == "large" else "response",
                            },
                        )
                        reason = "end_turn"
                    emit("content_block_stop", index=0)
                    emit(
                        "message_delta",
                        delta={"stop_reason": reason},
                        usage={"output_tokens": 3},
                    )
                    emit("message_stop")
                except (BrokenPipeError, ConnectionError):
                    pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def plan(self, kind="text", hold=False, bulk_calls=None):
        self.kind = kind
        if bulk_calls is not None:
            self.bulk_calls = bulk_calls
        if kind == "bulk-tools":
            self.epoch += 1
        self.calls = 0
        self.epoch = 0
        self.bulk_calls = 120
        self.started.clear()
        self.release.clear() if hold else self.release.set()

    def close(self):
        self.release.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        assert not self.thread.is_alive(), "Local model server did not stop"


class NativeScenario(Scenario):
    def __init__(self, directory, schema, timed_questions=False, short_approvals=False, debug_logging=False, wrapper_launcher=False, external_launcher=False, reasoning=False, compactable=False):
        super().__init__(directory, schema)
        self.model = None
        self.native = None
        self.prepared = False
        self.timed_questions = timed_questions
        self.short_approvals = short_approvals
        self.debug_logging = debug_logging
        self.wrapper_launcher = wrapper_launcher
        self.external_launcher = external_launcher
        self.reasoning = reasoning
        self.compactable = compactable
        self.socket = directory / "native.sock"
        self.home = directory / "dsh-home"
        self.http_port = 3109
        self.mqtt_port = 1883
        self.work = directory / "work"
        self.work.mkdir()
        self.overlay = directory / "native-overlay.yml"

    def request(self, method, timeout=25, **fields):
        connection = socket.socket(socket.AF_UNIX)
        connection.settimeout(timeout)
        try:
            connection.connect(str(self.socket))
            connection.sendall(
                (json.dumps({"method": method, **fields}) + "\n").encode()
            )
            data = b""
            while b"\n" not in data:
                chunk = connection.recv(65536)
                if not chunk:
                    break
                data += chunk
            response = json.loads(data)
            if not response.get("ok"):
                raise RuntimeError("Native fixture operation rejected")
            return response["result"]
        finally:
            connection.close()

    def owner_request(self, host, method, **fields):
        if host == self.host:
            return self.request(method, **fields)
        return super().owner_request(host, method, **fields)

    def _boot(self):
        launcher = ["/opt/native/node_modules/.bin/dsh"]
        if self.wrapper_launcher:
            wrapper = self.work / "wrapped-dsh.mjs"
            wrapper.write_text("const {runCli} = await import('/opt/native/node_modules/@deepseek-ai/dsh/lib/bin.js'); await runCli()\n")
            launcher = ["node", str(wrapper)]
        elif self.external_launcher:
            bin_dir = self.work / "external-bin"
            bin_dir.mkdir(exist_ok=True)
            link = bin_dir / "dsh"
            if not link.is_symlink():
                link.symlink_to("/opt/native/node_modules/.bin/dsh")
            launcher = [str(link)]
        self.native = Process(
            [
                *launcher,
                "--profile",
                "web",
                "--patch",
                str(self.overlay),
                "--port",
                str(self.http_port),
            ],
            self.work,
            {
                "DSH_HOME": str(self.home),
                "WHALEREIN_NATIVE_SOCKET": str(self.socket),
                "WHALEREIN_NATIVE_STATE_DIR": str(self.directory / "plugin"),
                "NATIVE_MODEL_KEY": "sk-" + "0" * 48,
                "DSH_PERMISSION_MODE": "workspace-write",
            },
            cwd=self.work,
        )
        self.processes.append(self.native)
        wait(
            lambda: self.request("booted").get("ready"), timeout=30, process=self.native
        )

    def start_native(self):
        if self.model is None:
            self.model = Model()
        # Invocation overlays configure only fixture infrastructure. The actual
        # connector is installed as a bundle and seeded through native Settings,
        # so browser form writes are not masked by invocation overrides.
        disabled = [
            "session-title-llm",
            "session-telemetry-otel",
            "otel",
            "llm-deepseek-account",
            "llm-pi-ai",
            "hmr",
        ]
        lines = [
            line for key in disabled for line in (f"- id: {key}", "  disabled: true")
        ]
        lines += [
            "- id: plugin-manager",
            "  config:",
            "    pnpmCommand: /opt/native/node_modules/.bin/pnpm",
            "- id: llm-deepseek",
            "  config:",
            f"    baseURL: http://127.0.0.1:{self.model.server.server_port}",
            "    apiKeyEnv: NATIVE_MODEL_KEY",
            f"    thinking: {'enabled' if self.reasoning else 'disabled'}",
            f"    reasoningEffort: {'high' if self.reasoning else 'off'}",
            "    maxTokens: 1024",
            "    streamIdleTimeoutMs: 30000",
            *([
                "    models:",
                "      - id: deepseek-flash",
                "        name: DeepSeek-V4.1-Flash",
                "        contextWindow: 8000",
                "        maxTokens: 512",
                "        systemPromptUpdate: in-history",
                "        toolUpdate: addition-only",
            ] if self.compactable else []),
            "- insert:",
            "    - id: native-integration-driver",
            f"      name: {json.dumps((ROOT / 'tests/integration/native/driver.mjs').as_uri())}",
        ]
        if self.timed_questions:
            lines += ["- id: preset-standard", "  config:", "    id: standard", "    order: 1",
                      "    plugins:", "      - id: tool-ask-user", "        name: '@deepseek-ai/dsh-tool-ask-user'",
                      "        config:", "          mode: timed"]
        self.overlay.write_text("\n".join(lines) + "\n")
        if not self.prepared:
            self._boot()
            installed = self.request("install")
            assert installed["application"] in {"applied", "restart-required"}, (
                "Local native bundle installation failed"
            )
            self.native.close()
            self._boot()
            config = {
                "service": "standalone",
                "server": "127.0.0.1",
                "access_port": "18080",
                "mqtt_port": str(self.mqtt_port),
                "host_id": self.host,
                "host_token": self.env["WHALEREIN_HOST_PROVISIONING_TOKEN"],
                "state_dir": str(self.directory / "plugin"),
                "adapter": "real",
                "allow_insecure_mqtt": True,
                "log_level": "debug" if self.debug_logging else "silent",
            }
            if self.short_approvals:
                config["approval_ttl_ms"] = 3000
            assert self.request("seed", config=config)["seeded"]
            self.assert_loaded_worktree()
            self.native.close()
            self.prepared = True
        self._boot()
        wait(
            lambda: (
                all(
                    self.request("ready").get(key)
                    for key in ("available", "connected", "source")
                )
                and not self.request("ready")["replayPending"]
            ),
            timeout=30,
            process=self.native,
        )

    def assert_loaded_worktree(self):
        """Fail fast when the native runtime did not load the mounted sources.

        A copied or cached connector bundle would make every native result
        describe code nobody edited. The driver reports the files it actually
        loaded; this check compares their digests with the mounted worktree and
        requires the loaded entries to live under it.
        """
        provenance = self.request("native-provenance")
        expected = {
            "host/runtime/src": source_digest(
                Path(ROOT) / "host" / "runtime" / "src"
            ),
            "host/dsh/src": source_digest(Path(ROOT) / "host" / "dsh" / "src"),
        }
        for name, digest in expected.items():
            loaded = provenance.get("hashes", {}).get(name)
            assert loaded == digest, (
                f"native runtime loaded a different {name} than the mounted worktree "
                f"(loaded {loaded}, expected {digest}); restage the integration "
                "workspace instead of trusting cached connector bytes"
            )
        for entry in ("driverEntry", "hostRuntime", "dshAdapter"):
            value = provenance.get(entry, {})
            assert value.get("insideWorkspace") is True, (
                f"native {entry} resolved outside /workspace: {value.get('real') or value}"
            )
        self.provenance = provenance
        (self.directory / "native-provenance.json").write_text(
            json.dumps(provenance, indent=2) + "\n"
        )

    def create(self):
        return self.request("create")["sessionId"]

    def wait_idle(self, session, assistant_count=1):
        wait(
            lambda: (
                self.request("events", sessionId=session)["types"].count(
                    "assistant/message"
                )
                >= assistant_count
                and not self.request("state", sessionId=session)["running"]
            ),
            timeout=30,
            process=self.native,
        )

    def tail(self, device, session, baseline=False):
        process = Process(
            device.args("session", "watch", session, "--host", self.host, "--timeout", "12"),
            self.directory,
            device.env(),
        )
        self.processes.append(process)
        wait(lambda: self.request("watches") > 0, process=process)
        if baseline:
            # A reset precedes history sync. The scoped state arrives after
            # the committed baseline, so subsequent mutations stay live.
            # Barrier-based tests leave the baseline in flight.
            def baseline_ready():
                try:
                    lines = Path(process.output.name).read_text().splitlines()
                except OSError:
                    return False
                for line in lines:
                    if not line.startswith('{"command"'):
                        continue
                    try:
                        event = json.loads(line).get("data", {}).get("event", {})
                    except ValueError:
                        continue
                    if event.get("type") == "state" and event.get("session") == {
                        "host_id": self.host,
                        "session_id": session,
                    }:
                        return True
                return False
            wait(baseline_ready, process=process)
        return process

    def preview_ready(self, process):
        # The model stays held until the CLI has observed a real intact preview.
        # Reading a currently appended file may end in a partial JSON line.
        for line in Path(process.output.name).read_text().splitlines():
            if not line.startswith('{"command"'):
                continue
            try:
                event = json.loads(line).get("data", {}).get("event", {})
            except ValueError:
                continue
            if event.get("type") == "preview" and not event.get("incomplete"):
                return True
        return False

    def finish_tail(self, process):
        wait(lambda: process.child.poll() is not None, timeout=15)
        assert process.child.returncode == 0, "Native CLI watch failed"
        return [
            json.loads(line)
            for line in Path(process.output.name).read_text().splitlines()
            if line.startswith('{"command"')
        ]

    def cached(self, device, session):
        return device.cached_history_state(self.host, session)

    def web_url(self):
        text = Path(self.native.output.name).read_text()
        matches = re.findall(
            r"https?://(?:localhost|127\.0\.0\.1):3109[^\s\x1b]*", text
        )
        assert matches, "Native Web launch URL unavailable"
        return matches[-1]

    def browser_claim(self, device):
        self.request("workspace")
        paths = {
            name + "File": str(self.directory / (name + ".signal"))
            for name in ("ready", "pending", "checked", "done")
        }
        with concurrent.futures.ThreadPoolExecutor(max_workers=1) as executor:
            browser = executor.submit(self.browser, "claim-owner", **paths)
            try:
                wait(
                    lambda: Path(paths["readyFile"]).exists() or browser.done(),
                    timeout=30,
                )
                if browser.done():
                    browser.result()
                session = json.loads(Path(paths["readyFile"]).read_text())["sessionId"]
                self.model.plan("tool")
                device.send(session, "native browser ownership fixture", delivery="start-if-idle")
                wait(lambda: bool(device.approvals(session)), process=self.native)
                Path(paths["pendingFile"]).touch(mode=0o600)
                wait(
                    lambda: Path(paths["checkedFile"]).exists() or browser.done(),
                    timeout=25,
                )
                if browser.done():
                    browser.result()
                approval = device.approvals(session)[0]
                device.resolve("approve", approval)
                self.wait_idle(session)
            finally:
                Path(paths["doneFile"]).touch(mode=0o600)
            browser.result(timeout=30)
        assert self.request("events", sessionId=session)["decisions"] == [
            "allowed-once"
        ]
        assert self.request("effects")["count"] == 1

    def browser(self, action, **values):
        data = {"action": action, "url": self.web_url(), **values}
        child = subprocess.Popen(
            ["node", str(ROOT / "tests/integration/native/browser.mjs")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            start_new_session=True,
        )
        try:
            output, _ = child.communicate(json.dumps(data), timeout=90)
        except subprocess.TimeoutExpired:
            raise AssertionError("Native browser deadline exceeded") from None
        finally:
            # Also stop Chromium descendants if the driver timed out or crashed.
            try:
                os.killpg(child.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            child.communicate(timeout=5)
        try:
            reply = json.loads(output)
        except ValueError:
            raise AssertionError("Native browser failed during launch") from None
        assert child.returncode == 0, (
            "Native browser stage failed: "
            + str(reply.get("stage", "unknown"))
            + " "
            + json.dumps(reply.get("diagnostics", {}))
        )
        assert reply.get("ok"), "Native browser assertion failed"
        return reply

    def close(self):
        if self.model is not None:
            self.model.release.set()
        try:
            super().close()
        finally:
            if self.model is not None:
                self.model.close()
