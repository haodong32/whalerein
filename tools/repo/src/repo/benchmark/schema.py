"""Benchmark workload contracts and raw fact validation."""

from __future__ import annotations

import math
import re
from bisect import bisect_right
from collections import Counter
from dataclasses import dataclass, fields
from itertools import accumulate, pairwise
from statistics import median

from ..errors import RepoError

SCHEMA_VERSION = 2


SUITE_SCHEMA_VERSION = 2


SCENARIO_VERSION = 8


SCENARIO_ID = "streaming-reply"


OBSERVATION_SURFACE = "cli-stdout"


OBSERVATION_ENDPOINT = "cli_stdout"


NETWORK_PROBE_COUNT = 5


BURST_WINDOW_MS = 50


DEFAULT_ATTEMPTS = 30


DEFAULT_WARMUPS = 4


ARMS = ("idle", "bulk")


ARM_WATCH = "watch"


SLOT_ARMS = (ARM_WATCH, *ARMS)


PHASES = ("warmup", "measured")


WORKFLOWS = ("watch", "recovery", "mixed-load")


NETWORK_PROFILES = {
    "normal": (0, 0, 0.0),
    "high-rtt": (280, 0, 0.0),
    "jitter": (280, 40, 0.0),
    "loss": (280, 0, 1.0),
}


NETWORK_LINKS = ("host", "client", "both")


DEFAULT_CASES = (
    ("watch", "normal", "host"),
    ("watch", "high-rtt", "host"),
    ("watch", "jitter", "host"),
    ("watch", "loss", "host"),
    ("recovery", "normal", "client"),
    ("mixed-load", "normal", "host"),
)


ATTACHMENT_BYTES = 1 << 20


ATTACHMENT_SEED = 7


ATTACHMENT_NAME = "benchmark-attachment.bin"


ATTACHMENT_MEDIA_TYPE = "application/octet-stream"


UPDATES = tuple(f"Fixture segment {index:02d}. " for index in range(1, 33))


OUTCOMES = (
    "completed",
    "product_error",
    "timeout_before_text",
    "timeout_after_text",
    "late_reply",
    "incorrect_content",
    "duplicate_final",
    "not_started",
    "setup_failed",
    "interrupted",
)


FAILURE_OUTCOMES = tuple(item for item in OUTCOMES if item != "completed")


FAILURE_ATTRIBUTIONS = ("product", "fixture", "unknown")


STATUSES = ("complete", "incomplete", "invalid")


SLOT_STATES = (
    "planned",
    "started",
    "measurement_entered",
    "finished",
    "setup_failed",
    "interrupted",
    "not_started",
)


CLEANUP_RESULTS = ("verified", "unverified")


OBSERVATION_MODES = ("off", "aggregate", "trace")


EARLY_STOPS = ("none", "deadline", "terminal_window", "error", "interrupted")


OUTPUT_KINDS = ("preview", "replace", "reset", "terminal", "duplicate", "wrong", "hidden")


READ_OUTCOMES = ("completed", "timeout", "incorrect_content", "product_error")


READ_ROUTES = ("inline", "reference")


RECOVERY_MILESTONES = (
    "blackout_start",
    "link_restored",
    "subscribed",
    "channel_ready",
    "watch_ready",
    "first_update",
    "first_visible",
    "caught_up",
    "timeout",
)


MILESTONE_STATES = ("observed", "missed", "inapplicable")


TAILS = (("median", 1), ("p95", 20), ("p99", 100))


TAIL_MINIMUM = dict(TAILS)


QUANTILE_FRACTIONS = {"median": 0.50, "p95": 0.95, "p99": 0.99}


UNAVAILABLE_TAIL = "insufficient_samples"


STREAMING_METRICS = {
    "max_display_delay_ms": ("maximum display delay", "ms"),
    "longest_pending_stall_ms": ("longest pending stall", "ms"),
    "peak_backlog_bytes": ("peak backlog", "bytes"),
    "pending_bytes_at_cutoff": ("pending bytes at cutoff", "bytes"),
}


PAIR_STREAMING_METRICS = (
    "max_display_delay_ms",
    "longest_pending_stall_ms",
    "largest_output_share",
    "final_output_share",
)


