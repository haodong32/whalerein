"""Build and read versioned benchmark case and suite documents."""

from __future__ import annotations

import copy
import json
from collections import Counter
from pathlib import Path

from ..errors import RepoError
from .metrics import (
    _derive_attempt,
    _diagnostics,
    _latency,
    _populations,
    _streaming,
    _workflow,
)
from .metrics import diagnostic_summary as diagnostic_summary
from .metrics import largest_burst as largest_burst
from .metrics import longest_pending_gap as longest_pending_gap
from .metrics import max_display_delay as max_display_delay
from .metrics import segment_display_delays as segment_display_delays
from .metrics import streaming_summary as streaming_summary
from .metrics import streaming_values as streaming_values
from .quality import APPLICABLE_PATHS as APPLICABLE_PATHS
from .quality import (
    _clock_quality,
    _coverage,
    _exemplars,
    _quality,
    _trace_quality,
)
from .schema import ARM_WATCH as ARM_WATCH
from .schema import ARMS as ARMS
from .schema import ATTACHMENT_BYTES as ATTACHMENT_BYTES
from .schema import ATTACHMENT_MEDIA_TYPE as ATTACHMENT_MEDIA_TYPE
from .schema import ATTACHMENT_NAME as ATTACHMENT_NAME
from .schema import ATTACHMENT_SEED as ATTACHMENT_SEED
from .schema import ATTRIBUTION_PAIRS as ATTRIBUTION_PAIRS
from .schema import BURST_WINDOW_MS as BURST_WINDOW_MS
from .schema import CLEANUP_RESULTS as CLEANUP_RESULTS
from .schema import COVERAGE_PATHS as COVERAGE_PATHS
from .schema import DEFAULT_ATTEMPTS as DEFAULT_ATTEMPTS
from .schema import DEFAULT_CASES as DEFAULT_CASES
from .schema import DEFAULT_WARMUPS as DEFAULT_WARMUPS
from .schema import EARLY_STOPS as EARLY_STOPS
from .schema import EDGE_PAIRS as EDGE_PAIRS
from .schema import EVENT_PRODUCERS as EVENT_PRODUCERS
from .schema import FAILURE_ATTRIBUTIONS as FAILURE_ATTRIBUTIONS
from .schema import FAILURE_OUTCOMES as FAILURE_OUTCOMES
from .schema import FORBIDDEN_FIELDS as FORBIDDEN_FIELDS
from .schema import METRIC_CATALOG as METRIC_CATALOG
from .schema import MILESTONE_STATES as MILESTONE_STATES
from .schema import NETWORK_LINKS as NETWORK_LINKS
from .schema import NETWORK_PROBE_COUNT as NETWORK_PROBE_COUNT
from .schema import NETWORK_PROFILES as NETWORK_PROFILES
from .schema import OBSERVATION_ENDPOINT as OBSERVATION_ENDPOINT
from .schema import OBSERVATION_MODES as OBSERVATION_MODES
from .schema import OBSERVATION_SURFACE as OBSERVATION_SURFACE
from .schema import OUTCOMES as OUTCOMES
from .schema import OUTPUT_KINDS as OUTPUT_KINDS
from .schema import PAIR_STREAMING_METRICS as PAIR_STREAMING_METRICS
from .schema import PHASES as PHASES
from .schema import PREVIEW_EDGES as PREVIEW_EDGES
from .schema import QUANTILE_FRACTIONS as QUANTILE_FRACTIONS
from .schema import READ_OUTCOMES as READ_OUTCOMES
from .schema import READ_ROUTES as READ_ROUTES
from .schema import RECOVERY_MILESTONES as RECOVERY_MILESTONES
from .schema import SCENARIO_ID as SCENARIO_ID
from .schema import SCENARIO_VERSION as SCENARIO_VERSION
from .schema import SCHEMA_VERSION as SCHEMA_VERSION
from .schema import SLOT_ARMS as SLOT_ARMS
from .schema import SLOT_STATES as SLOT_STATES
from .schema import STATUSES as STATUSES
from .schema import STREAMING_METRICS as STREAMING_METRICS
from .schema import SUITE_SCHEMA_VERSION as SUITE_SCHEMA_VERSION
from .schema import TAIL_MINIMUM as TAIL_MINIMUM
from .schema import TAILS as TAILS
from .schema import UNAVAILABLE_TAIL as UNAVAILABLE_TAIL
from .schema import UPDATES as UPDATES
from .schema import WORKFLOWS as WORKFLOWS
from .schema import count as count
from .schema import history_texts as history_texts
from .schema import invalid as invalid
from .schema import link_probe_matches as link_probe_matches
from .schema import network_probe_matches as network_probe_matches
from .schema import network_settings as network_settings
from .schema import number as number
from .schema import observed_extra_rtt as observed_extra_rtt
from .schema import quantiles as quantiles
from .schema import sample_entry as sample_entry
from .schema import scenario as scenario
from .schema import seed_parity as seed_parity
from .schema import shaped_links as shaped_links
from .schema import slot_phase_status as slot_phase_status
from .schema import source_sizes as source_sizes
from .schema import text as text
from .schema import unsupported as unsupported
from .schema import valid_error_code as valid_error_code
from .schema import validate_case as validate_case
from .schema import workload_controls as workload_controls
from .trace_join import (
    _attribution,
    _event_list,
)
from .trace_join import _pair_edge as _pair_edge


