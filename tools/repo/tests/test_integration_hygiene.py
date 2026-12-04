"""Static hygiene guardrails for Linux integration test placement and fixtures."""

import ast
from pathlib import Path

from repo.integration_targets import LEAVES, collection_paths

ROOT = Path(__file__).resolve().parents[3]
PAIRING_FIXTURES = frozenset({"paired_device", "paired_client"})


def test_integration_cases_do_not_request_unused_pairing_fixtures():
    unused = []
    for rel_path in collection_paths("integration"):
        tree = ast.parse((ROOT / rel_path).read_text(encoding="utf-8"), filename=rel_path)
        for node in ast.walk(tree):
            if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                continue
            if not node.name.startswith("test_"):
                continue
            requested = [arg.arg for arg in node.args.args if arg.arg in PAIRING_FIXTURES]
            if not requested:
                continue
            referenced = {
                child.id
                for child in ast.walk(node)
                if isinstance(child, ast.Name) and isinstance(child.ctx, ast.Load)
            }
            for fixture in requested:
                if fixture not in referenced:
                    unused.append(f"{rel_path}::{node.name} ({fixture})")
    assert not unused, f"Remove unused pairing fixtures: {unused}"


def test_native_dsh_leaf_modules_declare_native_dsh_marker():
    unmarked = []
    for rel_path in LEAVES["native-dsh"].paths:
        text = (ROOT / rel_path).read_text(encoding="utf-8")
        if '"native-dsh"' not in text and "'native-dsh'" not in text:
            unmarked.append(rel_path)
    assert not unmarked, (
        "Modules in LEAVES['native-dsh'] must declare the native-dsh marker "
        f"(move FakeDSH suites to chain): {unmarked}"
    )
