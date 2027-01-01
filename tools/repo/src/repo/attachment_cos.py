"""Metrics and results for the attachment storage acceptance harness."""

from __future__ import annotations

import argparse
import json
import re
from collections import Counter
from pathlib import Path

SAMPLE = re.compile(r"^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})?\s+(\S+)")
LABEL = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:[^"\\]|\\.)*)"')


def metric_sum(path: Path, metric: str, labels: dict[str, str]) -> int | float | None:
    def matches(raw: str) -> bool:
        actual = dict(LABEL.findall(raw))
        return all(actual.get(key) == value for key, value in labels.items())

    total = 0.0
    family_seen = False
    try:
        with path.open(errors="replace") as stream:
            for line in stream:
                if line.startswith("# TYPE "):
                    family_seen |= line.split()[2:3] == [metric]
                    continue
                sample = SAMPLE.match(line)
                if sample is None or sample[1] != metric:
                    continue
                family_seen = True
                if matches(sample[2] or ""):
                    try:
                        total += float(sample[3])
                    except ValueError:
                        continue
    except FileNotFoundError:
        return None
    if not family_seen:
        return None
    return int(total) if total.is_integer() else total


def results(out: Path, provenance_path: Path, exit_code: int, records: list[str]) -> None:
    try:
        provenance = json.loads(provenance_path.read_text())
    except FileNotFoundError:
        provenance = {}
    scenarios = []
    for record in records:
        name, status, reason = (record.split("|", 2) + ["", ""])[:3]
        scenarios.append({"name": name, "status": status, "reason": reason})
    if exit_code == 0 and not scenarios:
        raise ValueError("a passing result requires at least one scenario record")
    payload = {
        "result": "PASS" if exit_code == 0 else "FAIL",
        "exit_code": exit_code,
        "provenance": provenance,
        "scenarios": scenarios,
    }
    out.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n")
    counts = Counter(item["status"] for item in scenarios)
    print("SUMMARY " + " ".join(f"{key}={counts[key]}" for key in sorted(counts)))
    for item in scenarios:
        suffix = f" reason={item['reason']}" if item["reason"] else ""
        print(f"RESULT {item['name']}={item['status']}{suffix}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="kind", required=True)
    measure = commands.add_parser("metric-sum")
    measure.add_argument("path", type=Path)
    measure.add_argument("metric")
    measure.add_argument("labels", nargs="*")
    report = commands.add_parser("results")
    report.add_argument("out", type=Path)
    report.add_argument("provenance", type=Path)
    report.add_argument("exit_code", type=int)
    report.add_argument("records", nargs="*")
    args = parser.parse_args()
    if args.kind == "metric-sum":
        labels = dict(label.split("=", 1) for label in args.labels)
        value = metric_sum(args.path, args.metric, labels)
        print("NA" if value is None else value)
    else:
        try:
            results(args.out, args.provenance, args.exit_code, args.records)
        except (OSError, ValueError) as error:
            raise SystemExit(f"results: {error}") from error


if __name__ == "__main__":
    main()
