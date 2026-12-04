"""Derive benchmark attempt outcomes, timings, and workload summaries."""

from __future__ import annotations

from collections import Counter
from itertools import accumulate

from . import analysis
from .quality import (
    _attempt_coverage,
)
from .schema import (
    ARMS,
    BURST_WINDOW_MS,
    PAIR_STREAMING_METRICS,
    STREAMING_METRICS,
    _per_arm_p95,
    sample_entry,
    slot_phase_status,
    source_sizes,
)
from .trace_join import (
    _attempt_attribution,
    _merge_union,
    _pending_evidence,
    _waterfall,
)


def _derive_attempt(raw, slot, *, scenario, clock_verified, events, attempts=()):
    if raw is None:
        return _empty_attempt(slot, implicit=True)
    status = raw["status"]
    observation = raw["observation"]
    started = observation.get("started_ms")
    ended = observation.get("ended_ms")
    cutoff = observation.get("cutoff_ms")
    deadline = scenario["deadline_ms"]
    window = scenario["observation_window_ms"]
    if started is None:
        return _empty_attempt(slot, raw=raw)
    if cutoff is None:
        cutoff = min(deadline, ended if ended is not None else deadline)
    snapshot = _stream_snapshot(raw, cutoff)
    first_text_ms = _first_text(raw["outputs"], ended)
    integrity = _terminal_integrity(raw["outputs"], ended, cutoff, window)
    deadline_visible = integrity["terminal_ms"] is not None
    outcome, failure_class = _classify(
        raw,
        snapshot,
        first_text_ms,
        integrity,
        started=started,
        ended=ended,
        cutoff=cutoff,
        deadline=deadline,
    )
    correct = outcome == "completed" and deadline_visible and integrity["verdict"] == "pass"
    cutoff_ns = observation.get("cutoff_ns")
    evidence = _pending_evidence(events, raw["id"], cutoff_ns, attempts)
    attribution = _attempt_attribution(events, raw["id"], attempts)
    return {
        "id": raw["id"],
        "slot": slot["slot"],
        "phase": slot["phase"],
        "arm": slot["arm"],
        "pair_id": slot["pair"],
        "status": status,
        "implicit": False,
        "outcome": outcome,
        "failure_class": failure_class,
        "first_text_ms": first_text_ms,
        "terminal_ms": integrity["terminal_ms"],
        "final_ms": integrity["terminal_ms"],
        "late_terminal_ms": integrity.get("late_terminal_ms"),
        "visible_bytes": snapshot["visible_bytes"],
        "historical_visible_bytes": snapshot["historical_visible_bytes"],
        "emitted_bytes": snapshot["emitted_bytes"],
        "pending_bytes": snapshot["pending_bytes"],
        "peak_backlog_bytes": snapshot["peak_backlog_bytes"],
        "longest_pending_stall_ms": snapshot["longest_pending_stall_ms"],
        "since_last_advance_ms": snapshot["since_last_advance_ms"],
        "last_advance_ms": snapshot["last_advance_ms"],
        "snapshot_state": snapshot["state"],
        "deadline_visible": deadline_visible,
        "terminal_integrity": integrity["verdict"],
        "terminal_integrity_reason": integrity["reason"],
        "terminal_window_ms": window,
        "observed_through_ms": ended,
        "observed_first_text_ms": first_text_ms,
        "correct_by_deadline": correct,
        "clock_verified": clock_verified and raw.get("status") != "not_started",
        "last_evidenced_stage": evidence["stage"],
        "last_evidenced_owner": evidence.get("owner"),
        "pending_range": evidence["range"],
        "pending_evidence_reason": evidence.get("reason"),
        "attribution": attribution,
        "waterfall": _waterfall(events, raw["id"], cutoff_ns),
        "reads": _derive_reads(raw.get("reads", [])),
        "trace_coverage": _attempt_coverage(raw.get("trace", {})),
        "_raw": raw,
        "_outputs": raw["outputs"],
        "_source_times": raw["source"]["times_ms"],
        "_recovery": raw.get("recovery"),
    }