METRIC_CATALOG = {
    "first_text_ms": {
        "unit": "ms",
        "boundaries": "first source emission -> first positive verified visible prefix",
        "sample_unit": "measured attempt",
        "population": "measured attempts that reached first correct text, including later timeouts",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable when first text was never observed",
        "weighting": "watch",
    },
    "final_ms": {
        "unit": "ms",
        "boundaries": "first source emission -> on-time correct terminal visibility",
        "sample_unit": "measured attempt",
        "population": "on-time correct completions with passing terminal integrity",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable without an on-time correct completion",
        "weighting": "watch",
    },
    "max_display_delay_ms": {
        "unit": "ms",
        "boundaries": "each emitted increment -> first visible prefix covering it",
        "sample_unit": "measured attempt",
        "population": "measured attempts with reconstructable output",
        "denominator": "measured attempts with reconstructable output",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable without output observations",
        "weighting": "watch",
    },
    "segment_display_delay_ms": {
        "unit": "ms",
        "boundaries": "one emitted increment -> first visible prefix covering it",
        "sample_unit": "emitted segment",
        "population": "segments that became visible on measured attempts",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable without visible segments",
        "weighting": "segment",
    },
    "longest_pending_stall_ms": {
        "unit": "ms",
        "boundaries": "outstanding emitted text -> next actual prefix advance or cutoff",
        "sample_unit": "measured attempt",
        "population": "measured attempts with outstanding text",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable when text was never outstanding",
        "weighting": "watch",
    },
    "peak_backlog_bytes": {
        "unit": "bytes",
        "boundaries": "source emission -> cutoff snapshot",
        "sample_unit": "measured attempt",
        "population": "measured attempts with emitted text",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable without emitted text",
        "weighting": "watch",
    },
    "pending_bytes_at_cutoff": {
        "unit": "bytes",
        "boundaries": "source emission -> cutoff snapshot",
        "sample_unit": "measured attempt",
        "population": "measured attempts with emitted text",
        "denominator": "measured attempts",
        "mode": "off|aggregate|trace",
        "missingness": "unavailable without emitted text",
        "weighting": "watch",
    },
    "host_queue_ms": {
        "unit": "ms",
        "boundaries": "host_enqueue -> host_dequeue",
        "sample_unit": "matched frame",
        "population": "matched sampled events",
        "denominator": "sampled attempts eligible for the path",
        "mode": "trace",
        "missingness": "unavailable when the join is missing, reversed or ambiguous",
        "weighting": "stage",
    },
    "access_forward_ms": {
        "unit": "ms",
        "boundaries": "access_query admit -> reply",
        "sample_unit": "matched request attempt",
        "population": "matched sampled query events",
        "denominator": "sampled attempts eligible for the path",
        "mode": "trace",
        "missingness": "unavailable when the join is missing, reversed or ambiguous",
        "weighting": "stage",
    },
    "core_delivery_ms": {
        "unit": "ms",
        "boundaries": "core_receipt -> core_delivery",
        "sample_unit": "matched frame",
        "population": "matched sampled frame events",
        "denominator": "sampled attempts eligible for the path",
        "mode": "trace",
        "missingness": "unavailable when the join is missing, reversed or ambiguous",
        "weighting": "stage",
    },
    "cli_terminal_ms": {
        "unit": "ms",
        "boundaries": "cli_request invoke -> terminal",
        "sample_unit": "matched request attempt",
        "population": "matched sampled CLI requests",
        "denominator": "sampled attempts eligible for the path",
        "mode": "trace",
        "missingness": "unavailable when the join is missing, reversed or ambiguous",
        "weighting": "stage",
    },
}


COVERAGE_PATHS = {
    "preview": (
        "fixture_emit",
        "dsh_callback",
        "dsh_handoff",
        "host_enqueue",
        "host_dequeue",
        "host_publish",
        "core_receipt",
        "core_enqueue",
        "core_dequeue",
        "core_delivery",
        "cli_write",
        "fixture_observe",
    ),
    "query": ("cli_request", "access_query", "host_command", "core_command", "cli_request"),
    "command": ("cli_request", "access_command", "host_command", "core_command", "cli_request"),
    "recovery": ("fixture_recovery", "core_join", "fixture_observe"),
    "bulk": ("cli_request", "access_query", "core_sync", "cli_request"),
    "object": ("cli_request", "access_relay", "core_command", "cli_request"),
}


EVENT_PRODUCERS = {
    "fixture_clock_check": ("fixture",),
    "fixture_slot": ("fixture",),
    "fixture_socket_sample": ("fixture",),
    "fixture_observe": ("fixture",),
    "fixture_emit": ("fixture",),
    "fixture_recovery": ("fixture",),
    "dsh_callback": ("dsh",),
    "dsh_handoff": ("dsh",),
    "host_enqueue": ("host",),
    "host_coalesce": ("host",),
    "host_dequeue": ("host",),
    "host_publish": ("host",),
    "host_command": ("host",),
    "host_subscribe": ("host",),
    "core_receipt": ("core",),
    "core_enqueue": ("core",),
    "core_dequeue": ("core",),
    "core_delivery": ("core",),
    "core_join": ("core",),
    "core_sync": ("core",),
    "core_command": ("core",),
    "cli_write": ("core", "cli"),
    "cli_request": ("cli",),
    "access_query": ("access",),
    "access_command": ("access",),
    "access_relay": ("access",),
    "access_notice": ("access",),
    "access_transport": ("access",),
}


FORBIDDEN_FIELDS = (
    "text",
    "payload",
    "body",
    "ciphertext",
    "token",
    "secret",
    "key",
    "cursor",
    "host_id",
    "session_id",
    "device_id",
    "approval",
    "path",
)


ATTRIBUTION_PAIRS = {
    "host_queue_ms": ("host_enqueue", "host_dequeue", ("stream", "block", "seq_start", "seq_end")),
    "access_forward_ms": ("access_query", "access_query", ("request", "attempt")),
    "core_delivery_ms": ("core_receipt", "core_delivery", ("frame",)),
    "cli_terminal_ms": ("cli_request", "cli_request", ("request", "attempt", "kind")),
}


_ACCESS_STAGE = ("admit", "reply")


_CLI_STAGE = ("invoke", "terminal")


EDGE_PAIRS = (
    (
        "source_to_callback_ms",
        "fixture_emit",
        "dsh_callback",
        ("stream", "block", "seq_start", "seq_end"),
    ),
    (
        "callback_to_handoff_ms",
        "dsh_callback",
        "dsh_handoff",
        ("stream", "block", "seq_start", "seq_end", "batch"),
    ),
    (
        "handoff_to_enqueue_ms",
        "dsh_handoff",
        "host_enqueue",
        ("stream", "block", "seq_start", "seq_end", "batch"),
    ),
    ("enqueue_to_publish_ms", "host_enqueue", "host_publish", ("stream", "seq_start", "seq_end")),
    ("publish_to_receipt_ms", "host_publish", "core_receipt", ("stream", "seq_start", "seq_end")),
    # Core stamps core_dequeue after handling; the delivery therefore precedes
    # it. Join receipt->delivery and keep wait_ns as the queue-wait fact instead
    # of inventing a reversed dequeue->delivery edge.
    ("receipt_to_delivery_ms", "core_receipt", "core_delivery", ("frame",)),
    ("delivery_to_write_ms", "core_delivery", "cli_write", ("delivery",)),
)


PREVIEW_EDGES = tuple(name for name, *_ in EDGE_PAIRS) + ("write_to_observe_ms",)


def invalid(message):
    raise RepoError("invalid benchmark case: " + message)


