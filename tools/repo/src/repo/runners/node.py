"""Native test execution and measurement."""

from __future__ import annotations

import json
import re
import shlex
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from ..diagnostics import redact, sanitize
from . import blocked_missing_tool
from .coverage import CoverageResult


def name_pattern(selector, anchored=False):
    """Match encoded ID substrings against native, unescaped full names.

    An unqualified substring can start/end inside a two-character escape:
    `1child` also matches `/child`, and a trailing `~` matches `~` or `/`.
    """

    def decode(text):
        parts = []
        index = 0
        while index < len(text):
            char = text[index]
            if char == "~":
                if index + 1 == len(text):
                    parts.append("[~/]")
                elif text[index + 1] in "01":
                    parts.append(re.escape("~" if text[index + 1] == "0" else "/"))
                    index += 1
                else:
                    return None
            else:
                parts.append(re.escape(" " if char == "/" else char))
            index += 1
        return "".join(parts)

    candidates = [decode(selector)]
    if not anchored and selector.startswith(("0", "1")):
        suffix = decode(selector[1:])
        if suffix is not None:
            candidates.append(re.escape("~" if selector[0] == "0" else "/") + suffix)
    alternatives = [pattern for pattern in candidates if pattern is not None]
    if not alternatives:
        return "(?!)"
    return ("^" if anchored else "") + "(?:" + "|".join(alternatives) + ")"