def _empty_attempt(slot, *, raw=None, implicit=False):
    return {
        "id": raw["id"] if raw else f"slot-{slot['slot']}",
        "slot": slot["slot"],
        "phase": slot["phase"],
        "arm": slot["arm"],
        "pair_id": slot["pair"],
        "status": raw["status"] if raw else "not_started",
        "implicit": implicit,
        "outcome": "not_started",
        "failure_class": None,
        "first_text_ms": None,
        "terminal_ms": None,
        "final_ms": None,
        "late_terminal_ms": None,
        "visible_bytes": None,
        "historical_visible_bytes": None,
        "emitted_bytes": None,
        "pending_bytes": None,
        "peak_backlog_bytes": None,
        "longest_pending_stall_ms": None,
        "since_last_advance_ms": None,
        "last_advance_ms": None,
        "snapshot_state": "inapplicable",
        "deadline_visible": False,
        "terminal_integrity": "missing",
        "terminal_integrity_reason": "attempt_not_started",
        "terminal_window_ms": None,
        "observed_through_ms": None,
        "observed_first_text_ms": None,
        "correct_by_deadline": False,
        "clock_verified": False,
        "last_evidenced_stage": "unavailable",
        "last_evidenced_owner": None,
        "pending_range": None,
        "pending_evidence_reason": "attempt_not_started",
        "attribution": {"intervals": [], "last_stage": "unavailable"},
        "reads": [],
        "trace_coverage": {},
    }


def _stream_snapshot(raw, limit):
    source = raw["source"]
    outputs = raw["outputs"]
    cutoff = limit
    if cutoff is None:
        return _snapshot_result(None, None, None, None, None, None, None, None, "unknown")
    times = source["times_ms"]
    sizes = source["sizes"]
    emissions = list(zip(times, sizes, strict=True))
    timeline = []
    for at_ms, size in emissions:
        if at_ms <= cutoff:
            timeline.append((at_ms, 0, "emit", size, None))
    for event in outputs:
        if event["at_ms"] <= cutoff:
            timeline.append((event["at_ms"], 1, "output", 0, event))
    timeline.sort(key=lambda item: (item[0], item[1], item[4]["ordinal"] if item[4] else 0))
    hidden = 0
    emitted = 0
    states = {}
    historical = 0
    last_advance = None
    first_text = None
    backlog = 0
    peak = 0
    stalled_since = None
    longest = None
    for at_ms, _, kind, size, event in timeline:
        if kind == "emit":
            emitted += size
        elif event["kind"] == "hidden":
            hidden += event["bytes"]
        elif event["kind"] == "reset":
            block = event.get("block") or "__stream__"
            states[block] = 0
        elif event["kind"] in ("preview", "replace", "terminal") and event["correct"]:
            block = event.get("block") or "__stream__"
            before = sum(states.values())
            states[block] = event["prefix_bytes"]
            after = sum(states.values())
            if after > before:
                last_advance = at_ms
                if stalled_since is not None:
                    longest = max(longest or 0, at_ms - stalled_since)
                    stalled_since = None
            if after > historical:
                historical = after
            if after > 0 and first_text is None:
                first_text = at_ms
        effective_emitted = max(0, emitted - hidden)
        backlog = max(0, effective_emitted - sum(states.values()))
        peak = max(peak, backlog)
        if backlog > 0 and stalled_since is None:
            stalled_since = at_ms
        if backlog > 0 and stalled_since is not None:
            longest = max(longest or 0, at_ms - stalled_since)
    effective_emitted = max(0, emitted - hidden)
    visible_total = sum(states.values())
    backlog = max(0, effective_emitted - visible_total)
    peak = max(peak, backlog)
    if stalled_since is not None and backlog > 0:
        longest = max(longest or 0, cutoff - stalled_since)
    state = "measured"
    if effective_emitted == 0 and visible_total == 0:
        state = "inapplicable" if not times else "not_yet_visible"
    elif effective_emitted == 0:
        state = "unknown"
    elif visible_total == 0:
        state = "not_yet_visible"
    return _snapshot_result(
        visible_total,
        historical,
        effective_emitted,
        backlog,
        peak,
        longest,
        cutoff - last_advance if last_advance is not None else None,
        last_advance,
        state,
    )


