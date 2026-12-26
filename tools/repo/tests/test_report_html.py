"""Top-line report statistics and filters account for every observed case outcome."""

import re
import shutil
import subprocess
from html.parser import HTMLParser

import pytest
from conftest import render

from repo.reports.model import STATUSES


class _ReportPage(HTMLParser):
    """Collect report stat cards, status-filter options and case rows."""

    def __init__(self):
        super().__init__(convert_charrefs=True)
        self.stats = []
        self.status_options = []
        self.rows = []
        self._stat = None
        self._stat_depth = 0
        self._field = None
        self._in_status_select = False
        self._option = None
        self._row = None
        self._in_row_code = False

    def handle_starttag(self, tag, attrs):
        attributes = dict(attrs)
        classes = (attributes.get("class") or "").split()
        if tag == "div":
            if self._stat is None and "stat" in classes:
                self._stat = {"title": "", "value": "", "filter": None}
                self._stat_depth = 1
                self.stats.append(self._stat)
            elif self._stat is not None:
                self._stat_depth += 1
                if "stat-title" in classes:
                    self._field = "title"
                elif "stat-value" in classes:
                    self._field = "value"
        elif tag == "button" and self._stat is not None:
            if "data-filter" in attributes:
                self._stat["filter"] = attributes["data-filter"]
        elif tag == "select" and attributes.get("id") == "status-filter":
            self._in_status_select = True
        elif tag == "option" and self._in_status_select:
            self._option = {
                "value": attributes.get("value", ""),
                "statuses": attributes.get("data-statuses"),
                "label": "",
            }
        elif tag == "tr" and "data-status" in attributes:
            self._row = {
                "id": attributes.get("id"),
                "module": attributes.get("data-module"),
                "status": attributes["data-status"],
                "case_id": "",
            }
            self.rows.append(self._row)
        elif tag == "code" and self._row is not None:
            self._in_row_code = True

    def handle_endtag(self, tag):
        if tag == "div":
            if self._field is not None:
                self._field = None
            if self._stat is not None:
                self._stat_depth -= 1
                if self._stat_depth <= 0:
                    self._stat = None
                    self._stat_depth = 0
        elif tag == "select":
            self._in_status_select = False
        elif tag == "option" and self._option is not None:
            self.status_options.append(self._option)
            self._option = None
        elif tag == "tr":
            self._row = None
        elif tag == "code":
            self._in_row_code = False

    def handle_data(self, data):
        if self._field is not None and self._stat is not None:
            self._stat[self._field] += data
        if self._option is not None:
            self._option["label"] += data
        if self._in_row_code and self._row is not None:
            self._row["case_id"] += data


def _report(statuses, *, complete=True):
    return {
        "schema_version": 1,
        "scopes": [
            {
                "project": "Probe",
                "completeness": "complete" if complete else "incomplete",
                "tests": [
                    {
                        "id": f"{status}-case",
                        "status": status,
                        "description": f"{status} probe case",
                    }
                    for status in statuses
                ],
            }
        ],
    }


def _parse(page):
    parser = _ReportPage()
    parser.feed(page)
    return parser


def _stats(parser):
    return {
        card["title"]: int(card["value"])
        for card in parser.stats
        if card["title"] != "Total duration"
    }


def _filter_statuses(parser, filter_value):
    options = {option["value"]: option for option in parser.status_options}
    assert filter_value in options, f"filter {filter_value!r} has no status-filter option"
    declared = options[filter_value]["statuses"]
    assert declared, f"filter {filter_value!r} does not declare the statuses it matches"
    return declared.split()


