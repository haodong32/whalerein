"""Results writer contract for the attachment object E2E harness."""

from __future__ import annotations

import json

import pytest

from repo import attachment_cos


def test_results_rejects_a_passing_verdict_with_no_scenarios(tmp_path):
    out = tmp_path / "results.json"
    with pytest.raises(ValueError, match="at least one scenario record"):
        attachment_cos.results(out, tmp_path / "missing-provenance.json", 0, [])
    assert not out.exists(), "a rejected empty PASS must not leave results.json behind"


def test_results_writes_a_passing_verdict_with_its_scenario_records(tmp_path):
    out = tmp_path / "results.json"
    attachment_cos.results(
        out,
        tmp_path / "missing-provenance.json",
        0,
        ["baseline|PASS|", "image|BLOCKED|dependency"],
    )
    payload = json.loads(out.read_text())
    assert payload["result"] == "PASS"
    assert payload["exit_code"] == 0
    assert payload["scenarios"] == [
        {"name": "baseline", "status": "PASS", "reason": ""},
        {"name": "image", "status": "BLOCKED", "reason": "dependency"},
    ]


def test_results_keeps_failing_empty_evidence_when_the_run_already_failed(tmp_path):
    out = tmp_path / "results.json"
    attachment_cos.results(out, tmp_path / "missing-provenance.json", 1, [])
    payload = json.loads(out.read_text())
    assert payload["result"] == "FAIL"
    assert payload["exit_code"] == 1
    assert payload["scenarios"] == []