def _snapshot_result(
    visible,
    historical,
    emitted,
    pending,
    peak,
    longest,
    since,
    last_advance,
    state,
):
    return {
        "visible_bytes": visible,
        "historical_visible_bytes": historical,
        "emitted_bytes": emitted,
        "pending_bytes": pending,
        "peak_backlog_bytes": peak,
        "longest_pending_stall_ms": None if longest is None else round(longest, 3),
        "since_last_advance_ms": None if since is None else round(since, 3),
        "last_advance_ms": last_advance,
        "state": state,
    }


def _first_text(outputs, ended):
    if ended is None:
        return None
    for event in outputs:
        if event["at_ms"] > ended:
            break
        if (
            event["kind"] in ("preview", "replace", "terminal")
            and event["correct"]
            and event["prefix_bytes"] > 0
        ):
            return event["at_ms"]
    return None


def _terminal_integrity(outputs, ended, cutoff, window):
    result = {
        "verdict": "unverified",
        "reason": None,
        "terminal_ms": None,
        "late_terminal_ms": None,
        "observed_through_ms": ended,
        "window_ms": window,
    }
    if ended is None:
        result["verdict"] = "missing"
        result["reason"] = "attempt_not_started"
        return result
    terminals = [
        event
        for event in outputs
        if event["kind"] == "terminal" and event["correct"] and event["at_ms"] <= ended
    ]
    bad_terminal = [
        event
        for event in outputs
        if event["kind"] == "terminal" and not event["correct"] and event["at_ms"] <= ended
    ]
    if not terminals:
        horizon = (cutoff or 0) + window
        result["verdict"] = "missing" if ended >= horizon else "unverified"
        result["reason"] = (
            "no_terminal_within_horizon" if ended >= horizon else "horizon_incomplete"
        )
        if bad_terminal:
            result["reason"] = "incorrect_terminal"
        return result
    first = terminals[0]
    if first["at_ms"] <= cutoff:
        result["terminal_ms"] = first["at_ms"]
    else:
        result["late_terminal_ms"] = first["at_ms"]
    window_end = first["at_ms"] + window
    violations = []
    for event in outputs:
        if event is first or event["at_ms"] > ended:
            continue
        after = (event["at_ms"], event["ordinal"]) > (first["at_ms"], first["ordinal"])
        if not after:
            continue
        if event["at_ms"] > window_end:
            continue
        if event["kind"] in ("preview", "replace", "reset", "terminal", "duplicate"):
            violations.append(event)
    if bad_terminal and (bad_terminal[0]["at_ms"], bad_terminal[0]["ordinal"]) > (
        first["at_ms"],
        first["ordinal"],
    ):
        violations.append(bad_terminal[0])
    if violations:
        kinds = {event["kind"] for event in violations}
        result["verdict"] = "fail"
        result["reason"] = (
            "duplicate_terminal" if kinds & {"terminal", "duplicate"} else "post_terminal_output"
        )
        return result
    if ended >= window_end:
        result["verdict"] = "pass"
        result["reason"] = "complete_integrity_window"
    else:
        result["verdict"] = "unverified"
        result["reason"] = "window_incomplete"
    return result


def _classify(raw, snapshot, first_text, integrity, *, started, ended, cutoff, deadline):
    status = raw["status"]
    attribution = raw["failure"].get("attribution")
    if status in ("planned", "not_started"):
        return "not_started", None
    if status == "setup_failed":
        return "setup_failed", attribution or "unknown"
    if status == "interrupted":
        return "interrupted", attribution or "unknown"
    if attribution == "product":
        return "product_error", "product"
    if integrity.get("terminal_ms") is not None:
        if integrity["verdict"] == "fail":
            if integrity["reason"] == "duplicate_terminal":
                return "duplicate_final", attribution or "unknown"
            return "incorrect_content", attribution or "unknown"
        if integrity["verdict"] == "unverified":
            return "interrupted", attribution or "unknown"
        return "completed", None
    if integrity.get("late_terminal_ms") is not None:
        return "late_reply", attribution or "unknown"
    if ended is not None and cutoff is not None and ended < cutoff:
        return "interrupted", attribution or "unknown"
    # An incorrect terminal that was not visible by the deadline is still an
    # incorrect product result rather than a timeout.
    if any(
        event["kind"] == "terminal"
        and not event["correct"]
        and event["at_ms"] <= (ended if ended is not None else cutoff)
        for event in raw["outputs"]
    ):
        return "incorrect_content", attribution or "unknown"
    visible_before = _first_text(raw["outputs"], cutoff)
    if visible_before is not None:
        return "timeout_after_text", attribution or "unknown"
    if snapshot["emitted_bytes"]:
        return "timeout_before_text", attribution or "unknown"
    return "product_error", attribution or "unknown"