def unsupported(message):
    raise RepoError("unsupported benchmark " + message)


def number(value):
    return type(value) in (int, float) and math.isfinite(value) and value >= 0


def count(value):
    return type(value) is int and value >= 0


def text(value):
    return isinstance(value, str) and bool(value)


def valid_error_code(value):
    return isinstance(value, str) and re.fullmatch(r"[a-z][a-z0-9_]{0,63}", value) is not None


def quantiles(observed):
    """Exact nearest-rank percentiles for sorted samples."""
    if not observed:
        return {}
    size = len(observed)
    values = {}
    for name, fraction in QUANTILE_FRACTIONS.items():
        values[name] = observed[max(1, math.ceil(fraction * size)) - 1]
    return values


def sample_entry(values):
    """Summarize sorted samples using the shared nearest-rank floors."""
    size = len(values)
    observed = quantiles(values)
    return {
        "count": size,
        "quantiles": {name: observed[name] for name, floor in TAILS if size >= floor},
        "unavailable": {name: UNAVAILABLE_TAIL for name, floor in TAILS if 0 < size < floor},
        "floors": {name: floor for name, floor in TAILS},
        "reason": None if size else "no_samples",
    }


def seed_parity(seed):
    value = str(seed).strip()
    if value.lstrip("-").isdigit():
        return int(value) % 2
    return sum(ord(char) for char in value) % 2


def network_settings(profile, link):
    rtt, jitter, loss = NETWORK_PROFILES[profile]
    if link not in NETWORK_LINKS:
        raise ValueError("unknown benchmark network link")
    return {
        "profile": profile,
        "link": link,
        "extra_rtt_ms": rtt,
        "jitter_ms_per_direction": jitter,
        "loss_percent_per_direction": loss,
    }


def shaped_links(network):
    return ("host", "client") if network["link"] == "both" else (network["link"],)


def workload_controls(workflow, cadence_ms, *, paired=False):
    if workflow == "recovery":
        return {"outage": {"start_ms": 8 * cadence_ms, "duration_ms": min(1000, 10 * cadence_ms)}}
    if workflow == "mixed-load":
        controls = {
            "history": {
                "start_ms": [index * cadence_ms for index in (4, 7, 10, 13)],
                "messages": 8,
                "bytes_per_message": 8192,
            },
            "exposure": {"required_ms": max(1, cadence_ms)},
        }
        if paired:
            controls["attachment"] = {
                "start_ms": [5 * cadence_ms],
                "bytes": ATTACHMENT_BYTES,
                "seed": ATTACHMENT_SEED,
                "name": ATTACHMENT_NAME,
                "media_type": ATTACHMENT_MEDIA_TYPE,
            }
            controls["pairing"] = {
                "arms": list(ARMS),
                "rule": "alternating",
                "first": "seed-parity",
            }
        return controls
    return {}


def history_texts(history):
    return [
        f"History item {index:02d}. ".ljust(history["bytes_per_message"], "x")
        for index in range(history["messages"])
    ]


def scenario(configuration):
    gap = configuration["cadence_ms"]
    final = gap * len(UPDATES)
    workflow = configuration["workflow"]
    return {
        "id": SCENARIO_ID,
        "version": SCENARIO_VERSION,
        "seed": str(configuration["seed"]),
        "deadline_ms": configuration["deadline_ms"],
        "observation_window_ms": configuration["observation_window_ms"],
        "network": configuration["network"],
        "workload": {
            "updates": list(UPDATES),
            "gap_ms": gap,
            "delivery": "immediate",
            "workflow": workflow,
            **workload_controls(workflow, gap, paired=True),
        },
        "response": {
            "start_ms": 0,
            "final_ms": final,
            "delay_ms": configuration.get("delay_ms", 0),
            "duplicate_final_ms": final + 300,
            "final_text": "".join(UPDATES),
        },
    }


def source_sizes(scenario):
    return [len(chunk.encode()) for chunk in scenario["workload"]["updates"]]


def observed_extra_rtt(probe):
    return median(probe["host_broker_ms"]) - median(probe["reference_ms"])


def network_probe_matches(probe, expected):
    return abs(observed_extra_rtt(probe) - expected) <= max(10, expected * 0.10)


def link_probe_matches(probe, network):
    reference = median(probe["reference_ms"])
    for link in ("host", "client"):
        shaped = link in shaped_links(network)
        extra = network["extra_rtt_ms"] if shaped else 0
        jitter = network["jitter_ms_per_direction"] if shaped else 0
        observed = median(probe[link + "_ms"]) - reference
        if abs(observed - extra) > max(10, extra * 0.10, jitter * 2):
            return False
    return True


@dataclass(frozen=True, slots=True)
class CaseSections:
    """Required top-level sections in a raw case document."""

    run: object
    scenario: object
    environment: object
    schedule: object
    attempts: object
    trace: object
    status: object

    @classmethod
    def read(cls, facts):
        for section in fields(cls):
            if section.name not in facts:
                invalid("missing section " + section.name)
        return cls(**{section.name: facts[section.name] for section in fields(cls)})


def validate_case(facts):
    """Strict structural validation of raw case facts, without deriving verdicts."""
    if not isinstance(facts, dict):
        invalid("document is not an object")
    schema = facts.get("schema_version")
    if schema != SCHEMA_VERSION:
        unsupported(f"case schema {schema!r}; expected {SCHEMA_VERSION}")
    kind = facts.get("kind")
    if kind == "benchmark-suite":
        unsupported("mixed document kind benchmark-suite for a case reader")
    if kind is not None and kind != "benchmark-case":
        invalid("unknown document kind")
    if "derived" in facts:
        invalid("raw case facts must not contain derived sections")
    case = CaseSections.read(facts)
    _run(case.run)
    configuration = case.run["configuration"]
    _scenario(case.scenario, configuration)
    _environment(case.environment)
    _schedule(case.schedule, configuration)
    _attempts(case.attempts, case.schedule, configuration, case.scenario)
    _trace(case.trace)
    _events(facts)
    _status(case.status)
    return facts


