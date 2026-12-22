"""Concrete container-local process and product helpers."""

import json
import os
import queue
import signal
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid
from contextvars import ContextVar
from pathlib import Path

from fixture_outcomes import FixtureOutcomeError

ROOT = Path(__file__).resolve().parents[2]

# Fixed loopback listeners of one Access fixture. The data plane is a WebSocket
# listener beside the public HTTPS listener.
ACCESS_WS_PORT = 18082
ACCESS_WS_URL = f"ws://127.0.0.1:{ACCESS_WS_PORT}/v1/ws"

# Fixture startup bounds are deliberately separate from product behavior
# windows: a loaded CI/agent host can take tens of seconds to boot Access, the
# Host, or the App Server, while product assertions keep their own deadlines.
FIXTURE_STARTUP_TIMEOUT = 120
FIXTURE_PROBE_TIMEOUT = 45


def wait(predicate, timeout=60, process=None):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if process is not None and process.child.poll() is not None:
            raise AssertionError("Required fixture process exited before readiness")
        try:
            if predicate():
                return
        except (OSError, ValueError, RuntimeError, subprocess.TimeoutExpired):
            pass
        # 20 ms matches the product's delta coalescing window: readiness and
        # command completion are observed promptly without busy-waiting.
        time.sleep(0.02)
    tail = ""
    if process is not None:
        try:
            output = getattr(process, "output", None)
            if output is not None:
                output.flush()
                output.seek(0)
                lines = output.read().splitlines()[-8:]
                tail = "\n" + "\n".join(lines)
        except (OSError, ValueError):
            tail = ""
    raise TimeoutError("Expected fixture condition was not observed" + tail)


def owns_listener(process, port, *, wildcard=False):
    """Tie a loopback health response to the exact fixture process."""
    proc = Path("/proc") / str(process.child.pid)
    listeners = set()
    sockets = (("tcp", "00000000"), ("tcp6", "0" * 32)) if wildcard else (("tcp", "0100007F"),)
    for table, address in sockets:
        path = proc / "net" / table
        if not path.is_file():
            continue
        for line in path.read_text().splitlines()[1:]:
            fields = line.split()
            if fields[1] == f"{address}:{port:04X}" and fields[3] == "0A":
                listeners.add(f"socket:[{fields[9]}]")
    return any(str(descriptor.readlink()) in listeners for descriptor in (proc / "fd").iterdir())