def _populations(attempts, measured):
    def bucket(items):
        return {
            "total": len(items),
            "warmup": sum(item["phase"] == "warmup" for item in items),
            "measured": sum(item["phase"] == "measured" for item in items),
        }

    started = [item for item in attempts if slot_phase_status(item["status"]) >= 1]
    entered = [item for item in attempts if slot_phase_status(item["status"]) >= 2]
    finished = [item for item in attempts if item["status"] == "finished"]
    correct = [item for item in measured if item["correct_by_deadline"]]
    measured_entered = [item for item in entered if item["phase"] == "measured"]
    denominator = len(measured)
    return {
        "planned": bucket(attempts),
        "started": bucket(started),
        "measurement_entered": bucket(entered),
        "finished": bucket(finished),
        "on_time_correct": bucket(correct),
        "denominators": {
            "on_time_correct_over_planned": (len(correct) / denominator if denominator else None),
            "on_time_correct_over_measurement_entered": (
                len(correct) / len(measured_entered) if measured_entered else None
            ),
        },
        "setup_failures": dict(
            sorted(
                Counter(
                    item["failure_class"] or "unknown"
                    for item in measured
                    if item["outcome"] == "setup_failed"
                ).items()
            )
        ),
        "not_started": sum(item["outcome"] == "not_started" for item in measured),
        "interrupted": sum(item["outcome"] == "interrupted" for item in measured),
    }


def _latency(measured, facts):
    first = sorted(
        float(item["first_text_ms"]) for item in measured if item["first_text_ms"] is not None
    )
    final = sorted(
        float(item["terminal_ms"])
        for item in measured
        if item["outcome"] == "completed" and item["terminal_ms"] is not None
    )
    samples = {"first_text_ms": sample_entry(first), "final_ms": sample_entry(final)}
    result = {
        "samples": samples,
        "analysis": analysis.run_checks(
            {
                "outcomes": _outcomes_for_analysis(measured),
                "latency": {"samples": samples},
            }
        ),
    }
    if facts["run"]["configuration"]["workflow"] == "mixed-load":
        arms = {}
        for arm in ARMS:
            selected = [item for item in measured if item["arm"] == arm]
            arms[arm] = {
                "measured": len(selected),
                "samples": {
                    "first_text_ms": sample_entry(
                        sorted(
                            float(item["first_text_ms"])
                            for item in selected
                            if item["first_text_ms"] is not None
                        )
                    ),
                    "final_ms": sample_entry(
                        sorted(
                            float(item["terminal_ms"])
                            for item in selected
                            if item["outcome"] == "completed" and item["terminal_ms"] is not None
                        )
                    ),
                },
            }
        result["arms"] = arms
        if _per_arm_p95(facts["run"]["configuration"]):
            result["per_arm_p95"] = {
                arm: (entry["samples"]["first_text_ms"]["quantiles"].get("p95")) is not None
                for arm, entry in arms.items()
            }
    return result


def _outcomes_for_analysis(measured):
    by_outcome = Counter(item["outcome"] for item in measured)
    return {
        "measured": len(measured),
        "correct_by_deadline": by_outcome.get("completed", 0),
        "success_share": (by_outcome.get("completed", 0) / len(measured) if measured else None),
    }


