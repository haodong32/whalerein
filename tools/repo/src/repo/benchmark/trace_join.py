"""Join benchmark trace events into timed edges and attribution."""

from __future__ import annotations

from collections import Counter

from .schema import (
    _ACCESS_STAGE,
    _CLI_STAGE,
    ATTRIBUTION_PAIRS,
    EDGE_PAIRS,
    METRIC_CATALOG,
)


def _merge_union(intervals):
    if not intervals:
        return 0.0
    ordered = sorted(intervals)
    total = 0.0
    start, end = ordered[0]
    for next_start, next_end in ordered[1:]:
        if next_start > end:
            total += end - start
            start, end = next_start, next_end
        else:
            end = max(end, next_end)
    total += end - start
    return round(total, 3)


def _event_list(facts):
    events = facts.get("events")
    if events is None:
        events = facts["trace"].get("events")
    return list(events or [])


def _event_key(event, fields):
    data = event["data"]
    return tuple(data.get(field) for field in fields)


def _pair_events(events, start_name, end_name, fields, *, stage=None):
    starts = [event for event in events if event["event"] == start_name]
    ends = [event for event in events if event["event"] == end_name]
    if stage is not None:
        starts = [event for event in starts if event["data"].get("stage") == stage[0]]
        ends = [event for event in ends if event["data"].get("stage") == stage[1]]
    intervals = []
    unresolved = []
    for start in starts:
        key = _event_key(start, fields)
        matches = [event for event in ends if _event_key(event, fields) == key]
        if len(matches) != 1:
            unresolved.append(
                {
                    "key": list(key),
                    "reason": "ambiguous_join" if matches else "missing_boundary",
                }
            )
            continue
        end = matches[0]
        if end["ts"] < start["ts"]:
            unresolved.append({"key": list(key), "reason": "reversed_boundary"})
            continue
        intervals.append(
            {
                "key": list(key),
                "start_ns": start["ts"],
                "end_ns": end["ts"],
                "duration_ms": round((end["ts"] - start["ts"]) / 1_000_000, 6),
                "owners": [start["producer"], end["producer"]],
                "attempt": start["data"].get("attempt") or end["data"].get("attempt"),
            }
        )
    return intervals, unresolved


def _attribution(events, clock, facts):
    mode = facts["run"]["observation_mode"]
    available = clock["verified"] and mode == "trace"
    if not available:
        reason = "clock_unverified" if not clock["verified"] else "mode_" + mode
    else:
        reason = None
    intervals = []
    unresolved = []
    if available and events:
        for name, (start, end, fields) in ATTRIBUTION_PAIRS.items():
            stage = None
            if name == "access_forward_ms":
                stage = _ACCESS_STAGE
            elif name == "cli_terminal_ms":
                stage = _CLI_STAGE
            found, missing = _pair_events(events, start, end, fields, stage=stage)
            for interval in found:
                interval["name"] = name
            intervals.extend(found)
            for item in missing:
                item["name"] = name
            unresolved.extend(missing)
    if available and not events:
        reason = "no_events"
    intervals.sort(key=lambda item: (item["start_ns"], item["end_ns"]))
    summed = sum(item["duration_ms"] for item in intervals)
    merged = _merge_union([(item["start_ns"], item["end_ns"]) for item in intervals])
    cardinality = {
        "events": len(events),
        "streams": len(
            {event["data"].get("stream") for event in events if event["data"].get("stream")}
        ),
        "blocks": len(
            {event["data"].get("block") for event in events if event["data"].get("block")}
        ),
        "requests": len(
            {event["data"].get("request") for event in events if event["data"].get("request")}
        ),
        "watches": len(
            {event["data"].get("watch") for event in events if event["data"].get("watch")}
        ),
    }
    return {
        "available": available,
        "reason": reason,
        "mode": facts["run"]["observation_mode"],
        "transport": _transport_summary(events),
        "cardinality": cardinality,
        "metrics": list(METRIC_CATALOG),
        "intervals": intervals,
        "unresolved": unresolved,
        "summed_ms": round(summed, 6),
        "union_ms": round(merged / 1_000_000, 6) if merged else 0.0,
        "overlap_ms": round(summed - (merged / 1_000_000 if merged else 0.0), 6),
        "critical_path_ms": round(merged / 1_000_000, 6) if merged else 0.0,
        "critical_path_rule": "overlapping intervals are unioned, never summed",
    }


