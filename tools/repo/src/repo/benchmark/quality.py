"""Assess trace coverage and select benchmark exemplars."""

from __future__ import annotations

import math
from collections import Counter
from statistics import median

from .schema import (
    COVERAGE_PATHS,
    FAILURE_OUTCOMES,
    PREVIEW_EDGES,
    TAIL_MINIMUM,
    slot_phase_status,
    text,
)
from .trace_join import (
    _event_attempt,
    _join_index,
    _waterfall,
)


def _clock_quality(clock):
    reasons = []
    verified = clock["boot_id_verified"] and clock["namespace_verified"]
    if not clock["boot_id_verified"]:
        reasons.append("boot_id_unverified")
    if not clock["namespace_verified"]:
        reasons.append("namespace_unverified")
    if not clock["producers"]:
        reasons.append("no_producer_lifetimes")
        verified = False
    unverified = [item for item in clock["producers"] if not item["verified"]]
    if unverified:
        reasons.append("producer_unverified")
        verified = False
    return {
        "verified": verified,
        "source": clock["source"],
        "unit": clock["unit"],
        "producers": [
            {
                "producer": item["producer"],
                "lifetime": item["lifetime"],
                "verified": item["verified"],
                "reason": item.get("reason"),
            }
            for item in clock["producers"]
        ],
        "reason": reasons[0] if reasons else None,
        "reasons": reasons,
        "restarted": len({(item["producer"], item["lifetime"]) for item in clock["producers"]}) > 1
        and len({item["lifetime"] for item in clock["producers"]}) > 1,
    }


def _attempt_coverage(trace):
    coverage = trace.get("coverage") if isinstance(trace, dict) else None
    if not isinstance(coverage, dict):
        return {}
    result = {}
    for name, entry in coverage.items():
        result[name] = {
            "required": list(entry.get("required", [])),
            "observed": list(entry.get("observed", [])),
            "inapplicable": dict(entry.get("inapplicable", {})),
            "complete": entry.get("complete") is True,
        }
    return result


APPLICABLE_PATHS = {
    "watch": ("preview",),
    "recovery": ("preview", "recovery"),
    # The fixture's attachment download uses the protected payload fetch route;
    # it does not traverse relay.Service.Fetch, so the object interval is
    # inapplicable here. Access unit tests cover the reference object lifecycle.
    "mixed-load": ("preview", "bulk"),
}