def _segment_values(attempt, sizes):
    """Times from each emitted increment to the prefix that first covers it."""
    times = attempt.get("_source_times") or []
    values = []
    cumulative = list(accumulate(sizes))
    for end_bytes, emitted_at in zip(cumulative, times, strict=False):
        for event in attempt["_outputs"]:
            if (
                event["kind"] in ("preview", "replace", "terminal")
                and event["correct"]
                and event["prefix_bytes"] >= end_bytes
            ):
                values.append(round(event["at_ms"] - emitted_at, 3))
                break
    return values


def _streaming(measured, scenario):
    sizes = source_sizes(scenario)
    final_bytes = max(1, sum(sizes))
    rows = []
    for item in measured:
        outputs = item.get("_outputs")
        times = item.get("_source_times")
        if not outputs or times is None:
            continue
        segments = _segment_values({"_outputs": outputs, "_source_times": times}, sizes)
        rows.append(
            {
                "max_display_delay_ms": max(segments) if segments else None,
                "longest_pending_stall_ms": item["longest_pending_stall_ms"],
                "peak_backlog_bytes": item["peak_backlog_bytes"],
                "pending_bytes_at_cutoff": item["pending_bytes"],
                "largest_output_share": max(event["bytes"] for event in outputs) / final_bytes,
                "final_output_share": outputs[-1]["bytes"] / final_bytes,
                "largest_burst_share": _largest_burst(outputs, BURST_WINDOW_MS) / final_bytes,
                "zero_preview": len(outputs) == 1,
            }
        )
    result = {}
    for metric in (*STREAMING_METRICS, "largest_output_share", "final_output_share"):
        values = sorted(float(row[metric]) for row in rows if row.get(metric) is not None)
        result[metric] = sample_entry(values)
    result["largest_burst_share"] = sample_entry(
        sorted(float(row["largest_burst_share"]) for row in rows)
    )
    result["zero_preview"] = sum(row["zero_preview"] for row in rows)
    result["attempts"] = len(rows)
    return result


def _diagnostics(measured, scenario):
    sizes = source_sizes(scenario)
    values = []
    for item in measured:
        if "_outputs" not in item:
            continue
        attempt = {"_outputs": item["_outputs"], "_source_times": item["_source_times"]}
        values.extend(_segment_values(attempt, sizes))
    return {"segment_display_delay_ms": sample_entry(sorted(values))}


def _largest_burst(outputs, window_ms):
    first = total = largest = 0
    for event in outputs:
        while first < len(outputs) and event["at_ms"] - outputs[first]["at_ms"] >= window_ms:
            total -= outputs[first]["bytes"]
            first += 1
        total += event["bytes"]
        largest = max(largest, total)
    return largest


def largest_burst(outputs, window_ms):
    return _largest_burst(outputs, window_ms)


def _workflow(attempts, measured, facts):
    workflow = facts["run"]["configuration"]["workflow"]
    if workflow == "recovery":
        return _recovery_summary(measured)
    if workflow == "mixed-load":
        return _mixed_summary(attempts, measured, facts)
    return {}


def _recovery_summary(measured):
    catch_ups = []
    counts = Counter()
    for item in measured:
        recovery = item.get("_recovery")
        if recovery is None:
            counts["unassessable"] += 1
            continue
        restored = recovery["restored_ms"]
        milestones = recovery["milestones"]
        caught = milestones.get("caught_up")
        timeout = milestones.get("timeout")
        first_update = milestones.get("first_update")
        if (
            first_update
            and first_update.get("at_ms") is not None
            and first_update["at_ms"] <= restored
            and not caught
        ):
            counts["already_current"] += 1
            continue
        if caught and caught.get("state") == "observed":
            catch_ups.append(round(caught["at_ms"] - restored, 3))
            counts["assessable"] += 1
            if caught.get("via") == "terminal":
                counts["terminal_first"] += 1
            elif caught.get("via") in ("preview", "history"):
                counts["other_first"] += 1
            else:
                counts["unknown_path"] += 1
        elif timeout and timeout.get("state") == "observed":
            counts["assessable"] += 1
            counts["verified_timeouts"] += 1
        elif caught is None and timeout is None:
            counts["unassessable"] += 1
        else:
            counts["unassessable"] += 1
    assessable = counts["assessable"]
    return {
        "catch_up_ms": sample_entry(sorted(catch_ups)),
        "assessable": assessable,
        "terminal_first": counts["terminal_first"],
        "terminal_first_share": (counts["terminal_first"] / assessable if assessable else None),
        "verified_timeouts": counts["verified_timeouts"],
        "already_current": counts["already_current"],
        "never_restored": counts["never_restored"],
        "unassessable": counts["unassessable"],
        "other_first": counts["other_first"],
        "unknown_path": counts["unknown_path"],
    }