def _stream_attempts(events):
    """Map a stream token to its attempt token from fixture-owned emission.

    Product producers see the stream but not the fixture's attempt name; the
    fixture_emit row is the trusted place that binds the two run-local tokens.
    """
    mapping = {}
    for event in events:
        data = event["data"]
        stream = data.get("stream")
        attempt = data.get("attempt")
        if isinstance(stream, str) and stream and isinstance(attempt, str) and attempt:
            mapping.setdefault(stream, attempt)
    return mapping


def _join_index(events, attempts=()):
    """Run-local joins: stream->attempt, frame->stream, delivery->frame.

    Product facts name the transport frame and the CLI delivery ordinal but do
    not see the fixture's attempt name. The trusted fixture_emit row and the
    Core receipt/delivery rows provide the bridge; neither invents a timestamp.
    """
    stream_attempts = _stream_attempts(events)
    frame_streams = {}
    delivery_frames = {}
    for event in events:
        data = event["data"]
        frame = data.get("frame")
        stream = data.get("stream")
        if isinstance(frame, str) and frame and isinstance(stream, str) and stream:
            frame_streams.setdefault(frame, stream)
        delivery = data.get("delivery")
        if isinstance(delivery, int) and isinstance(frame, str) and frame:
            # Delivery ordinals restart per CLI process; the lifetime is part
            # of the join key.
            delivery_frames.setdefault((event.get("lifetime"), delivery), frame)
    windows = []
    for attempt in attempts:
        observation = attempt.get("observation") or {}
        start, end = observation.get("started_ns"), observation.get("ended_ns")
        if isinstance(start, int) and isinstance(end, int):
            windows.append((attempt["id"], start, end))
    return {
        "stream_attempts": stream_attempts,
        "frame_streams": frame_streams,
        "delivery_frames": delivery_frames,
        "windows": windows,
    }


def _event_attempt(event, index):
    if not isinstance(index, dict):
        index = {
            "stream_attempts": index,
            "frame_streams": {},
            "delivery_frames": {},
            "windows": [],
        }
    data = event["data"]
    attempt = data.get("attempt")
    if isinstance(attempt, str) and attempt:
        return attempt
    stream = data.get("stream")
    if not isinstance(stream, str) or not stream:
        frame = data.get("frame")
        if isinstance(frame, str) and frame:
            stream = index["frame_streams"].get(frame)
        else:
            delivery = data.get("delivery")
            if isinstance(delivery, int):
                frame = index["delivery_frames"].get((event.get("lifetime"), delivery))
                stream = index["frame_streams"].get(frame) if frame else None
    if isinstance(stream, str) and stream:
        mapped = index["stream_attempts"].get(stream)
        if mapped:
            return mapped
    ts = event.get("ts")
    matches = [
        attempt_id
        for attempt_id, start, end in index["windows"]
        if isinstance(ts, int) and start <= ts <= end
    ]
    return matches[0] if len(matches) == 1 else None


def events_observed_by_attempt(events):
    """Group typed facts through the same identity joins used by the timeline."""
    index = _join_index(events)
    result = {}
    for event in events:
        attempt = _event_attempt(event, index)
        if attempt:
            result.setdefault(attempt, set()).add(event["event"])
    return result


def _transport_summary(events):
    """Access broker forwarding facts. They carry no stream/sequence identity,
    so they describe client-bound transport cost without pretending to join a
    preview to one increment."""
    selected = [event for event in events if event["event"] == "access_transport"]
    counts = Counter(
        (
            event["data"].get("role"),
            event["data"].get("direction"),
            event["data"].get("outcome"),
        )
        for event in selected
    )
    return {
        "events": len(selected),
        "connections": len(
            {
                event["data"].get("connection")
                for event in selected
                if event["data"].get("connection")
            }
        ),
        "bytes": sum(
            event["data"].get("bytes", 0)
            for event in selected
            if isinstance(event["data"].get("bytes"), int)
        ),
        "counts": [
            {"role": role, "direction": direction, "outcome": outcome, "count": count}
            for (role, direction, outcome), count in sorted(counts.items())
        ],
        "per_stream_join": "unavailable",
        "reason": "transport carries no stream/sequence identity",
    }