def _run(run):
    if not isinstance(run, dict):
        invalid("run is not an object")
    for key in ("id", "started_at", "surface", "endpoint", "observation_mode", "configuration"):
        if key not in run:
            invalid("run is missing " + key)
    for key in ("id", "started_at"):
        if not text(run.get(key)):
            invalid("run " + key + " must be text")
    if run["surface"] != OBSERVATION_SURFACE:
        invalid("unknown observation surface")
    if run["endpoint"] != OBSERVATION_ENDPOINT:
        invalid("unknown observation endpoint")
    if run["observation_mode"] not in OBSERVATION_MODES:
        invalid("unknown observation mode")
    configuration = run["configuration"]
    if not isinstance(configuration, dict):
        invalid("run configuration is not an object")
    for key in (
        "attempts",
        "warmup_attempts",
        "concurrency",
        "profile",
        "workflow",
        "network",
        "deadline_ms",
        "observation_window_ms",
        "seed",
        "observation_mode",
        "cadence_ms",
    ):
        if key not in configuration:
            invalid("run configuration is missing " + key)
    if configuration["concurrency"] != 1:
        invalid("only sequential execution is supported")
    if not count(configuration["attempts"]) or configuration["attempts"] < 1:
        invalid("run configuration attempts must be a positive integer")
    if not count(configuration["warmup_attempts"]):
        invalid("run configuration warmup_attempts must be a non-negative integer")
    if not text(configuration["profile"]):
        invalid("run configuration profile must be text")
    if configuration["workflow"] not in WORKFLOWS:
        invalid("unknown workflow")
    if configuration["observation_mode"] not in OBSERVATION_MODES:
        invalid("unknown configuration observation mode")
    if configuration["observation_mode"] != run["observation_mode"]:
        invalid("run observation mode disagrees with its configuration")
    if not number(configuration["deadline_ms"]) or configuration["deadline_ms"] <= 0:
        invalid("run deadline_ms must be a positive number")
    if not number(configuration["observation_window_ms"]):
        invalid("run observation_window_ms must be a number")
    if not count(configuration["cadence_ms"]) or configuration["cadence_ms"] < 1:
        invalid("run cadence_ms must be a positive integer")
    if not isinstance(configuration["seed"], (int, str)):
        invalid("run seed must be an integer or text")
    try:
        expected_network = network_settings(
            configuration["network"]["profile"], configuration["network"]["link"]
        )
    except (KeyError, TypeError, ValueError):
        invalid("unknown benchmark network settings")
    if configuration["network"] != expected_network:
        invalid("run network settings are not canonical")
    fingerprint = run.get("fingerprint")
    if not isinstance(fingerprint, dict):
        invalid("run fingerprint is not an object")
    build = fingerprint.get("build")
    if (
        not isinstance(build, dict)
        or not text(build.get("revision"))
        or not text(build.get("fingerprint"))
    ):
        invalid("run fingerprint requires a build identity")
    schemas = fingerprint.get("schemas")
    if not isinstance(schemas, dict):
        invalid("run fingerprint requires schemas")
    if schemas.get("case") != SCHEMA_VERSION or schemas.get("workload") != SCENARIO_VERSION:
        unsupported(
            f"fingerprint schemas {schemas.get('case')!r}/{schemas.get('workload')!r}; "
            f"expected {SCHEMA_VERSION}/{SCENARIO_VERSION}"
        )
    for key in ("fixture", "platform", "limits", "clock", "sampling"):
        if not isinstance(fingerprint.get(key), dict):
            invalid("run fingerprint " + key + " is not an object")
    for key in ("source", "unit", "verified"):
        if key not in fingerprint["clock"]:
            invalid("run fingerprint clock is missing " + key)


def _scenario(scenario, configuration):
    if not isinstance(scenario, dict):
        invalid("scenario is not an object")
    if scenario.get("id") != SCENARIO_ID:
        invalid("unknown scenario identity")
    version = scenario.get("version")
    if version != SCENARIO_VERSION:
        unsupported(f"scenario version {version!r}; expected {SCENARIO_VERSION}")
    if scenario.get("seed") != str(configuration["seed"]):
        invalid("scenario seed disagrees with the run configuration")
    if scenario.get("deadline_ms") != configuration["deadline_ms"]:
        invalid("scenario deadline_ms disagrees with the run configuration")
    if scenario.get("observation_window_ms") != configuration["observation_window_ms"]:
        invalid("scenario observation_window_ms disagrees with the run configuration")
    if scenario.get("network") != configuration["network"]:
        invalid("scenario network disagrees with the run configuration")
    workload = scenario.get("workload")
    if not isinstance(workload, dict):
        invalid("scenario workload is not an object")
    for key in ("updates", "gap_ms", "delivery", "workflow"):
        if key not in workload:
            invalid("scenario workload is missing " + key)
    updates = workload["updates"]
    if (
        not isinstance(updates, list)
        or not updates
        or not all(isinstance(part, str) for part in updates)
    ):
        invalid("scenario workload updates must be a nonempty list of text")
    if not number(workload["gap_ms"]):
        invalid("scenario workload gap_ms must be a number")
    if workload["delivery"] != "immediate":
        invalid("the current source-driven scenario requires immediate delivery")
    if workload["workflow"] != configuration["workflow"]:
        invalid("scenario workflow disagrees with the run configuration")
    if "controls" in workload and not isinstance(workload["controls"], dict):
        invalid("scenario workload controls must be an object")
    response = scenario.get("response")
    if not isinstance(response, dict):
        invalid("scenario response is not an object")
    for key in ("start_ms", "final_ms", "delay_ms", "duplicate_final_ms", "final_text"):
        if key not in response:
            invalid("scenario response is missing " + key)
    for key in ("start_ms", "final_ms", "delay_ms", "duplicate_final_ms"):
        if not number(response[key]):
            invalid("scenario response " + key + " must be a number")
    if not text(response["final_text"]):
        invalid("scenario response final_text must be text")
    if response["final_text"] != "".join(updates):
        invalid("scenario response final_text must equal the scripted updates")
    last_update = response["start_ms"] + workload["gap_ms"] * (len(updates) - 1)
    if response["final_ms"] < last_update:
        invalid("scenario response final_ms precedes its last update")