def _watcher_interval(item, scenario):
    raw = item.get("_raw")
    if raw is None or not raw["source"]["times_ms"]:
        return None
    start = raw["source"]["times_ms"][0]
    end = item["terminal_ms"] if item["deadline_visible"] else scenario["deadline_ms"]
    end = min(end if end is not None else scenario["deadline_ms"], scenario["deadline_ms"])
    return (start, end)


def _mixed_summary(attempts, measured, facts):
    scenario = facts["scenario"]
    workload = scenario["workload"]
    controls = workload.get("controls") or {}
    exposure_decl = workload.get("exposure") or controls.get("exposure") or {}
    required_exposure = exposure_decl.get("required_ms")
    rows = [item for item in measured if item["arm"] in ARMS]
    watch_interval = {}
    for item in rows:
        watch_interval[item["pair_id"]] = _watcher_interval(item, scenario)
    exposure = {
        "required_exposure_ms": required_exposure,
        "scheduled_reads": 0,
        "started_reads": 0,
        "completed_reads": 0,
        "overlapping_reads": 0,
        "unknown_reads": 0,
        "summed_overlap_ms": 0.0,
        "union_ms": 0.0,
        "sufficient": False,
        "reason": None,
        "attempts": [],
    }
    for item in rows:
        reads = item["reads"]
        interval = watch_interval.get(item["pair_id"])
        overlaps = []
        for read in reads:
            exposure["scheduled_reads"] += 1
            if read["started_ms"] is None:
                exposure["unknown_reads"] += 1
                continue
            exposure["started_reads"] += 1
            if read["outcome"] == "completed":
                exposure["completed_reads"] += 1
            if interval is None:
                exposure["unknown_reads"] += 1
                continue
            if read["finished_ms"] is None:
                exposure["unknown_reads"] += 1
                continue
            clipped_start = max(read["started_ms"], interval[0])
            clipped_end = min(read["finished_ms"], interval[1])
            overlap = max(0.0, clipped_end - clipped_start)
            if overlap > 0:
                exposure["overlapping_reads"] += 1
                overlaps.append((clipped_start, clipped_end))
            exposure["summed_overlap_ms"] += overlap
        union = _merge_union(overlaps)
        exposure["union_ms"] += union
        exposure["attempts"].append(
            {
                "id": item["id"],
                "pair_id": item["pair_id"],
                "arm": item["arm"],
                "scheduled_reads": len(reads),
                "overlapping_reads": sum(
                    1
                    for read in reads
                    if read["started_ms"] is not None
                    and read["finished_ms"] is not None
                    and interval is not None
                    and max(
                        0.0,
                        min(read["finished_ms"], interval[1])
                        - max(read["started_ms"], interval[0]),
                    )
                    > 0
                ),
                "union_ms": union,
            }
        )
    exposure["summed_overlap_ms"] = round(exposure["summed_overlap_ms"], 3)
    exposure["union_ms"] = round(exposure["union_ms"], 3)
    required_ok = all(
        entry["overlapping_reads"] > 0
        and (required_exposure is None or entry["union_ms"] >= required_exposure)
        for entry in exposure["attempts"]
        if entry["scheduled_reads"]
    )
    if not rows:
        exposure["reason"] = "no_mixed_attempts"
    elif exposure["overlapping_reads"] == 0:
        exposure["reason"] = "zero_overlap"
    elif exposure["unknown_reads"]:
        exposure["reason"] = "unknown_overlap"
    elif not required_ok:
        exposure["reason"] = "insufficient_exposure"
    else:
        exposure["sufficient"] = True
        exposure["reason"] = None
    pairs = _pairs(rows, scenario)
    read_buckets = _read_buckets(rows)
    return {
        "pairs": pairs,
        "pair_counts": {
            "pairs": len(pairs),
            "idle_first": sum(pair["order"] == ["idle", "bulk"] for pair in pairs),
            "bulk_first": sum(pair["order"] == ["bulk", "idle"] for pair in pairs),
        },
        "deltas": _pair_deltas(pairs),
        "exposure": exposure,
        "reads": read_buckets,
        "bulk_read_gate": analysis.bulk_read_gate(read_buckets["bulk"]),
    }