def _pending_evidence(events, attempt_id, cutoff_ns=None, attempts=()):
    index = _join_index(events, attempts)
    relevant = [
        event
        for event in events
        if _event_attempt(event, index) == attempt_id
        and (cutoff_ns is None or event["ts"] <= cutoff_ns)
    ]
    if not relevant:
        return {
            "stage": "unavailable",
            "range": None,
            "owner": None,
            "reason": "no_attempt_events",
        }
    latest = max(relevant, key=lambda event: (event["ts"], event.get("seq", 0)))
    data = latest["data"]
    range_info = None
    if "seq_start" in data or "seq_end" in data:
        range_info = {
            "block": data.get("block"),
            "seq_start": data.get("seq_start"),
            "seq_end": data.get("seq_end"),
        }
    return {
        "stage": latest["event"],
        "range": range_info,
        "owner": latest["producer"],
        "reason": None if data.get("stream") else "no_stream_scope",
    }


def _attempt_attribution(events, attempt_id, attempts=()):
    index = _join_index(events, attempts)
    relevant = [event for event in events if _event_attempt(event, index) == attempt_id]
    relevant.sort(key=lambda event: event["ts"])
    last = relevant[-1] if relevant else None
    return {
        "intervals": [],
        "event_count": len(relevant),
        "last_stage": last["event"] if last else "unavailable",
        "coverage": None,
    }


def _edge_key(event, fields):
    data = event["data"]
    key = []
    for field in fields:
        value = data.get(field)
        if isinstance(value, int):
            key.append(value)
        elif isinstance(value, str) and value:
            key.append(value)
        else:
            return None
    return tuple(key)


def _pair_edge(events, start_name, end_name, fields):
    starts = [event for event in events if event["event"] == start_name]
    ends = [event for event in events if event["event"] == end_name]
    intervals = []
    unresolved = []
    for start in starts:
        key = _edge_key(start, fields)
        if key is None:
            if start_name == "dsh_callback" and start["data"].get("disposition") == "suppressed":
                unresolved.append(
                    {
                        "name": start_name + "->" + end_name,
                        "key": [],
                        "reason": "inapplicable",
                    }
                )
            continue
        matches = [event for event in ends if _edge_key(event, fields) == key]
        if len(matches) != 1:
            reason = "ambiguous_join" if matches else "missing_boundary"
            if start_name == "host_publish" and start["data"].get("outcome") == "dropped":
                reason = "dropped"
            elif start_name == "dsh_callback" and start["data"].get("disposition") == "suppressed":
                reason = "inapplicable"
            unresolved.append(
                {
                    "name": start_name + "->" + end_name,
                    "key": list(key),
                    "reason": reason,
                }
            )
            continue
        end = matches[0]
        if end["ts"] < start["ts"]:
            unresolved.append(
                {
                    "name": start_name + "->" + end_name,
                    "key": list(key),
                    "reason": "reversed_boundary",
                }
            )
            continue
        intervals.append(
            {
                "name": start_name + "->" + end_name,
                "start_ns": start["ts"],
                "end_ns": end["ts"],
                "duration_ms": round((end["ts"] - start["ts"]) / 1_000_000, 6),
                "owners": [start["producer"], end["producer"]],
                "key": list(key),
            }
        )
    return intervals, unresolved


def _pair_handoff_enqueue(events):
    """Join per-frame handoffs to the coalesced Host enqueue that contains them.

    LiveBuffer may merge several adapter frames into one Host batch; the merged
    batch token then legitimately differs from each per-frame handoff batch.
    Containment by stream/block/sequence range is the documented join, and the
    edge runs from the last handoff to the enqueue so the coalescing window is
    counted once.
    """
    handoffs = [event for event in events if event["event"] == "dsh_handoff"]
    enqueues = [event for event in events if event["event"] == "host_enqueue"]
    intervals = []
    unresolved = []
    for enqueue in enqueues:
        data = enqueue["data"]
        required = (
            data.get("stream"),
            data.get("block"),
            data.get("seq_start"),
            data.get("seq_end"),
        )
        if any(value is None or value == "" for value in required):
            continue
        stream, block, start, end = required
        if start == 1 and end == 1:
            # Host reserves sequence 1 for the start frame; it is not a text
            # increment and has no source predecessor to join.
            continue
        members = [
            event
            for event in handoffs
            if event["data"].get("stream") == stream
            and event["data"].get("block") == block
            and isinstance(event["data"].get("seq_start"), int)
            and isinstance(event["data"].get("seq_end"), int)
            and event["data"]["seq_start"] >= start
            and event["data"]["seq_end"] <= end
            and event["ts"] <= enqueue["ts"]
        ]
        if not members:
            unresolved.append(
                {
                    "name": "handoff_to_enqueue_ms",
                    "key": [stream, block, start, end],
                    "reason": "missing_boundary",
                }
            )
            continue
        last = max(members, key=lambda event: event["ts"])
        intervals.append(
            {
                "name": "handoff_to_enqueue_ms",
                "start_ns": last["ts"],
                "end_ns": enqueue["ts"],
                "duration_ms": round((enqueue["ts"] - last["ts"]) / 1_000_000, 6),
                "owners": [last["producer"], enqueue["producer"]],
                "key": [stream, block, start, end],
                "coalesced_frames": len(members),
            }
        )
    return intervals, unresolved


