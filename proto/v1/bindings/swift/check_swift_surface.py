#!/usr/bin/env python3
"""Swift-visible drift check for the mobile surface.

iOS does not import generated Swift protobuf types; it imports the UniFFI
`WhaleReinMobile` module, so the meaningful Swift contract is the flat
`MobileError` surface and its mapping from every wire `ErrorCode`.

The check fails when:

* a wire `ErrorCode` in ``proto/v1/error_codes.json`` has no recorded Swift
  classification in ``proto/v1/bindings/swift/ios-surface.json``;
* a recorded Swift case is absent from the hand-written extension file, or no
  longer returns the case's stable code;
* a wire `ErrorCode` has no explicit ``ErrorCode::from_wire`` arm in
  ``crates/core/src/app_state/error.rs``, or the arm's mapped Rust variant is
  not returned as the recorded ``swiftCase`` by ``AppStateBridge.appErrorCode``;
* the generated Swift module exists but a required symbol is missing.

A recorded ``follow-up`` status means the current flat enum cannot express the
wire action yet (for example ``protocol_version_incompatible`` must become an
upgrade prompt, not a retryable ``unavailable``). It is reported, not silently
ignored, and a new code cannot join it without an explicit snapshot edit.

Usage:
  check_swift_surface.py [--root DIR]
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

ERROR_CODES_REL = "proto/v1/error_codes.json"
SURFACE_REL = "proto/v1/bindings/swift/ios-surface.json"
SCHEMA = "whalerein/ios-surface/v1"
RUST_ERROR_REL = "crates/core/src/app_state/error.rs"
SWIFT_BRIDGE_REL = "apps/ios/WhaleRein/Bridge/AppStateBridge.swift"


def load(root: Path) -> tuple[dict, dict]:
    codes = json.loads((root / ERROR_CODES_REL).read_text(encoding="utf-8"))
    surface = json.loads((root / SURFACE_REL).read_text(encoding="utf-8"))
    if surface.get("schema") != SCHEMA:
        raise SystemExit(f"{SURFACE_REL} has an unexpected schema")
    return codes, surface


def from_wire_mappings(rust_text: str) -> dict[str, str]:
    """Parse ``ErrorCode::from_wire`` wire names into Rust variants."""
    start = rust_text.find("pub fn from_wire(code: &str) -> Self")
    if start == -1:
        raise ValueError(f"{RUST_ERROR_REL} has no from_wire function")
    body = rust_text[start:]
    end = body.find("\n    }")
    if end != -1:
        body = body[:end]
    mappings: dict[str, str] = {}
    for names, variant in re.findall(
        r'((?:"[a-z_]+"\s*\|\s*)*"[a-z_]+")\s*=>\s*Self::([A-Za-z0-9_]+)',
        body,
        re.S,
    ):
        for name in re.findall(r'"([a-z_]+)"', names):
            mappings[name] = variant
    return mappings


def swift_variant_mappings(swift_text: str) -> dict[str, str]:
    """Parse ``AppStateBridge.appErrorCode`` variant -> Swift case."""
    start = swift_text.find("static func appErrorCode(_ code: ErrorCode)")
    if start == -1:
        raise ValueError(f"{SWIFT_BRIDGE_REL} has no appErrorCode mapping")
    body = swift_text[start:]
    end = body.find("static func errorKey")
    if end != -1:
        body = body[:end]
    mappings: dict[str, str] = {}
    for cases, returned in re.findall(
        r"case\s+([^:]+):\s*return\s+\.([A-Za-z0-9_]+)", body, re.S
    ):
        for variant in re.findall(r"\.([A-Za-z0-9_]+)", cases):
            mappings[variant] = returned
    return mappings


def lower_camel(rust_variant: str) -> str:
    return rust_variant[:1].lower() + rust_variant[1:]


def check(root: Path) -> dict:
    codes, surface = load(root)
    entries = surface["errorCodes"]
    problems: list[str] = []
    follow_ups: list[str] = []
    names = [entry["name"] for entry in codes["codes"]]
    for name in names:
        entry = entries.get(name)
        if entry is None:
            problems.append(f"wire code {name} has no Swift classification")
            continue
        if entry.get("status") not in ("mapped", "follow-up"):
            problems.append(f"{name} has invalid status {entry.get('status')!r}")
        if entry.get("status") == "follow-up":
            follow_ups.append(name)
    for name in entries:
        if name not in names:
            problems.append(f"stale Swift classification for removed wire code {name}")

    swift_file = root / surface["swiftErrorFile"]
    if not swift_file.is_file():
        problems.append(f"missing Swift error enum {surface['swiftErrorFile']}")
    else:
        text = swift_file.read_text(encoding="utf-8")
        for name, entry in entries.items():
            swift_case = entry["swiftCase"]
            if not re.search(rf"\bcase\s+{re.escape(swift_case)}\b", text):
                problems.append(f"{name} maps to missing Swift case {swift_case}")

    rust_file = root / RUST_ERROR_REL
    bridge_file = root / SWIFT_BRIDGE_REL
    if not rust_file.is_file():
        problems.append(f"missing Core app error mapping {RUST_ERROR_REL}")
    if not bridge_file.is_file():
        problems.append(f"missing Swift error mapping {SWIFT_BRIDGE_REL}")
    if rust_file.is_file() and bridge_file.is_file():
        wire_map = from_wire_mappings(rust_file.read_text(encoding="utf-8"))
        swift_map = swift_variant_mappings(bridge_file.read_text(encoding="utf-8"))
        for name, entry in entries.items():
            variant = wire_map.get(name)
            if variant is None:
                problems.append(f"{name} has no explicit from_wire mapping")
                continue
            swift_case = entry["swiftCase"]
            variant_case = swift_map.get(lower_camel(variant))
            if variant_case is None:
                problems.append(
                    f"{name} maps to Swift-unmapped ErrorCode variant {variant}"
                )
            elif variant_case != swift_case:
                problems.append(
                    f"{name} maps to Swift case {variant_case}, recorded {swift_case}"
                )

    generated = root / surface["generatedSwiftFile"]
    generated_present = generated.is_file()
    if generated_present:
        module = generated.read_text(encoding="utf-8", errors="replace")
        for symbol in surface["requiredGeneratedSymbols"]:
            if symbol not in module:
                problems.append(f"generated Swift module is missing {symbol}")
    if problems:
        raise SystemExit("Swift surface drift:\n" + "\n".join(f"  - {item}" for item in problems))
    return {
        "codes": len(entries),
        "followUps": sorted(follow_ups),
        "generatedSwiftChecked": generated_present,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[4])
    args = parser.parse_args(argv)
    result = check(args.root.resolve())
    generated = "checked" if result["generatedSwiftChecked"] else "not built; checked in-tree surface only"
    print(
        f"Swift surface drift check passed ({result['codes']} wire codes, "
        f"{len(result['followUps'])} recorded follow-ups, generated module {generated})"
    )
    if result["followUps"]:
        print("recorded follow-ups: " + ", ".join(result["followUps"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