def _environment(environment):
    if not isinstance(environment, dict):
        invalid("environment is not an object")
    for key in ("artifacts", "topology", "limits", "versions", "fixture", "clock"):
        if key not in environment:
            invalid("environment is missing " + key)
    for key in ("artifacts", "topology", "limits", "versions", "fixture"):
        if not isinstance(environment[key], dict):
            invalid("environment " + key + " is not an object")
    artifacts = environment["artifacts"]
    if not artifacts or not all(text(key) and text(value) for key, value in artifacts.items()):
        invalid("environment artifacts must map names to identifiers")
    topology = environment["topology"]
    if topology.get("kind") != "single-machine":
        unsupported("topology: only a single-machine capture is supported")
    if topology.get("clock") != "CLOCK_MONOTONIC":
        unsupported("topology clock; one CLOCK_MONOTONIC timeline is required")
    clock = environment["clock"]
    for key in ("source", "unit", "boot_id_verified", "namespace_verified", "producers"):
        if key not in clock:
            invalid("environment clock is missing " + key)
    if clock["source"] != "CLOCK_MONOTONIC":
        unsupported("clock source; only CLOCK_MONOTONIC is supported")
    if clock["unit"] != "ns":
        unsupported("clock unit; only integer nanoseconds are supported")
    if type(clock["boot_id_verified"]) is not bool or type(clock["namespace_verified"]) is not bool:
        invalid("clock verification flags must be booleans")
    producers = clock["producers"]
    if not isinstance(producers, list):
        invalid("clock producers must be a list")
    lifetimes = set()
    for producer in producers:
        if not isinstance(producer, dict) or not text(producer.get("producer")):
            invalid("clock producer entries need a producer role")
        if not text(producer.get("lifetime")):
            invalid("clock producer entries need a lifetime")
        if type(producer.get("verified")) is not bool:
            invalid("clock producer verified must be a boolean")
        if producer.get("clock") not in (None, clock["source"]):
            unsupported("clock source: a capture accepts one clock")
        if producer.get("unit") not in (None, clock["unit"]):
            unsupported("clock unit: a capture accepts one unit")
        if producer["lifetime"] in lifetimes:
            invalid("clock producer lifetime is duplicated")
        lifetimes.add(producer["lifetime"])
        if "reason" in producer and not isinstance(producer["reason"], str):
            invalid("clock producer reason must be text")
    if "network_probe" in environment:
        _network_probe(environment["network_probe"])
    if "network_counters" in environment and not isinstance(environment["network_counters"], dict):
        invalid("environment network_counters must be an object")
    for key in ("sampler", "resources"):
        if key in environment and not isinstance(environment[key], dict):
            invalid("environment " + key + " must be an object")
    origin = environment.get("capture_origin_ns")
    if origin is not None and not count(origin):
        invalid("capture_origin_ns must be a non-negative integer")


def _network_probe(probe):
    if not isinstance(probe, dict):
        invalid("network probe is not an object")
    for key in ("reference_ms", "host_ms", "client_ms"):
        samples = probe.get(key)
        if samples is None:
            continue
        if (
            not isinstance(samples, list)
            or len(samples) != NETWORK_PROBE_COUNT
            or not all(number(sample) and sample > 0 for sample in samples)
        ):
            invalid("network probe requires positive TCP RTT samples for " + key)


def _schedule(schedule, configuration):
    if not isinstance(schedule, dict):
        invalid("schedule is not an object")
    for key in ("seed", "rule", "slots"):
        if key not in schedule:
            invalid("schedule is missing " + key)
    if schedule["seed"] != str(configuration["seed"]):
        invalid("schedule seed disagrees with the run configuration")
    if schedule["rule"] != "alternating":
        invalid("schedule rule must be alternating")
    slots = schedule["slots"]
    if not isinstance(slots, list) or not slots:
        invalid("schedule slots must be a nonempty list")
    seen = set()
    for slot in slots:
        if not isinstance(slot, dict):
            invalid("schedule slot is not an object")
        for key in ("slot", "phase", "arm", "pair", "order", "planned_start_ms"):
            if key not in slot:
                invalid("schedule slot is missing " + key)
        if not count(slot["slot"]):
            invalid("schedule slot ordinal must be a non-negative integer")
        if slot["slot"] in seen:
            invalid("schedule slot ordinal is duplicated")
        seen.add(slot["slot"])
        if slot["phase"] not in PHASES:
            invalid("schedule slot has an unknown phase")
        if slot["arm"] not in SLOT_ARMS:
            invalid("schedule slot has an unknown arm")
        if not text(slot["pair"]):
            invalid("schedule slot pair must be text")
        if slot["order"] not in (0, 1):
            invalid("schedule slot order must be 0 or 1")
        if not number(slot["planned_start_ms"]):
            invalid("schedule slot planned_start_ms must be a number")
    measured = [slot for slot in slots if slot["phase"] == "measured"]
    warmup = [slot for slot in slots if slot["phase"] == "warmup"]
    if len(measured) != configuration["attempts"]:
        invalid("schedule measured slots disagree with the run configuration attempts")
    if len(warmup) != configuration["warmup_attempts"]:
        invalid("schedule warmup slots disagree with the run configuration warmup_attempts")
    workflow = configuration["workflow"]
    if workflow == "mixed-load":
        for phase in PHASES:
            phase_slots = [slot for slot in slots if slot["phase"] == phase]
            if len(phase_slots) % 2:
                invalid("mixed load requires an even number of slots in each phase")
            _counterbalanced(phase_slots, configuration["seed"])
        measured_arms = Counter(slot["arm"] for slot in measured)
        if measured_arms["idle"] != measured_arms["bulk"]:
            invalid("mixed load arms must have equal measured slot counts")
        if _per_arm_p95(configuration):
            if len(measured) < 40:
                invalid("per-arm P95 requires at least 40 planned measured slots")
            for arm in ARMS:
                if measured_arms[arm] < 20:
                    invalid("per-arm P95 requires at least 20 planned slots per arm")
    else:
        if any(slot["arm"] != ARM_WATCH for slot in slots):
            invalid("watch and recovery cases use the watch arm")
        if len({slot["arm"] for slot in slots}) != 1:
            invalid("non-mixed cases use a single watch arm")