def _pair_receipt_delivery(events):
    """Only preview deliveries name a text increment; terminal/message
    deliveries from the same frame are not missing receipt edges."""
    receipts = [event for event in events if event["event"] == "core_receipt"]
    deliveries = [
        event
        for event in events
        if event["event"] == "core_delivery" and event["data"].get("kind") == "preview"
    ]
    intervals = []
    unresolved = []
    for delivery in deliveries:
        frame = delivery["data"].get("frame")
        if not frame:
            continue
        matches = [
            event
            for event in receipts
            if event["data"].get("frame") == frame and event["ts"] <= delivery["ts"]
        ]
        if not matches:
            unresolved.append(
                {
                    "name": "receipt_to_delivery_ms",
                    "key": [frame],
                    "reason": "missing_boundary",
                }
            )
            continue
        receipt = max(matches, key=lambda event: event["ts"])
        intervals.append(
            {
                "name": "receipt_to_delivery_ms",
                "start_ns": receipt["ts"],
                "end_ns": delivery["ts"],
                "duration_ms": round((delivery["ts"] - receipt["ts"]) / 1_000_000, 6),
                "owners": [receipt["producer"], delivery["producer"]],
                "key": [frame],
            }
        )
    return intervals, unresolved


def _write_observe_edge(events, index):
    writes = [event for event in events if event["event"] == "cli_write"]
    observes = [event for event in events if event["event"] == "fixture_observe"]
    intervals = []
    unresolved = []
    for write in writes:
        attempt = _event_attempt(write, index)
        ordinal = write["data"].get("ordinal")
        if not attempt or not isinstance(ordinal, int):
            continue
        matches = [
            event
            for event in observes
            if _event_attempt(event, index) == attempt
            and event["data"].get("record", event["data"].get("ordinal")) == ordinal
        ]
        if len(matches) != 1:
            unresolved.append(
                {
                    "name": "cli_write->fixture_observe",
                    "key": [attempt, ordinal],
                    "reason": "ambiguous_join" if matches else "missing_boundary",
                }
            )
            continue
        observe = matches[0]
        if observe["ts"] < write["ts"]:
            # The reader can consume the bytes after write(2) but before the
            # CLI's post-flush stamp. Keep the pair and report a zero-length
            # reordered edge instead of losing a real record.
            intervals.append(
                {
                    "name": "write_to_observe_ms",
                    "start_ns": write["ts"],
                    "end_ns": write["ts"],
                    "duration_ms": 0.0,
                    "owners": [write["producer"], observe["producer"]],
                    "key": [attempt, ordinal],
                    "reordered": True,
                }
            )
            continue
        intervals.append(
            {
                "name": "write_to_observe_ms",
                "start_ns": write["ts"],
                "end_ns": observe["ts"],
                "duration_ms": round((observe["ts"] - write["ts"]) / 1_000_000, 6),
                "owners": [write["producer"], observe["producer"]],
                "key": [attempt, ordinal],
            }
        )
    return intervals, unresolved