def derive(facts):
    """Pure derivation of every business row, aggregate and verdict."""
    facts = copy.deepcopy(facts)
    clock = _clock_quality(facts["environment"]["clock"])
    events = _event_list(facts)
    coverage = _coverage(facts, events)
    trace = _trace_quality(facts["trace"], coverage)
    scenario = facts["scenario"]
    slots = {slot["slot"]: slot for slot in facts["schedule"]["slots"]}
    raw_by_slot = {attempt["slot"]: attempt for attempt in facts["attempts"]}
    attempts = []
    for ordinal in sorted(slots):
        slot = slots[ordinal]
        raw = raw_by_slot.get(ordinal)
        attempts.append(
            _derive_attempt(
                raw,
                slot,
                scenario=scenario,
                clock_verified=clock["verified"],
                events=events,
                attempts=facts["attempts"],
            )
        )
    measured = [item for item in attempts if item["phase"] == "measured"]
    by_outcome = Counter(item["outcome"] for item in measured)
    outcomes = {
        "counts": {name: by_outcome.get(name, 0) for name in OUTCOMES},
        "measured": len(measured),
        "correct_by_deadline": by_outcome.get("completed", 0),
        "success_share": (by_outcome.get("completed", 0) / len(measured) if measured else None),
        "warmup": {
            "attempts": sum(item["phase"] == "warmup" for item in attempts),
            "completed": sum(
                item["phase"] == "warmup" and item["outcome"] == "completed" for item in attempts
            ),
        },
    }
    populations = _populations(attempts, measured)
    latency = _latency(measured, facts)
    streaming = _streaming(measured, scenario)
    diagnostics = _diagnostics(measured, scenario)
    workflow = _workflow(attempts, measured, facts)
    attribution = _attribution(events, clock, facts)
    quality = _quality(facts, clock, coverage, trace)
    exemplars = _exemplars(measured, facts, trace, coverage, quality)
    for item in attempts:
        for key in ("_raw", "_outputs", "_source_times", "_recovery"):
            item.pop(key, None)
    return {
        "attempts": attempts,
        "outcomes": outcomes,
        "populations": populations,
        "latency": latency,
        "streaming": streaming,
        "diagnostics": diagnostics,
        "workflow_results": workflow,
        "attribution": attribution,
        "coverage": coverage,
        "trace": trace,
        "quality": quality,
        "trace_index": exemplars,
        "metric_catalog": METRIC_CATALOG,
    }


def case_document(facts):
    """Validate raw facts and publish them with their derived business sections."""
    checked = validate_case(facts)
    document = copy.deepcopy(checked)
    document["derived"] = derive(checked)
    return document


def validate_report(report):
    """Recompute derived sections from embedded facts and require equality."""
    if not isinstance(report, dict) or "derived" not in report:
        invalid("published report is missing derived sections")
    facts = {key: value for key, value in report.items() if key != "derived"}
    checked = validate_case(facts)
    expected = derive(checked)
    if report["derived"] != expected:
        raise RepoError("invalid benchmark report: derived sections are stale or tampered")
    return report


