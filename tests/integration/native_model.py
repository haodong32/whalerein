"""Deterministic loopback model for real DSH integration fixtures."""

import http.server
import json
import threading


class Model:
    def __init__(self):
        self.kind = "text"
        self.hold_before_output = False
        self.question_release = threading.Event()
        self.question_release.set()
        self.question_prompt = "Fixture question"
        self.tool_call_id = "native-fixture-call"
        self.question_timeout = None
        self.hold_timeout = 25
        self.calls = 0
        self.bulk_calls = 120
        self.started = threading.Event()
        self.release = threading.Event()
        self.release.set()
        self.settle_release = threading.Event()
        self.settle_release.set()
        self.opening_release = threading.Event()
        self.opening_release.set()
        self.preview_release = threading.Event()
        self.preview_release.set()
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
                    if kind in {"tool", "tool-sensitive", "question", "question-long", "question-held", "question-multiple"} and call == 1:
                        question = kind.startswith("question")
                        if question and not owner.question_release.wait(timeout=20):
                            return
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={
                                "type": "tool_use",
                                "id": owner.tool_call_id,
                                "name": "ask_user_question" if question else "native_fixture",
                                "input": {},
                            },
                        )
                        if question:
                            questions = [{
                                "id": "q1", "question": owner.question_prompt,
                                "options": [{"label": "Yes"}, {"label": "No"}],
                            }]
                            if kind == "question-multiple":
                                questions[0].update(
                                    multi_select=True, options=[{"label": "A"}, {"label": "B"}],
                                )
                                questions.append({
                                    "id": "q2", "question": "Second fixture",
                                    "options": [{"label": "Yes"}, {"label": "No"}],
                                })
                            payload = json.dumps({
                                "questions": questions,
                                "timeout": owner.question_timeout or {"question-long": 3, "question-held": 60}.get(kind, 1),
                            })
                        elif kind == "tool-sensitive":
                            payload = json.dumps({"note": "fork-synthetic-tool-parameter-b4821"})
                        else:
                            payload = "{}"
                        # Large inputs arrive over several model frames. The
                        # source tool still receives one complete argument.
                        block_bytes = 64 * 1024
                        for offset in range(0, len(payload), block_bytes):
                            emit(
                                "content_block_delta",
                                index=0,
                                delta={"type": "input_json_delta", "partial_json": payload[offset:offset + block_bytes]},
                            )
                        reason = "tool_use"
                    else:
                        emit(
                            "content_block_start",
                            index=0,
                            content_block={"type": "text", "text": ""},
                        )
                        opening_gate = owner.opening_release if kind == "staggered-preview" else owner.release
                        if owner.hold_before_output and not opening_gate.wait(timeout=owner.hold_timeout):
                            return
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "text_delta", "text": "native "},
                        )
                        preview_gate = owner.preview_release if kind == "staggered-preview" else owner.release
                        if not preview_gate.wait(timeout=owner.hold_timeout):
                            return
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={"type": "text_delta", "text": "fixture "},
                        )
                        if not owner.release.wait(timeout=owner.hold_timeout):
                            return
                        emit(
                            "content_block_delta",
                            index=0,
                            delta={
                                "type": "text_delta",
                                "text": "x" * 80000 if kind == "large" else "response",
                            },
                        )
                        reason = "end_turn"
                        if not owner.settle_release.wait(timeout=25):
                            return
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

    def plan(self, kind="text", hold=False, bulk_calls=None, question_gated=False,
             hold_before_output=False, *, question_prompt="Fixture question",
             tool_call_id="native-fixture-call", question_timeout=None, hold_timeout=25):
        self.kind = kind
        self.hold_before_output = hold_before_output
        self.hold_timeout = hold_timeout
        self.question_prompt = question_prompt
        self.tool_call_id = tool_call_id
        self.question_timeout = question_timeout
        self.question_release.clear() if question_gated else self.question_release.set()
        self.calls = 0
        self.bulk_calls = 120 if bulk_calls is None else bulk_calls
        self.started.clear()
        if kind == "staggered-preview" and hold_before_output:
            self.opening_release.clear()
        else:
            self.opening_release.set()
        self.preview_release.clear() if kind == "staggered-preview" else self.preview_release.set()
        self.release.clear() if hold else self.release.set()

    def close(self):
        self.settle_release.set()
        self.opening_release.set()
        self.release.set()
        self.preview_release.set()
        self.question_release.set()
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        assert not self.thread.is_alive(), "Local model server did not stop"