def _assert_top_line_filters_cover_cases(parser, stats):
    total_cards = [
        card for card in parser.stats if card["title"] in ("Test cases", "Known test cases")
    ]
    assert len(total_cards) == 1
    assert total_cards[0]["filter"] == "all"
    outcome_cards = [card for card in parser.stats if card["filter"] not in (None, "all")]
    rows = {row["case_id"]: row["status"] for row in parser.rows}
    partitions = {}
    for card in outcome_cards:
        statuses = _filter_statuses(parser, card["filter"])
        partitions[card["title"]] = statuses
        matched = {case_id for case_id, status in rows.items() if status in statuses}
        assert len(matched) == stats[card["title"]], (
            card["title"],
            stats[card["title"]],
            sorted(matched),
        )
    return outcome_cards, rows, partitions


def test_report_probe_top_line_stats_and_filters_cover_unresolved_outcomes():
    """The 1-each probe keeps interrupted/cancelled/todo/not_run reachable from the stats."""
    page = render(
        _report(["interrupted", "cancelled", "todo", "not_run", "passed"], complete=False)
    )
    parser = _parse(page)
    stats = _stats(parser)
    assert stats == {
        "Known test cases": 5,
        "Passed": 1,
        "Failed": 0,
        "Interrupted / Cancelled": 2,
        "Skipped / Blocked": 0,
        "Not run / Todo": 2,
        "Integration cases": 0,
        "Unit cases": 0,
    }
    outcome_cards, rows, partitions = _assert_top_line_filters_cover_cases(parser, stats)
    assert [card["title"] for card in outcome_cards] == [
        "Passed",
        "Failed",
        "Interrupted / Cancelled",
        "Skipped / Blocked",
        "Not run / Todo",
    ]
    assert rows == {
        "interrupted-case": "interrupted",
        "cancelled-case": "cancelled",
        "todo-case": "todo",
        "not_run-case": "not_run",
        "passed-case": "passed",
    }
    matched = {
        title: sorted(case_id for case_id, status in rows.items() if status in statuses)
        for title, statuses in partitions.items()
    }
    assert matched == {
        "Passed": ["passed-case"],
        "Failed": [],
        "Interrupted / Cancelled": ["cancelled-case", "interrupted-case"],
        "Skipped / Blocked": [],
        "Not run / Todo": ["not_run-case", "todo-case"],
    }
    assert set().union(*matched.values()) == set(rows)
    assert sum(stats[card["title"]] for card in outcome_cards) == stats["Known test cases"]


def test_report_top_line_partition_covers_every_status_and_sums_to_cases():
    """Every model status belongs to exactly one top-line bucket and filter option."""
    statuses = sorted(STATUSES)
    page = render(_report(statuses))
    parser = _parse(page)
    stats = _stats(parser)
    assert stats["Test cases"] == len(STATUSES)

    outcome_cards, rows, partitions = _assert_top_line_filters_cover_cases(parser, stats)
    flattened = [status for values in partitions.values() for status in values]
    assert sorted(flattened) == statuses
    assert set().union(*partitions.values()) == STATUSES
    assert sum(stats[card["title"]] for card in outcome_cards) == stats["Test cases"]

    options = {option["value"]: option for option in parser.status_options if option["value"]}
    for status in STATUSES:
        assert options[status]["statuses"] == status, status
    assert "attention" not in options
    assert rows == {f"{status}-case": status for status in statuses}
    assert set().union(
        *(
            {case_id for case_id, status in rows.items() if status in values}
            for values in partitions.values()
        )
    ) == set(rows)


def test_report_inline_javascript_parses(tmp_path):
    """Static HTML assertions cannot catch a syntax error in the generated filter script."""
    if not shutil.which("node"):
        pytest.skip("node unavailable")
    page = render(_report(sorted(STATUSES)))
    scripts = []
    for match in re.finditer(r"<script([^>]*)>(.*?)</script>", page, re.S):
        attributes, body = match.groups()
        if "application/json" in attributes or "src=" in attributes:
            continue
        scripts.append(body)
    assert len(scripts) >= 2
    for index, script in enumerate(scripts):
        source = tmp_path / f"report-inline-{index}.js"
        source.write_text(script)
        completed = subprocess.run(
            ["node", "--check", str(source)],
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert completed.returncode == 0, completed.stderr