def _per_arm_p95(configuration):
    return configuration.get("per_arm_p95") is True or configuration.get("p95_scope") == "per-arm"


def _counterbalanced(slots, seed):
    groups = {}
    for slot in slots:
        groups.setdefault(slot["pair"], []).append(slot)
    ordered = sorted(groups.items(), key=lambda item: min(entry["slot"] for entry in item[1]))
    first = "idle" if seed_parity(seed) == 0 else "bulk"
    other = "bulk" if first == "idle" else "idle"
    for index, (_pair, members) in enumerate(ordered):
        if len(members) != 2:
            invalid("mixed load requires exactly two slots per pair")
        expected = (first, other) if index % 2 == 0 else (other, first)
        by_order = sorted(members, key=lambda entry: entry["order"])
        if [entry["order"] for entry in by_order] != [0, 1]:
            invalid("mixed load pair slots need order 0 and 1")
        if tuple(entry["arm"] for entry in by_order) != expected:
            invalid("mixed load pair order is not counterbalanced")


def _attempts(attempts, schedule, configuration, scenario):
    if not isinstance(attempts, list):
        invalid("attempts must be a list")
    slots = {slot["slot"]: slot for slot in schedule["slots"]}
    identities = set()
    seen_slots = set()
    for attempt in attempts:
        if not isinstance(attempt, dict):
            invalid("attempt is not an object")
        for key in (
            "id",
            "slot",
            "phase",
            "arm",
            "status",
            "failure",
            "setup",
            "source",
            "outputs",
            "observation",
        ):
            if key not in attempt:
                invalid("attempt is missing " + key)
        if not text(attempt["id"]) or attempt["id"] in identities:
            invalid("attempt identity is missing or duplicated")
        identities.add(attempt["id"])
        if not count(attempt["slot"]) or attempt["slot"] not in slots:
            invalid("attempt slot is not in the persisted schedule")
        if attempt["slot"] in seen_slots:
            invalid("attempt slot is duplicated")
        seen_slots.add(attempt["slot"])
        slot = slots[attempt["slot"]]
        if (
            attempt["phase"] != slot["phase"]
            or attempt["arm"] != slot["arm"]
            or attempt.get("pair_id") != slot["pair"]
        ):
            invalid("attempt identity disagrees with its scheduled slot")
        if attempt["status"] not in SLOT_STATES:
            invalid("unknown attempt status")
        _attempt(attempt, configuration)
    if len(attempts) > len(slots):
        invalid("more attempts than scheduled slots")
    workflow = configuration["workflow"]
    if workflow == "mixed-load":
        expected = _expected_reads(scenario)
        for attempt in attempts:
            if attempt["arm"] != "bulk" or attempt["status"] not in (
                "measurement_entered",
                "finished",
            ):
                continue
            _attempt_reads(attempt, expected)


def slot_phase_status(status):
    order = {
        "planned": 0,
        "not_started": 0,
        "started": 1,
        "setup_failed": 1,
        "measurement_entered": 2,
        "finished": 3,
        "interrupted": 2,
    }
    return order[status]


def _expected_reads(scenario):
    """Scheduled read counts declared in the workload before execution.

    The current case-facts shape puts `history`, `attachment`, `pairing` and
    `exposure` directly on `scenario.workload` (that is what `scenario()`
    produces). The fixture mirrors those declarations under `controls` as a
    migration aid, so both locations are accepted with the top level winning.
    """
    workload = scenario["workload"]
    controls = workload.get("controls") or {}
    history = workload.get("history") or controls.get("history") or {}
    attachment = workload.get("attachment") or controls.get("attachment") or {}
    return {
        "history": len(history.get("start_ms") or []),
        "attachment": len(attachment.get("start_ms") or []),
    }


def _attempt(attempt, configuration):
    if not isinstance(attempt["failure"], dict):
        invalid("attempt failure must be an object")
    attribution = attempt["failure"].get("attribution")
    if attribution not in (None, *FAILURE_ATTRIBUTIONS):
        invalid("unknown failure attribution")
    if "reason" in attempt["failure"] and not isinstance(attempt["failure"]["reason"], str):
        invalid("failure reason must be text")
    if not isinstance(attempt["setup"], dict) or not isinstance(
        attempt["setup"].get("errors"), list
    ):
        invalid("attempt setup requires an errors list")
    if any(not isinstance(item, str) for item in attempt["setup"]["errors"]):
        invalid("setup errors must be text")
    _source(attempt["source"])
    _outputs(attempt["outputs"], attempt["source"])
    _observation(attempt["observation"], configuration, attempt["status"])
    if "recovery" in attempt:
        _recovery(attempt["recovery"])
    if "reads" in attempt:
        _reads(attempt["reads"])
    if "trace" in attempt:
        _attempt_trace(attempt["trace"])
    if attempt["status"] in ("finished", "measurement_entered") and not attempt["outputs"]:
        # A measured attempt may legitimately have no visible output; the
        # observation window, not an invented record, carries that fact.
        pass