def _coverage(facts, events=()):
    """Required boundary coverage for the paths this workload actually runs.

    A watch case does not exercise the query, command, recovery, bulk or object
    paths, so demanding those boundaries would make every quality verdict
    incomplete by construction. Observed boundaries are matched per attempt
    through the trusted fixture stream-to-attempt join, not by trusting a
    producer-local attempt field (the product does not know the fixture name).
    """
    attempts = facts["attempts"]
    eligible = [
        attempt
        for attempt in attempts
        if slot_phase_status(attempt["status"]) >= 2 and attempt["phase"] == "measured"
    ]
    floor = facts["run"]["configuration"].get("coverage_floor", 1.0)
    workflow = facts["scenario"]["workload"]["workflow"]
    paths = APPLICABLE_PATHS.get(workflow, ("preview",))
    index = _join_index(events, attempts)
    observed_by_attempt = {}
    for event in events:
        attempt = _event_attempt(event, index)
        if attempt:
            observed_by_attempt.setdefault(attempt, set()).add(event["event"])
    result = {
        "paths": {},
        "complete": True,
        "edge_complete": True,
        "floor": floor,
        "reasons": [],
    }
    for path in paths:
        default_required = COVERAGE_PATHS[path]
        # A bulk/object path is only exercised by the bulk arm; the idle arm is
        # deliberately exempt rather than counted as a missing boundary.
        path_attempts = (
            [attempt for attempt in eligible if attempt["arm"] == "bulk"]
            if path in ("bulk", "object")
            else eligible
        )
        covered = 0
        denominator = len(path_attempts)
        missing = Counter()
        for attempt in path_attempts:
            entry = (attempt.get("trace") or {}).get("coverage", {}).get(path) or {}
            observed = observed_by_attempt.get(attempt["id"], set()) | set(
                entry.get("observed", [])
            )
            if not entry and not observed:
                missing["whole_trace_loss"] += 1
                continue
            required = list(entry.get("required") or default_required)
            inapplicable = {
                stage: reason
                for stage, reason in (entry.get("inapplicable") or {}).items()
                if text(reason)
            }
            remaining = [stage for stage in required if stage not in inapplicable]
            lacking = [stage for stage in remaining if stage not in observed]
            if lacking:
                missing.update({stage: 1 for stage in lacking})
                continue
            covered += 1
        share = covered / denominator if denominator else None
        complete = denominator > 0 and share >= floor
        path_entry = {
            "required": list(default_required),
            "eligible": denominator,
            "covered": covered,
            "share": share,
            "complete": complete,
            "missing": dict(sorted(missing.items())),
            "reason": None
            if complete
            else ("no_eligible_attempts" if not denominator else "missing_required_boundary"),
        }
        if path == "preview":
            required_edges = PREVIEW_EDGES
            edge_covered = 0
            edge_missing = Counter()
            waterfalls = [_waterfall(events, attempt["id"]) for attempt in path_attempts]
            for waterfall in waterfalls:
                observed = {edge["name"] for edge in waterfall["edges"]}
                lacking = [name for name in required_edges if name not in observed]
                lacking.extend(
                    item["name"]
                    for item in waterfall["unresolved"]
                    if item["name"] in required_edges
                    and item["reason"] not in ("inapplicable", "dropped")
                )
                if lacking:
                    edge_missing.update({name: 1 for name in lacking})
                    continue
                edge_covered += 1
            edge_complete = denominator > 0 and edge_covered == denominator
            inapplicable = sum(
                1
                for waterfall in waterfalls
                for item in waterfall["unresolved"]
                if item["reason"] in ("inapplicable", "dropped")
            )
            path_entry["edges"] = {
                "required": list(required_edges),
                "eligible": denominator,
                "covered": edge_covered,
                "complete": edge_complete,
                "inapplicable": inapplicable,
                "missing": dict(sorted(edge_missing.items())),
                "reason": None
                if edge_complete
                else ("no_eligible_attempts" if not denominator else "incomplete_edge_chain"),
            }
            if not edge_complete:
                result["edge_complete"] = False
                result["reasons"].append("preview:" + path_entry["edges"]["reason"])
        result["paths"][path] = path_entry
        if not complete:
            result["complete"] = False
            result["reasons"].append(path + ":" + path_entry["reason"])
    return result


def _trace_quality(trace, coverage):
    complete = trace.get("complete") is True
    bytes_ = trace.get("bytes")
    cap = trace.get("cap_bytes")
    truncated = bool(cap is not None and bytes_ is not None and bytes_ >= cap)
    losses = trace.get("losses") or {}
    total_loss = sum(losses.values()) if losses else 0
    reasons = []
    if not complete:
        reasons.append("trace_incomplete")
    if truncated:
        reasons.append("trace_byte_cap")
    if total_loss:
        reasons.append("trace_loss")
    return {
        "path": trace.get("path"),
        "checksum": trace.get("checksum"),
        "bytes": bytes_,
        "cap_bytes": cap,
        "complete": complete,
        "truncated": truncated,
        "losses": dict(losses),
        "total_loss": total_loss,
        "reasons": reasons,
    }


def _quality(facts, clock, coverage, trace):
    status = facts["status"]
    mode = facts["run"]["observation_mode"]
    reasons = list(status["reasons"])
    limitations = []
    if not clock["verified"]:
        reasons.append("clock_unverified")
    if status["state"] != "complete":
        reasons.append("status_" + status["state"])
    if mode == "trace":
        if not trace["complete"]:
            reasons.extend(trace["reasons"])
        if not coverage["complete"]:
            reasons.append("coverage_incomplete")
    else:
        limitations.append("attribution_unavailable_" + mode)
    if trace["truncated"]:
        reasons.append("trace_byte_cap")
    attribution_available = (
        mode == "trace" and clock["verified"] and trace["complete"] and not trace["truncated"]
    )
    diagnostic_pass = (
        status["state"] == "complete"
        and clock["verified"]
        and attribution_available
        and coverage["complete"]
    )
    reasons = sorted(set(reasons))
    return {
        "state": "complete" if not reasons else "incomplete",
        "reasons": reasons,
        "limitations": sorted(set(limitations)),
        "diagnostic_pass": diagnostic_pass,
        "clock": clock,
        "capture": {
            "mode": mode,
            "trace_complete": trace["complete"],
            "truncated": trace["truncated"],
            "losses": trace["losses"],
            "attribution_available": attribution_available,
        },
        "coverage_complete": coverage["complete"],
        "edge_coverage_complete": coverage.get("edge_complete"),
    }