def _pairs(rows, scenario):
    groups = {}
    for item in rows:
        groups.setdefault(item["pair_id"], []).append(item)
    result = []
    for pair_id in sorted(groups):
        members = groups[pair_id]
        by_arm = {item["arm"]: item for item in members}
        idle, bulk = by_arm.get("idle"), by_arm.get("bulk")
        order = sorted(members, key=lambda item: item["slot"])
        values = None
        reason = None
        if idle is None or bulk is None:
            reason = "incomplete_pair"
        elif idle["outcome"] != "completed" or bulk["outcome"] != "completed":
            reason = "incomplete_outcome"
        else:
            values = {
                "idle": _pair_values(idle, scenario),
                "bulk": _pair_values(bulk, scenario),
            }
        result.append(
            {
                "pair_id": pair_id,
                "order": [item["arm"] for item in order],
                "idle_outcome": idle["outcome"] if idle else None,
                "bulk_outcome": bulk["outcome"] if bulk else None,
                "values": values,
                "deltas": _pair_delta_values(values),
                "reason": reason,
            }
        )
    return result


def _pair_delta_values(values):
    """Signed bulk-minus-idle deltas; a missing arm value stays unknown."""
    deltas = {}
    for metric in PAIR_STREAMING_METRICS:
        if not values:
            deltas[metric] = None
            continue
        idle = values["idle"].get(metric)
        bulk = values["bulk"].get(metric)
        deltas[metric] = round(bulk - idle, 6) if idle is not None and bulk is not None else None
    return deltas


def _pair_values(item, scenario):
    sizes = source_sizes(scenario)
    outputs = item["_outputs"]
    values = {
        "max_display_delay_ms": max(
            _segment_values({"_outputs": outputs, "_source_times": item["_source_times"]}, sizes),
            default=None,
        ),
        "longest_pending_stall_ms": item["longest_pending_stall_ms"],
        "largest_output_share": max(event["bytes"] for event in outputs) / max(1, sum(sizes)),
        "final_output_share": outputs[-1]["bytes"] / max(1, sum(sizes)),
    }
    values["max_display_delay_ms"] = (
        None if values["max_display_delay_ms"] is None else values["max_display_delay_ms"]
    )
    return values


def _pair_deltas(pairs):
    result = {"by_order": {"idle_first": {}, "bulk_first": {}}, "pooled": {}}
    for metric in PAIR_STREAMING_METRICS:
        idle_first = [
            pair["deltas"][metric]
            for pair in pairs
            if pair["deltas"][metric] is not None and pair["order"] == ["idle", "bulk"]
        ]
        bulk_first = [
            pair["deltas"][metric]
            for pair in pairs
            if pair["deltas"][metric] is not None and pair["order"] == ["bulk", "idle"]
        ]
        pooled = idle_first + bulk_first
        result["by_order"]["idle_first"][metric] = _delta_entry(idle_first)
        result["by_order"]["bulk_first"][metric] = _delta_entry(bulk_first)
        result["pooled"][metric] = _delta_entry(pooled)
    return result


def _delta_entry(values):
    return {
        "count": len(values),
        "mean": analysis.mean(values),
        "values": values,
    }


def _read_buckets(rows):
    buckets = {}
    for arm in ARMS:
        selected = [read for item in rows if item["arm"] == arm for read in item["reads"]]
        completed = [read for read in selected if read["outcome"] == "completed"]
        by_op = Counter(read["op"] for read in selected)
        errors = Counter(read["error_code"] for read in selected if read.get("error_code"))
        buckets[arm] = {
            "expected_reads": len(selected),
            "successful_reads": len(completed),
            "bytes_expected": sum(read["bytes_expected"] for read in selected),
            "bytes_verified": sum(read["bytes_verified"] for read in completed),
            "errors": dict(sorted(errors.items())),
            "ops": dict(sorted(by_op.items())),
            "pages": sum(read["pages"] for read in completed),
            "physical_bytes": sum(read["physical_bytes"] for read in selected),
            "verified": sum(read["verified"] for read in completed),
        }
    return buckets