def _waterfall(events, attempt_id, cutoff_ns=None):
    """One row per Host preview batch with explicit residual time.

    A batch is the unit Host actually publishes, so its source range, frame and
    records are unambiguous. Wall-clock attempt spans contain source cadence and
    are not used; each batch span starts at its first source increment and ends
    at its last observed record. Matched edges are unioned inside that span.
    """
    index = _join_index(events)
    relevant = [
        event
        for event in events
        if _event_attempt(event, index) == attempt_id
        and (cutoff_ns is None or event["ts"] <= cutoff_ns)
    ]
    relevant.sort(key=lambda event: (event["ts"], event.get("seq", 0)))
    enqueues = [event for event in relevant if event["event"] == "host_enqueue"]
    edges = []
    unresolved = []
    batches = []
    total_ns = 0
    matched_ns = 0
    for enqueue in enqueues:
        data = enqueue["data"]
        stream = data.get("stream")
        start_seq = data.get("seq_start")
        end_seq = data.get("seq_end")
        batch = data.get("batch")
        if not stream or start_seq is None or end_seq is None:
            continue
        emits = [
            event
            for event in relevant
            if event["event"] == "fixture_emit"
            and event["data"].get("stream") == stream
            and isinstance(event["data"].get("seq_start"), int)
            and start_seq <= event["data"]["seq_start"] <= end_seq
        ]
        if not emits:
            continue
        start_ns = min(event["ts"] for event in emits)
        deliveries = [
            event
            for event in relevant
            if event["event"] == "core_delivery"
            and event["data"].get("stream") == stream
            and event["data"].get("seq_start") is not None
            and start_seq <= event["data"]["seq_start"] <= end_seq
        ]
        writes = []
        observes = []
        for delivery in deliveries:
            ordinal = delivery["data"].get("delivery")
            for write in relevant:
                if write["event"] == "cli_write" and write["data"].get("delivery") == ordinal:
                    writes.append(write)
                    for observe in relevant:
                        if observe["event"] == "fixture_observe" and observe["data"].get(
                            "record", observe["data"].get("ordinal")
                        ) == write["data"].get("ordinal"):
                            observes.append(observe)
        endpoints = [event["ts"] for event in (*writes, *observes)]
        if not endpoints:
            continue
        end_ns = max(endpoints)
        # Keep source/adapter events from the batch range, but never let a
        # neighbouring batch's publish/receipt/delivery leak into this window.
        window = [
            event
            for event in relevant
            if start_ns <= event["ts"] <= end_ns
            and (
                event["event"]
                not in (
                    "host_enqueue",
                    "host_dequeue",
                    "host_publish",
                    "core_receipt",
                    "core_delivery",
                )
                or event["data"].get("batch") == batch
            )
        ]
        matched = []
        for name, start_name, end_name, fields in EDGE_PAIRS:
            if name == "handoff_to_enqueue_ms":
                found, missing = _pair_handoff_enqueue(window)
            elif name == "receipt_to_delivery_ms":
                found, missing = _pair_receipt_delivery(window)
            else:
                found, missing = _pair_edge(window, start_name, end_name, fields)
            for interval in found:
                interval["name"] = name
                interval["batch"] = batch
            matched.extend(found)
            for item in missing:
                item["name"] = name
                unresolved.append(item)
        found, missing = _write_observe_edge(window, index)
        for interval in found:
            interval["batch"] = batch
        matched.extend(found)
        unresolved.extend(missing)
        covered = _merge_union([(edge["start_ns"], edge["end_ns"]) for edge in matched])
        edges.extend(matched)
        total_ns += end_ns - start_ns
        matched_ns += covered
        batches.append(
            {
                "batch": batch,
                "start_ns": start_ns,
                "end_ns": end_ns,
                "total_ms": round((end_ns - start_ns) / 1_000_000, 6),
                "matched_ms": round(covered / 1_000_000, 6),
                "residual_ms": round(max(0, end_ns - start_ns - covered) / 1_000_000, 6),
                "records": len(observes),
            }
        )
    residual = round(max(0, total_ns - matched_ns) / 1_000_000, 6)
    last = max(edges, key=lambda edge: edge["end_ns"]) if edges else None
    return {
        "attempt": attempt_id,
        "batches": batches,
        "edges": edges,
        "unresolved": unresolved,
        "total_ms": round(total_ns / 1_000_000, 6),
        "matched_ms": round(matched_ns / 1_000_000, 6),
        "residual_ms": residual,
        "last_evidenced_edge": last["name"] if last else "unavailable",
        "complete": (
            bool(batches)
            and not [
                item for item in unresolved if item["reason"] not in ("inapplicable", "dropped")
            ]
            and residual <= 0.001
        ),
    }