def _exemplars(measured, facts, trace, coverage, quality):
    rows = [
        item
        for item in measured
        if item["snapshot_state"] not in ("inapplicable",) and item["status"] != "not_started"
    ]
    exemplars = []
    typical = _typical_row(rows)
    if typical is not None:
        exemplars.append(
            _exemplar(
                "typical",
                "first_text_ms",
                typical,
                facts,
                trace,
                coverage,
                quality,
                "nearest_median",
            )
        )
    for metric in (
        "first_text_ms",
        "terminal_ms",
        "longest_pending_stall_ms",
        "peak_backlog_bytes",
    ):
        candidates = [item for item in rows if item.get(metric) is not None]
        if not candidates:
            continue
        candidates.sort(key=lambda item: (item[metric], item["slot"]))
        values = [item[metric] for item in candidates]
        if len(values) >= TAIL_MINIMUM["p95"]:
            index = max(1, math.ceil(0.95 * len(values))) - 1
            method = "nearest_rank_p95"
        else:
            index = len(values) - 1
            method = "observed_max"
        chosen = candidates[index]
        exemplars.append(_exemplar("tail", metric, chosen, facts, trace, coverage, quality, method))
    failed = next(
        (
            item
            for item in sorted(rows, key=lambda item: item["slot"])
            if item["outcome"] in FAILURE_OUTCOMES and item["outcome"] != "not_started"
        ),
        None,
    )
    if failed is not None:
        exemplars.append(
            _exemplar(
                "failed", "outcome", failed, facts, trace, coverage, quality, "first_failed_slot"
            )
        )
    return {
        "exemplars": exemplars,
        "trace_path": trace["path"],
        "coverage_complete": coverage["complete"],
        "edge_coverage_complete": coverage.get("edge_complete"),
        "quality": quality["state"],
    }


def _typical_row(rows):
    candidates = [item for item in rows if item.get("first_text_ms") is not None]
    if not candidates:
        return None
    middle = median(item["first_text_ms"] for item in candidates)
    return min(candidates, key=lambda item: (abs(item["first_text_ms"] - middle), item["slot"]))


def _exemplar(kind, metric, item, facts, trace, coverage, quality, selection):
    raw = item.get("_raw")
    observation = raw["observation"] if raw else {}
    start_ms = observation.get("started_ms")
    end_ms = observation.get("ended_ms")
    start_ns = observation.get("started_ns")
    end_ns = observation.get("ended_ns")
    trace_range = None
    range_reason = None
    if not trace["complete"] or not trace["path"]:
        range_reason = "trace_missing" if not trace["path"] else "trace_truncated"
    elif start_ns is None or end_ns is None:
        range_reason = "trace_clock_unavailable"
    else:
        trace_range = {
            "path": trace["path"],
            "start_ns": start_ns,
            "end_ns": end_ns,
            "complete": True,
        }
    return {
        "kind": kind,
        "metric": metric,
        "value": item.get(metric) if metric in item else item.get("outcome"),
        "attempt_id": item["id"],
        "slot": item["slot"],
        "phase": item["phase"],
        "selection": selection,
        "reason": (
            "nearest_rank" if selection in ("nearest_rank_p95", "observed_max") else selection
        ),
        "attempt_range_ms": {"start_ms": start_ms, "end_ms": end_ms},
        "coverage": {
            "complete": coverage["complete"],
            "quality": quality["state"],
        },
        "trace_range": trace_range,
        "range_reason": range_reason,
    }