def _derive_reads(reads):
    result = []
    for read in reads:
        result.append(
            {
                "id": read["id"],
                "op": read["op"],
                "scheduled_at_ms": read["scheduled_at_ms"],
                "started_ms": read["started_at_ms"],
                "finished_ms": read["finished_at_ms"],
                "deadline_ms": read["deadline_ms"],
                "pages": read["pages"],
                "messages": read["messages"],
                "bytes_expected": read["bytes_expected"],
                "bytes_verified": read["bytes_verified"],
                "physical_bytes": read["physical_bytes"],
                "route": read["route"],
                "outcome": read["outcome"],
                "verified": read["verified"],
                "token_repeats": read["token_repeats"],
                "corrupt": read["corrupt"],
                "error_code": read.get("error_code"),
            }
        )
    return result


def longest_pending_gap(outputs, source_times, sizes):
    raw = {
        "source": {"times_ms": list(source_times), "sizes": list(sizes)},
        "outputs": [
            {
                "at_ms": event["at_ms"],
                "ordinal": index,
                "kind": event.get("kind", "preview"),
                "bytes": event.get("bytes", 0),
                "prefix_bytes": event.get("prefix_bytes", 0),
                "correct": event.get("correct", True),
                "block": event.get("block"),
            }
            for index, event in enumerate(outputs)
        ],
    }
    last_source = source_times[-1] if source_times else 0
    last_output = outputs[-1]["at_ms"] if outputs else last_source
    snapshot = _stream_snapshot(raw, max(last_source, last_output))
    return snapshot["longest_pending_stall_ms"] or 0


def segment_display_delays(outputs, source_times, sizes):
    attempt = {"_outputs": outputs, "_source_times": source_times}
    return iter(_segment_values(attempt, sizes))


def max_display_delay(outputs, source_times, sizes):
    return max(segment_display_delays(outputs, source_times, sizes), default=0)


def streaming_values(
    attempt, final_bytes, sizes=None, burst_window_ms=None, *, display_delay=False
):
    outputs = attempt["outputs"]
    values = {
        "largest_output_share": max(event["bytes"] for event in outputs) / final_bytes,
        "final_output_share": outputs[-1]["bytes"] / final_bytes,
        "zero_preview": len(outputs) == 1,
    }
    if burst_window_ms is not None:
        values["largest_burst_share"] = _largest_burst(outputs, burst_window_ms) / final_bytes
    if display_delay and sizes is not None:
        values["max_display_delay_ms"] = round(
            max(
                _segment_values(
                    {
                        "_outputs": outputs,
                        "_source_times": attempt["source_times_ms"],
                    },
                    sizes,
                ),
                default=0,
            ),
            3,
        )
    return values


def streaming_summary(
    attempts, final_bytes, sizes=None, burst_window_ms=None, *, display_delay=False
):
    measured = [item for item in attempts if item.get("phase") == "measured"]
    rows = [
        streaming_values(item, final_bytes, sizes, burst_window_ms, display_delay=display_delay)
        for item in measured
        if item.get("outputs")
    ]
    metrics = list(PAIR_STREAMING_METRICS)
    if burst_window_ms is not None:
        metrics.append("largest_burst_share")
    return {
        "samples": {
            metric: sample_entry(sorted(row[metric] for row in rows if metric in row))
            for metric in metrics
        },
        "zero_preview": sum(row["zero_preview"] for row in rows),
    }


def diagnostic_summary(attempts, sizes):
    values = []
    for item in attempts:
        if item.get("phase") != "measured" or not item.get("outputs"):
            continue
        values.extend(
            _segment_values(
                {"_outputs": item["outputs"], "_source_times": item.get("source_times_ms", [])},
                sizes,
            )
        )
    return {"segment_display_delay_ms": sample_entry(sorted(values))}