def suite_document(cases, *, suite_id="suite", started_at=None, configuration=None, status=None):
    """Build a current suite document with a stable per-case index."""
    entries = []
    for index, case in enumerate(cases):
        source = case if isinstance(case, dict) else {}
        run = source.get("run", {})
        derived = source.get("derived", {})
        entry = {
            "index": index,
            "case": source.get("case") or run.get("id") or f"case-{index}",
            "run_id": run.get("id"),
            "workflow": (run.get("configuration") or {}).get("workflow"),
            "network": (run.get("configuration") or {}).get("network"),
            "path": case.get("path") if isinstance(case, dict) else None,
            "status": (
                "complete" if source.get("status", {}).get("state") == "complete" else "incomplete"
            )
            if source
            else "planned",
            "case_schema": SCHEMA_VERSION,
            "outcomes": derived.get("outcomes"),
        }
        entries.append(entry)
    if status is None:
        complete = all(entry["status"] == "complete" for entry in entries)
        status = {
            "state": "complete" if complete else "incomplete",
            "reasons": [] if complete else ["incomplete_cases"],
            "pending": [],
            "interruption": None,
        }
    return {
        "schema_version": SUITE_SCHEMA_VERSION,
        "kind": "benchmark-suite",
        "id": suite_id,
        "started_at": started_at,
        "configuration": configuration or {},
        "cases": entries,
        "status": status,
    }


def validate_suite(suite):
    """Strict suite schema 2 validation, including interruption/pending facts."""
    if not isinstance(suite, dict):
        invalid("suite is not an object")
    if suite.get("schema_version") != SUITE_SCHEMA_VERSION:
        unsupported(
            f"suite schema {suite.get('schema_version')!r}; expected {SUITE_SCHEMA_VERSION}"
        )
    if suite.get("kind") != "benchmark-suite":
        unsupported("suite kind; expected benchmark-suite")
    if not text(suite.get("id")):
        invalid("suite id must be text")
    cases = suite.get("cases")
    if not isinstance(cases, list):
        invalid("suite cases must be a list")
    indexes = []
    identities = set()
    for case in cases:
        if not isinstance(case, dict):
            invalid("suite case entry is not an object")
        if not count(case.get("index")):
            invalid("suite case index must be a non-negative integer")
        indexes.append(case["index"])
        identity = case.get("case") or case.get("run_id")
        if identity in identities:
            invalid("suite case identity is duplicated")
        identities.add(identity)
        if case.get("status") not in (
            "complete",
            "incomplete",
            "planned",
            "interrupted",
            "invalid",
        ):
            invalid("suite case has an unknown status")
        if case.get("case_schema") != SCHEMA_VERSION:
            unsupported(f"suite case schema {case.get('case_schema')!r}; expected {SCHEMA_VERSION}")
    if indexes != list(range(len(cases))):
        invalid("suite case indexes must be contiguous and ordered")
    status = suite.get("status")
    if not isinstance(status, dict) or status.get("state") not in (
        "complete",
        "incomplete",
        "interrupted",
    ):
        invalid("suite status needs a known state")
    reasons = status.get("reasons")
    if not isinstance(reasons, list) or any(not isinstance(item, str) for item in reasons):
        invalid("suite status reasons must be text")
    pending = status.get("pending")
    if not isinstance(pending, list) or any(not count(item) for item in pending):
        invalid("suite status pending must list case indexes")
    if any(item >= len(cases) for item in pending):
        invalid("suite pending index is outside the case index")
    if status["state"] == "interrupted" and not pending:
        invalid("an interrupted suite must list pending cases")
    if status["state"] != "complete" and not reasons:
        invalid("an incomplete or interrupted suite must state its reasons")
    return suite


def read(path):
    """Read only the current case or suite schema; reject every other version."""
    try:
        document = json.loads(Path(path).read_text())
    except (OSError, ValueError) as exc:
        raise RepoError("invalid benchmark document: unreadable file") from exc
    if not isinstance(document, dict):
        invalid("document is not an object")
    version = document.get("schema_version")
    if version != SCHEMA_VERSION:
        unsupported(f"schema version {version!r}; expected {SCHEMA_VERSION}")
    kind = document.get("kind")
    if kind == "benchmark-suite":
        return validate_suite(document)
    if kind not in (None, "benchmark-case"):
        unsupported(f"document kind {kind!r}")
    if "derived" in document:
        return validate_report(document)
    return case_document(document)