def collect(project, runner, execute=False, only=None, coverage=False):
    scope = {
        "project": project.name,
        "tests": [],
        "coverage": [],
        "completeness": "incomplete",
        "note": "",
        "exit_code": None,
    }
    if not execute:
        scope["note"] = "Node static case listing is unsupported; tests were not executed."
        return scope
    reporter = Path(__file__).parent.parent / "assets" / "node-reporter.mjs"
    files = sorted(
        {
            p
            for directory in ("test", "tests")
            for pattern in ("*.test.js", "*.test.cjs", "*.test.mjs")
            for p in (project.path / directory).rglob(pattern)
            if "snapshots" not in p.relative_to(project.path / directory).parts
        }
    )
    if not files:
        scope["note"] = "No supported *.test.js entry points; scope not collected."
        return scope
    rel_paths = [(path, path.relative_to(project.path).as_posix()) for path in files]
    if not only:
        batches = [(files, None)]
    elif "::" in only:
        location, raw_name = only.split("::", 1)
        matched = [path for path, rel in rel_paths if location in rel]
        if not matched:
            scope["completeness"] = "complete"
            return scope
        # Native full names use spaces; canonical IDs encode each path segment.
        batches = [(matched, name_pattern(raw_name, anchored=True))]
    else:
        path_matched = [path for path, rel in rel_paths if only in rel]
        remaining = [path for path, rel in rel_paths if only not in rel]
        batches = []
        if path_matched:
            batches.append((path_matched, None))
        if remaining:
            batches.append((remaining, name_pattern(only)))
    browser_coverage = coverage and project.coverage_source == "browser"
    flags = []
    if coverage and not browser_coverage:
        script = json.loads(project.manifest.read_text()).get("scripts", {}).get("test", "")
        flags = [flag for flag in shlex.split(script) if flag.startswith("--test-coverage-")]
        flags = ["--experimental-test-coverage", *flags]
    browser_measurement = None
    results = []
    with TemporaryDirectory(prefix="whalerein-node-coverage-") as directory:
        coverage_file = Path(directory) / "browser.json"
        for batch_files, batch_filter in batches:
            result = runner.run(
                [
                    "node",
                    "--test",
                    *flags,
                    *(["--test-name-pattern", batch_filter] if batch_filter else []),
                    "--test-reporter",
                    str(reporter),
                    *map(str, batch_files),
                ],
                project.path,
                quiet=True,
                env={"WHALEREIN_BROWSER_COVERAGE": str(coverage_file) if browser_coverage else ""},
                timeout=1800,
            )
            results.append(result)
            if result.missing:
                scope["exit_code"] = result.returncode
                return blocked_missing_tool(scope, "node")
            if result.returncode == 130:
                break
        if browser_coverage:
            try:
                browser_measurement = json.loads(coverage_file.read_text())
            except (OSError, ValueError):
                pass
    if any(r.returncode == 130 for r in results):
        scope["exit_code"] = 130
    else:
        scope["exit_code"] = next((r.returncode for r in results if r.returncode), 0)
    failed_results = [r for r in results if not r.ok]
    if failed_results:
        scope["errors"] = [
            sanitize(r.tail()) or "Native test execution failed" for r in failed_results
        ]
    events = []
    try:
        events = [json.loads(line) for result in results for line in result.stdout.splitlines()]
        summaries = [e for e in events if e.get("summary") and (not e.get("file"))]
        previous_nesting = {}
        for index, event in enumerate(events):
            file = event.get("file")
            nesting = event.get("nesting", 0) or 0
            parent = previous_nesting.get(file, -1) > nesting
            if not event.get("summary"):
                previous_nesting[file] = nesting
            if (
                not event.get("summary")
                and not event.get("coverage")
                and event.get("type") != "suite"
            ):
                scope["tests"].append(
                    {
                        "id": redact(f"{event.get('file')}:{event.get('line')}::{event['name']}"),
                        "status": event["status"],
                        **(
                            {"duration_ms": event["duration_ms"]}
                            if isinstance(event.get("duration_ms"), (int, float))
                            else {}
                        ),
                        "nesting": event.get("nesting"),
                        "native_type": event.get("type"),
                        "event_index": index,
                        "node_role": "case",
                        "has_children": parent,
                        **(
                            {
                                "diagnostics": [
                                    {"phase": "test", "message": sanitize(event["error"])}
                                ]
                            }
                            if event.get("error")
                            else {}
                        ),
                        **(
                            {"skip_reason": sanitize(event["skip_reason"])}
                            if event.get("skip_reason")
                            else {}
                        ),
                    }
                )
        if len(summaries) == len(batches):
            observed = Counter(c["status"] for c in scope["tests"])
            total_tests = sum(s["counts"]["tests"] for s in summaries)
            if total_tests == len(scope["tests"]) and all(
                sum(s["counts"].get(key, 0) for s in summaries) == observed[key]
                for key in ("passed", "failed", "skipped", "todo", "cancelled")
            ):
                scope["completeness"] = "complete"
    except (ValueError, KeyError, AttributeError, TypeError):
        scope["note"] = "Malformed Node reporter stream. "
    if only:
        file_nodes = {
            f"{event.get('file')}:{event.get('line')}::{event.get('name')}"
            for event in events
            if isinstance(event, dict)
            and event.get("name") == event.get("file")
            and (event.get("status") == "passed")
        }
        scope["tests"] = [case for case in scope["tests"] if case["id"] not in file_nodes]
        scope["tests"] = [
            case
            for case in scope["tests"]
            if not (
                case["status"] == "skipped"
                and "test name does not match pattern" in case.get("skip_reason", "")
            )
        ]
    for case in scope["tests"]:
        index = case["event_index"]
        event = events[index]
        parents = []
        level = event.get("nesting", 0) or 0
        for later in events[index + 1 :]:
            if (
                later.get("file") == event.get("file")
                and not later.get("summary")
                and not later.get("coverage")
                and (later.get("nesting", 0) or 0) < level
            ):
                parents.insert(0, later["name"])
                level = later.get("nesting", 0) or 0
        file = event.get("file") or "unknown"
        path = Path(file)
        if path.is_absolute() and path.is_relative_to(project.path):
            file = path.relative_to(project.path).as_posix()
        case["name"] = " ".join([*parents, event["name"]])
        case["source"] = file
        case["line"] = event.get("line")
        segments = [
            part.replace("~", "~0").replace("/", "~1") for part in [*parents, event["name"]]
        ]
        case["id"] = file + "::" + "/".join(segments)
    if len({case["id"] for case in scope["tests"]}) != len(scope["tests"]):
        scope["completeness"] = "incomplete"
        scope["errors"] = ["Duplicate Node test identity; use unique names within each parent"]
    if coverage:
        measured = CoverageResult(project.name, "node", project.rel)
        measurements = [event["coverage"] for event in events if "coverage" in event]
        if browser_coverage:
            if isinstance(browser_measurement, dict):
                total = browser_measurement.get("totalLineCount")
                covered = browser_measurement.get("coveredLineCount")
                if (
                    type(total) is int
                    and type(covered) is int
                    and 0 <= covered <= total
                    and total > 0
                ):
                    measured.total = total
                    measured.covered = covered
                    measured.percent = covered / total * 100
            if measured.percent is None:
                measured.error = "Missing or empty browser line coverage"
        elif len(measurements) == 1:
            summary = measurements[0]
            total = summary.get("totalLineCount")
            covered = summary.get("coveredLineCount")
            percent = summary.get("coveredLinePercent")
            # Node reports 100% over an empty file table when it instruments no
            # first-party modules (for example when every loaded file lives
            # under `test/`). Treat zero measured lines as a failed measurement
            # instead of a passing gate.
            if (
                type(total) is int
                and type(covered) is int
                and 0 <= covered <= total
                and total > 0
                and isinstance(percent, (int, float))
            ):
                measured.percent = percent
                measured.covered = covered
                measured.total = total
            else:
                measured.error = "Missing or empty native Node line coverage"
        else:
            measured.error = "Missing native Node coverage event"
        if failed_results:
            measured.error = "Coverage execution failed"
        scope["coverage"].append({**measured.as_dict(), "unit": "lines", "phase": "test_execution"})
    scope["note"] += "Native Node test nodes (including parent tests), suites excluded."
    return scope


def steps(project, action):
    from ..toolchain import Step

    scripts = json.loads(project.manifest.read_text()).get("scripts", {})
    names = (
        [name for name in ("fmt:check", "lint") if name in scripts]
        if action == "check"
        else [action]
    )
    return [Step(f"{project.id}: {name}", ("pnpm", "run", name), project.path) for name in names]