def _source(source):
    if not isinstance(source, dict):
        invalid("attempt source is not an object")
    times = source.get("times_ms")
    sizes = source.get("sizes")
    if not isinstance(times, list) or not all(number(value) for value in times):
        invalid("attempt source times_ms must be numbers")
    if any(later < earlier for earlier, later in pairwise(times)):
        invalid("attempt source times must be ordered")
    if not isinstance(sizes, list) or not all(count(value) for value in sizes):
        invalid("attempt source sizes must be non-negative integers")
    if len(times) != len(sizes):
        invalid("attempt source times and sizes must have equal length")


def _outputs(outputs, source):
    if not isinstance(outputs, list):
        invalid("attempt outputs must be a list")
    previous = (-math.inf, -1)
    sizes = source["sizes"]
    times = source["times_ms"]
    cumulative = list(accumulate(sizes))
    for event in outputs:
        if not isinstance(event, dict):
            invalid("attempt output is not an object")
        for key in ("at_ms", "ordinal", "kind", "bytes", "prefix_bytes", "correct"):
            if key not in event:
                invalid("attempt output is missing " + key)
        if not number(event["at_ms"]):
            invalid("attempt output at_ms must be a number")
        if not count(event["ordinal"]):
            invalid("attempt output ordinal must be a non-negative integer")
        if event["kind"] not in OUTPUT_KINDS:
            invalid("unknown output kind")
        if not count(event["bytes"]):
            invalid("attempt output bytes must be a non-negative integer")
        if not count(event["prefix_bytes"]):
            invalid("attempt output prefix_bytes must be a non-negative integer")
        if type(event["correct"]) is not bool:
            invalid("attempt output correct must be a boolean")
        if "block" in event and not text(event["block"]):
            invalid("attempt output block must be text")
        order = (event["at_ms"], event["ordinal"])
        if order <= previous:
            invalid("attempt outputs must be ordered by time and ordinal")
        previous = order
        index = bisect_right(times, event["at_ms"])
        emitted = cumulative[index - 1] if index else 0
        if event["prefix_bytes"] > emitted:
            invalid("visible prefix exceeds the emitted source bytes")


def _observation(observation, configuration, status):
    if not isinstance(observation, dict):
        invalid("attempt observation is not an object")
    for key in ("started_ms", "ended_ms", "cutoff_ms", "early_stop"):
        if key not in observation:
            invalid("attempt observation is missing " + key)
    for key in ("started_ns", "ended_ns", "cutoff_ns"):
        if key in observation and observation[key] is not None and not count(observation[key]):
            invalid("attempt observation " + key + " must be a non-negative integer or null")
    if observation.get("started_ns") is not None and observation.get("ended_ns") is not None:
        if observation["ended_ns"] < observation["started_ns"]:
            invalid("attempt absolute observation end precedes its start")
    if observation.get("cutoff_ns") is not None:
        if (
            observation.get("started_ns") is not None
            and observation["cutoff_ns"] < observation["started_ns"]
        ):
            invalid("attempt absolute cutoff precedes its start")
        if (
            observation.get("ended_ns") is not None
            and observation["cutoff_ns"] > observation["ended_ns"]
        ):
            invalid("attempt absolute cutoff exceeds its observation end")
    for key in ("started_ms", "ended_ms", "cutoff_ms"):
        value = observation[key]
        if value is None:
            if status not in ("planned", "not_started"):
                invalid("attempt observation " + key + " is required after start")
            continue
        if not number(value):
            invalid("attempt observation " + key + " must be a number or null")
    started = observation.get("started_ms")
    ended = observation.get("ended_ms")
    cutoff = observation.get("cutoff_ms")
    if started is not None:
        if ended is not None and ended < started:
            invalid("attempt observation end precedes its start")
        if cutoff is not None:
            if cutoff < started:
                invalid("attempt cutoff precedes its start")
            if cutoff > configuration["deadline_ms"]:
                invalid("attempt cutoff must not exceed the deadline")
    if observation["early_stop"] not in EARLY_STOPS:
        invalid("unknown observation early_stop")


def _recovery(recovery):
    if not isinstance(recovery, dict):
        invalid("attempt recovery is not an object")
    for key in ("blackout_start_ms", "restored_ms", "milestones"):
        if key not in recovery:
            invalid("attempt recovery is missing " + key)
    if not number(recovery["blackout_start_ms"]) or not number(recovery["restored_ms"]):
        invalid("recovery boundaries must be numbers")
    if recovery["restored_ms"] <= recovery["blackout_start_ms"]:
        invalid("recovery restoration must follow its blackout start")
    milestones = recovery["milestones"]
    if not isinstance(milestones, dict):
        invalid("recovery milestones must be an object")
    for name, milestone in milestones.items():
        if name not in RECOVERY_MILESTONES:
            invalid("unknown recovery milestone " + name)
        if not isinstance(milestone, dict) or milestone.get("state") not in MILESTONE_STATES:
            invalid("recovery milestone needs a known state")
        if "at_ms" in milestone and not number(milestone["at_ms"]):
            invalid("recovery milestone at_ms must be a number")
        if milestone["state"] == "observed" and "at_ms" not in milestone:
            invalid("an observed recovery milestone needs at_ms")
        if "via" in milestone and milestone["via"] not in ("preview", "terminal", "history"):
            invalid("unknown recovery catch-up path")