class Process:
    def __init__(self, argv, directory, env=None, control=False, cwd=None, quiet_stdout=False):
        self.output = (directory / (uuid.uuid4().hex + ".log")).open("w+")
        self.child = subprocess.Popen(
            argv,
            cwd=cwd or ROOT,
            env={**os.environ, **(env or {})},
            stdin=subprocess.PIPE if control else subprocess.DEVNULL,
            stdout=subprocess.PIPE if control else subprocess.DEVNULL if quiet_stdout else self.output,
            stderr=self.output,
            text=True,
            start_new_session=True,
        )

    def close(self):
        try:
            if self.child.poll() is None:
                try:
                    os.killpg(self.child.pid, signal.SIGTERM)
                except ProcessLookupError:
                    pass
                try:
                    self.child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    try:
                        os.killpg(self.child.pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                    self.child.wait(timeout=5)
        finally:
            for stream in (self.child.stdin, self.child.stdout, self.output):
                if stream is not None:
                    stream.close()


def relay_http(path, method="GET", body=None, token=None, headers=None, timeout=10,
               origin="http://127.0.0.1:18080"):
    """One raw Access directory request; returns (status, headers, bytes).

    The exact ciphertext routes carry raw bytes, so the generic JSON helper is
    not sufficient. Error statuses are returned rather than raised so a case can
    assert the documented terminal code without parsing product logs. ``origin``
    lets a two-node case address a specific node instead of the first listener.
    """
    request = urllib.request.Request(
        origin.rstrip("/") + path,
        data=body,
        method=method,
        headers={
            **({"Authorization": "Bearer " + token} if token else {}),
            **(headers or {}),
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.status, dict(response.headers), response.read()
    except urllib.error.HTTPError as error:
        return error.code, dict(error.headers), error.read()


class RelayDirectory:
    """Client for the node-scoped temporary ciphertext directory.

    It uses the Device bearer path so a case can exercise reserve/upload/finish/
    fetch/delete and their stored scope without reading the Host signing key.
    The origin is the same loopback Access origin the product uses in this
    container; production uses HTTPS.
    """

    def __init__(self, origin="http://127.0.0.1:18080"):
        self.origin = origin.rstrip("/")

    def reserve(
        self,
        token,
        *,
        host_id,
        device_id,
        ciphertext,
        session_id="",
        channel_id="channel-fixture",
        purpose="PAYLOAD_PURPOSE_RESULT",
        part_id="",
        expires_at_ms=None,
        epoch=6,
        owner_node=None,
    ):
        import base64
        import hashlib
        import time

        digest = hashlib.sha256(ciphertext).digest()
        expiry = expires_at_ms if expires_at_ms is not None else int((time.time() + 60) * 1000)
        body = json.dumps(
            {
                "relayVersion": epoch,
                "hostId": host_id,
                "deviceId": device_id,
                "sessionId": session_id,
                "channelId": channel_id,
                "purpose": purpose,
                "partId": part_id,
                "ciphertextBytes": str(len(ciphertext)),
                "sha256": base64.b64encode(digest).decode(),
                "expiresAtUnixMs": str(expiry),
            }
        ).encode()
        headers = {"Content-Type": "application/json"}
        if owner_node is not None:
            headers["WhaleRein-Owner-Node"] = owner_node
        status, response_headers, payload = relay_http(
            "/v1/relay/objects", "POST", body, token, headers, origin=self.origin
        )
        return status, response_headers, payload

    @staticmethod
    def _owner(headers, owner_node):
        return {
            **({"WhaleRein-Owner-Node": owner_node} if owner_node is not None else {}),
            **(headers or {}),
        }

    def upload(self, token, reservation, ciphertext, epoch=6, headers=None, owner_node=None):
        status, response_headers, payload = relay_http(
            reservation["uploadPath"],
            "PUT",
            ciphertext,
            token,
            {
                "Content-Type": "application/octet-stream",
                "WhaleRein-Relay-Epoch": str(epoch),
                **self._owner(headers, owner_node),
            },
            origin=self.origin,
        )
        return status, response_headers, payload

    def finish(self, token, object_id, ciphertext, *, digest=None, declared_bytes=None,
               epoch=6, owner_node=None):
        import base64
        import hashlib

        sha = digest if digest is not None else hashlib.sha256(ciphertext).digest()
        body = json.dumps(
            {
                "relayVersion": epoch,
                "ciphertextBytes": str(
                    len(ciphertext) if declared_bytes is None else declared_bytes
                ),
                "sha256": base64.b64encode(sha).decode(),
            }
        ).encode()
        return relay_http(
            f"/v1/relay/objects/{object_id}/finish",
            "POST",
            body,
            token,
            {
                "Content-Type": "application/json",
                **self._owner(None, owner_node),
            },
            origin=self.origin,
        )

    def fetch(self, token, object_id, epoch=6, owner_node=None):
        return relay_http(
            f"/v1/relay/objects/{object_id}",
            "GET",
            None,
            token,
            {
                "WhaleRein-Relay-Epoch": str(epoch),
                **self._owner(None, owner_node),
            },
            origin=self.origin,
        )

    def delete(self, token, object_id, epoch=6, owner_node=None):
        return relay_http(
            f"/v1/relay/objects/{object_id}",
            "DELETE",
            None,
            token,
            {
                "WhaleRein-Relay-Epoch": str(epoch),
                **self._owner(None, owner_node),
            },
            origin=self.origin,
        )

    def store(self, token, *, ciphertext, purpose="PAYLOAD_PURPOSE_RESULT", **scope):
        """Reserve, upload and finish one complete object; returns reference dict."""
        status, _, payload = self.reserve(
            token, ciphertext=ciphertext, purpose=purpose, **scope
        )
        assert status == 200, payload
        reservation = json.loads(payload)
        status, _, payload = self.upload(token, reservation, ciphertext)
        assert status == 204, payload
        status, _, payload = self.finish(token, reservation["objectId"], ciphertext)
        assert status == 200, payload
        return json.loads(payload)


def http(path, body=None, token=None, *, return_status=False, include_conflict_code=False):
    request = urllib.request.Request(
        "http://127.0.0.1:18080" + path,
        data=json.dumps(body).encode() if body is not None else None,
        headers={
            "Content-Type": "application/json",
            **({"Authorization": "Bearer " + token} if token else {}),
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=3) as response:
            payload = json.load(response)
            return (response.status, payload) if return_status else payload
    except urllib.error.HTTPError as error:
        if error.code == 409 and include_conflict_code:
            return 409, {"code": json.load(error).get("code")}
        raise RuntimeError(f"Access returned HTTP {error.code}") from None


device_keyring = ContextVar("device_keyring", default=None)


class Device:
    """One selected Standalone configuration in a private test keyring."""

    def __init__(self, directory, namespace="client", *, ca_certificate=None):
        if not namespace or Path(namespace).name != namespace or namespace in {".", ".."}:
            raise ValueError("Device fixture namespace must name one directory")
        self.directory = directory
        self.namespace = namespace
        self.config_path = directory / f"{namespace}.toml"
        self.identity = None
        self.extra_env = {}
        self._keyring = device_keyring.get()
        directory.mkdir(parents=True, exist_ok=True)
        if not self.config_path.exists():
            self.configure_tls(ca_certificate)

    @property
    def instance_dir(self):
        return self.directory / self.namespace

    @property
    def data_dir(self):
        """The runtime state directory below the instance manifest."""
        return self.instance_dir / "state"

    def configure_tls(self, ca_certificate):
        """Write the selected fixture TOML with optional Standalone CA trust."""
        data = (
            'version = 1\nservice = "standalone"\n'
            f'data_dir = {json.dumps(self.namespace, ensure_ascii=False)}\n'
        )
        if ca_certificate is not None:
            data += f'standalone_ca_certificate = {json.dumps(str(ca_certificate), ensure_ascii=False)}\n'
        self.config_path.write_text(data, encoding="utf-8")

    def args(self, *commands):
        return [
            str(ROOT / "target/debug/whalerein"),
            "--config", str(self.config_path),
            "--json",
            *commands,
        ]

    def keyring_env(self):
        if self._keyring is None:
            raise RuntimeError("Device requires a private integration keyring")
        return {**os.environ, **self._keyring()}

    def env(self, **overrides):
        return {**self.keyring_env(), **self.extra_env, **overrides}

    def has_secret(self, role):
        from client_environment import fixture_has_secret

        return fixture_has_secret(self, role)

    def invoke(self, *commands, success=True, stdin_text=None, env=None):
        streams = {"stdin": subprocess.DEVNULL} if stdin_text is None else {"input": stdin_text}
        try:
            result = subprocess.run(
                self.args(*commands),
                cwd=ROOT,
                env=self.env(**(env or {})),
                capture_output=True,
                text=True,
                timeout=90,
                check=False,
                **streams,
            )
        except subprocess.TimeoutExpired as error:
            tail = error.stderr or error.stdout or b""
            if isinstance(tail, str):
                tail = tail.encode()
            text = tail[-4000:].decode("utf-8", "replace")
            try:
                reports = __import__("pathlib").Path("/reports")
                if reports.is_dir():
                    import uuid as _uuid
                    (reports / ("cli-failure-" + _uuid.uuid4().hex + ".txt")).write_text(
                        "argv: " + " ".join(self.args(*commands)) + "\n\n" + text,
                        encoding="utf-8",
                    )
            except OSError:
                pass
            raise TimeoutError(
                "CLI operation timed out: " + text[-800:]
            ) from None
        values = [
            json.loads(line) for line in result.stdout.splitlines() if line.strip()
        ]
        assert values and all(v.get("schema") == "whalerein/client/v1" for v in values), (
            "Missing selected-client CLI envelope"
        )
        if not success or result.returncode != 0:
            try:
                reports = Path("/reports")
                if reports.is_dir():
                    import uuid as _uuid
                    (reports / ("cli-envelope-" + _uuid.uuid4().hex + ".txt")).write_text(
                        "argv: " + " ".join(self.args(*commands)) + "\n\n"
                        + result.stdout + "\nSTDERR:\n" + result.stderr,
                        encoding="utf-8",
                    )
            except OSError:
                pass
        if success and result.returncode != 0:
            code = values[-1].get("error", {}).get("code", "unknown")
            try:
                reports = Path("/reports")
                if reports.is_dir():
                    import uuid as _uuid
                    (reports / ("cli-envelope-" + _uuid.uuid4().hex + ".txt")).write_text(
                        "argv: " + " ".join(self.args(*commands)) + "\n\n"
                        + result.stdout + "\nSTDERR:\n" + result.stderr,
                        encoding="utf-8",
                    )
            except OSError:
                pass
            raise FixtureOutcomeError("cli", code)
        return result.returncode, values

    def call(self, *commands, **kwargs):
        return self.invoke(*commands, **kwargs)[1][-1].get("data", {})

    def pair(self, invitation, *options):
        self.identity = self.call(
            "host", "connect", "--invite-stdin", "--yes", *options, stdin_text=invitation
        )
        return self.identity

    def hosts(self):
        return self.call("host", "list")["hosts"]

    def sessions(self, host):
        return self.call("session", "list", "--host", host)["sessions"]

    def send(self, session, message, delivery=None, *, host=None):
        options = ["--delivery", delivery] if delivery else []
        if host is not None:
            options.extend(("--host", host))
        return self.call("session", "send", session, "--detach", *options, "--", message)

    def send_confirmed(self, session, message, delivery=None, *, host=None):
        """Wait for a terminal acceptance from the original detached send."""
        submission = self.send(session, message, delivery=delivery, host=host)
        return self.confirm_detached_delivery(submission, session, message, delivery)

    def settle_detached_delivery(self, code, envelope, session, text, delivery):
        """Read the exact recorded send's terminal effect without waiting for a reply."""
        if code != 0:
            return code, envelope
        submission = envelope["data"]
        operation = submission["operation_id"]
        target = submission["target"]
        assert isinstance(operation, str) and operation.strip() == operation and operation
        deadline = time.monotonic() + 20
        delivery_args = () if delivery is None else ("--delivery", delivery)
        while True:
            submission = envelope["data"]
            assert submission["state"] == "submission"
            assert submission["operation_id"] == operation and submission["target"] == target
            if submission["receipt"]["status"] not in {"received", "host_accepted"}:
                return code, envelope
            remaining = deadline - time.monotonic()
            if remaining < 1:
                raise TimeoutError("Detached delivery did not reach a terminal receipt")
            time.sleep(0.1)
            # Core resolves a saved operation ID and checks the original
            # intent before reading its receipt. Detach avoids waiting for
            # a model reply while the case holds the active run.
            code, envelopes = self.invoke(
                "session", "send", session, "--host", target["host_id"],
                "--detach", *delivery_args, "--operation-id", operation,
                "--timeout", str(int(remaining)),
                "--", text, success=False,
            )
            envelope = envelopes[-1]
            if code != 0:
                return code, envelope

    def confirm_detached_delivery(self, submission, session, text, delivery):
        code, envelope = self.settle_detached_delivery(
            0, {"data": submission}, session, text, delivery
        )
        assert code == 0, "Delivery did not succeed"
        receipt = envelope["data"]["receipt"]
        identity = receipt.get("delivery_id")
        assert receipt["status"] == "succeeded"
        assert isinstance(identity, str) and identity and identity.strip() == identity
        return receipt

    def approvals(self, session):
        return self.call("session", "approval", "list", session)["approvals"]

    def resolve(self, decision, approval):
        return self.call(
            "session", "approval", decision, approval["approval_id"],
            "--digest",
            approval["digest"],
            "--version",
            str(approval["version"]),
        )

    def interrupt(self, session):
        return self.call("session", "interrupt", session)

    def invoke_captured(self, *commands, success=True, stdin_text=None, env=None):
        """Run one CLI command and keep stdout/stderr separate.

        Attachment downloads put progress on stderr and exactly one result
        envelope on stdout; the ordinary invoke helper only reads stdout.
        """
        streams = {"stdin": subprocess.DEVNULL} if stdin_text is None else {"input": stdin_text}
        try:
            result = subprocess.run(
                self.args(*commands),
                cwd=ROOT,
                env=self.env(**(env or {})),
                capture_output=True,
                text=True,
                timeout=120,
                check=False,
                **streams,
            )
        except subprocess.TimeoutExpired:
            raise TimeoutError("CLI operation timed out") from None
        values = [
            json.loads(line) for line in result.stdout.splitlines() if line.strip()
        ]
        assert values and all(v.get("schema") == "whalerein/client/v1" for v in values), (
            "Missing selected-client CLI envelope"
        )
        if success and result.returncode != 0:
            code = values[-1].get("error", {}).get("code", "unknown")
            raise FixtureOutcomeError("cli", code)
        return result.returncode, values, result.stderr

    def history(self, session, *, cache=False, message=None):
        args = ["session", "history", session]
        if cache:
            args.append("--cache")
        if message is not None:
            args.extend(["--message", message])
        return self.call(*args)

    def download(self, reference, destination, session, *, host=None, force=False,
                 name=None, timeout=None, success=True):
        args = ["session", "download", session, reference, "--to", str(destination)]
        if host is not None:
            args.extend(["--host", host])
        if force:
            args.append("--force")
        if name is not None:
            args.extend(["--name", name])
        if timeout is not None:
            args.extend(["--timeout", str(timeout)])
        return self.invoke_captured(*args, success=success)

    def observe_history(self, session, host=None):
        """Wait for the selected watch to finish syncing its committed baseline."""
        scope = ["--host", host] if host is not None else []
        watcher = self.start_watch("session", "watch", session, "--timeout", "20", *scope)
        try:
            return watcher.wait_for_baseline(session, host=host)
        finally:
            watcher.close()

    def cached_recent_history_digest(self, host, session):
        """Check whether a watch changed its cached window without decrypting messages."""
        import sqlite3
        from contextlib import closing
        from hashlib import sha256

        path = self.data_dir / "cache.sqlite3"
        if not path.is_file():
            return None
        with closing(sqlite3.connect(path.absolute().as_uri() + "?mode=ro", uri=True)) as cache:
            row = cache.execute(
                "SELECT payload FROM conversation_recent WHERE host_id=? AND session_id=?",
                (host, session),
            ).fetchone()
        return sha256(row[0]).hexdigest() if row is not None else None

    def cached_history_state(self, host, session):
        """Read committed identity/cursor metadata without decrypting payloads."""
        import sqlite3
        from contextlib import closing

        path = self.data_dir / "cache.sqlite3"
        if not path.is_file():
            return None, ()
        with closing(sqlite3.connect(f"{path.absolute().as_uri()}?mode=ro", uri=True)) as cache:
            row = cache.execute(
                "SELECT cursor FROM conversation_views WHERE host_id=? AND session_id=?",
                (host, session),
            ).fetchone()
            messages = cache.execute(
                "SELECT message_id FROM conversation_messages "
                "WHERE host_id=? AND session_id=? ORDER BY ordinal",
                (host, session),
            ).fetchall()
        return (row[0] if row else None, tuple(row[0] for row in messages))

    def revoke(self):
        return self.call("device", "revoke", "--yes")

    def cli_access_denied(self):
        exit_code, values = self.invoke("host", "list", success=False)
        return exit_code == 4 and values[-1].get("error", {}).get("code") in {
            "revoked", "not_paired", "unauthorized", "forbidden",
        }

    def events(self, session):
        _, values = self.invoke("session", "watch", session, "--timeout", "3")
        return [
            value["data"]["event"]
            for value in values
            if value.get("data", {}).get("event")
        ]

    def send_exit(self, session):
        return self.invoke(
            "session", "send", session, "fixture message", "--detach", success=False
        )[0]

    def sessions_exit(self, host):
        return self.invoke("session", "list", "--host", host, success=False)[0]

    def start_watch(self, *commands, env=None):
        """Start a command whose NDJSON output is observed live."""
        return Watcher(self.args(*commands), self.env(**(env or {})))


class Watcher:
    """A long-running CLI command (tail/wait) whose NDJSON output is read live.

    Cases that need two concurrent viewers or a send racing an approval use
    this instead of one-shot `Device.invoke`, which would serialize the
    observation behind command completion.
    """

    def __init__(self, argv, env):
        self.values = []
        self._lines = queue.Queue()
        self.stderr = []
        self.process = subprocess.Popen(
            argv,
            cwd=ROOT,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        self._threads = [
            threading.Thread(target=self._pump_stdout, daemon=True),
            threading.Thread(target=self._pump_stderr, daemon=True),
        ]
        for thread in self._threads:
            thread.start()

    def _pump_stdout(self):
        for line in self.process.stdout or ():
            try:
                value = json.loads(line)
            except ValueError:
                continue
            self.values.append(value)
            self._lines.put(value)
        self._lines.put(None)

    def _pump_stderr(self):
        for line in self.process.stderr or ():
            self.stderr.append(line)

    def next(self, timeout=10):
        try:
            value = self._lines.get(timeout=timeout)
        except queue.Empty:
            raise TimeoutError("CLI watcher produced no event") from None
        if value is None:
            raise AssertionError(
                "CLI watcher exited before an event: " + "".join(self.stderr)[-500:]
            )
        return value

    def wait(self, predicate, timeout=15):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            remaining = max(0.01, deadline - time.monotonic())
            value = self.next(timeout=remaining)
            if predicate(value):
                return value
        raise TimeoutError("Expected CLI watcher event was not observed")

    def wait_for_baseline(self, session, *, host=None, timeout=20):
        """Wait for the scoped state emitted after the watch baseline."""
        def is_scoped_state(value):
            event = value.get("data", {}).get("event", {})
            target = event.get("session", {})
            return (
                event.get("type") == "state"
                and target.get("session_id") == session
                and bool(target.get("host_id"))
                and (host is None or target.get("host_id") == host)
            )

        return self.wait(is_scoped_state, timeout=timeout)["data"]["event"]

    def wait_exit(self, timeout=15):
        code = self.process.wait(timeout=timeout)
        for reader in self._threads:
            reader.join(timeout=1)
        return code

    def close(self):
        if self.process.poll() is None:
            try:
                os.killpg(self.process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                self.process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                self.process.wait(timeout=5)
        for stream in (self.process.stdout, self.process.stderr):
            if stream is not None:
                stream.close()