def _reads(reads):
    if not isinstance(reads, list):
        invalid("attempt reads must be a list")
    identities = set()
    for read in reads:
        if not isinstance(read, dict):
            invalid("read observation is not an object")
        for key in (
            "id",
            "op",
            "scheduled_at_ms",
            "started_at_ms",
            "finished_at_ms",
            "deadline_ms",
            "pages",
            "messages",
            "bytes_expected",
            "bytes_verified",
            "physical_bytes",
            "route",
            "outcome",
            "verified",
            "token_repeats",
            "corrupt",
        ):
            if key not in read:
                invalid("read observation is missing " + key)
        if not text(read["id"]) or read["id"] in identities:
            invalid("read identity is missing or duplicated")
        identities.add(read["id"])
        if read["op"] not in ("history", "attachment"):
            invalid("unknown read operation")
        for key in ("scheduled_at_ms", "started_at_ms", "finished_at_ms", "deadline_ms"):
            value = read[key]
            if value is not None and not number(value):
                invalid("read " + key + " must be a number or null")
        if read["started_at_ms"] is not None and read["started_at_ms"] < read["scheduled_at_ms"]:
            invalid("a read cannot start before its scheduled time")
        if (
            read["started_at_ms"] is not None
            and read["finished_at_ms"] is not None
            and read["finished_at_ms"] < read["started_at_ms"]
        ):
            invalid("a read cannot finish before it starts")
        for key in ("pages", "messages", "bytes_expected", "bytes_verified", "physical_bytes"):
            if not count(read[key]):
                invalid("read " + key + " must be a non-negative integer")
        if read["route"] not in READ_ROUTES:
            invalid("unknown read route")
        if read["outcome"] not in READ_OUTCOMES:
            invalid("unknown read outcome")
        if type(read["verified"]) is not bool or type(read["corrupt"]) is not bool:
            invalid("read verified and corrupt must be booleans")
        if not count(read["token_repeats"]):
            invalid("read token_repeats must be a non-negative integer")
        if read["outcome"] == "completed" and read["bytes_verified"] != read["bytes_expected"]:
            invalid("a completed read must verify the expected bytes")
        code = read.get("error_code")
        if code is not None and (read["outcome"] != "product_error" or not valid_error_code(code)):
            invalid("invalid read error code")


def _attempt_reads(attempt, expected):
    reads = attempt.get("reads")
    if not isinstance(reads, list):
        invalid("a mixed-load bulk attempt requires read observations")
    if expected is None:
        return
    history = [read for read in reads if read["op"] == "history"]
    attachments = [read for read in reads if read["op"] == "attachment"]
    if len(history) != expected["history"]:
        invalid("mixed load requires an outcome for every scheduled history read")
    if len(attachments) != expected["attachment"]:
        invalid("mixed load requires an outcome for every scheduled attachment read")


def _attempt_trace(trace):
    if not isinstance(trace, dict):
        invalid("attempt trace is not an object")
    if "coverage" in trace:
        coverage = trace["coverage"]
        if not isinstance(coverage, dict):
            invalid("attempt trace coverage must be an object")
        for name, entry in coverage.items():
            if name not in COVERAGE_PATHS:
                invalid("unknown coverage path " + name)
            if not isinstance(entry, dict):
                invalid("coverage path entry must be an object")
            for key in ("required", "observed"):
                values = entry.get(key)
                if not isinstance(values, list) or any(not text(item) for item in values):
                    invalid("coverage " + key + " must be a list of event names")
            if type(entry.get("complete")) is not bool:
                invalid("coverage complete must be a boolean")
            if "inapplicable" in entry:
                inapplicable = entry["inapplicable"]
                if not isinstance(inapplicable, dict) or any(
                    not text(stage) or not text(reason) for stage, reason in inapplicable.items()
                ):
                    invalid("inapplicable stages require an evidence reason")
    if "loss" in trace and not isinstance(trace["loss"], dict):
        invalid("attempt trace loss must be an object")


def _trace(trace):
    if not isinstance(trace, dict):
        invalid("trace is not an object")
    if "complete" not in trace or type(trace["complete"]) is not bool:
        invalid("trace complete must be a boolean")
    for key in ("path", "checksum", "events_path"):
        if trace.get(key) is not None and not isinstance(trace[key], str):
            invalid("trace " + key + " must be text or null")
    for key in ("bytes", "cap_bytes"):
        if trace.get(key) is not None and not count(trace[key]):
            invalid("trace " + key + " must be a non-negative integer")
    if "losses" in trace:
        losses = trace["losses"]
        if not isinstance(losses, dict):
            invalid("trace losses must be an object")
        for key, value in losses.items():
            if not text(key) or not count(value):
                invalid("trace loss counters must be named non-negative integers")
    if "coverage" in trace and not isinstance(trace["coverage"], dict):
        invalid("trace coverage must be an object")


def _events(facts):
    events = facts.get("events")
    if events is None:
        trace = facts["trace"]
        events = trace.get("events") if isinstance(trace, dict) else None
    if events is None:
        return
    if not isinstance(events, list):
        invalid("typed events must be a list")
    for event in events:
        if not isinstance(event, dict):
            invalid("typed event is not an object")
        for key in ("producer", "event", "ts", "data"):
            if key not in event:
                invalid("typed event is missing " + key)
        if not text(event["producer"]):
            invalid("typed event producer must be text")
        if event["event"] not in EVENT_PRODUCERS:
            invalid("unknown typed event " + str(event["event"]))
        if event["producer"] not in EVENT_PRODUCERS[event["event"]]:
            invalid("typed event producer does not own its boundary")
        if not count(event["ts"]):
            invalid("typed event ts must be a non-negative integer")
        if not isinstance(event["data"], dict):
            invalid("typed event data must be an object")
        for field in event["data"]:
            if field in FORBIDDEN_FIELDS:
                invalid("typed event carries a forbidden field")
        if "v" in event and event["v"] != 1:
            unsupported(f"event schema {event['v']!r}; expected 1")


def _status(status):
    if not isinstance(status, dict) or status.get("state") not in STATUSES:
        invalid("status needs a known state")
    reasons = status.get("reasons")
    if not isinstance(reasons, list) or any(not isinstance(item, str) for item in reasons):
        invalid("status reasons must be text")
    if status["state"] != "complete" and not reasons:
        invalid("incomplete or invalid status must state its reasons")
    cleanup = status.get("cleanup")
    if not isinstance(cleanup, dict) or cleanup.get("result") not in CLEANUP_RESULTS:
        invalid("cleanup needs a verified or unverified result")
    if cleanup["result"] != "verified" and not text(cleanup.get("reason")):
        invalid("unverified cleanup must state a reason")
