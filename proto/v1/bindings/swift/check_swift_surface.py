#!/usr/bin/env python3
"""Swift-visible drift check for the mobile error surface.

iOS imports the UniFFI ``WhaleReinMobile`` module instead of generated Swift
protobuf types. The current Swift error surface is the generated ``ErrorCode``
and its one presentation mapping:

* ``proto/v1/error_codes.json`` lists the wire error codes and their action;
* Core maps each wire code to an ``ErrorCode`` variant in
  ``crates/core/src/app_state/error.rs::ErrorCode::from_wire``;
* ``apps/ios/WhaleRein/Presentation/L10nKeys.swift`` maps every ``ErrorCode``
  variant exhaustively to an ``L10nKey`` case in ``ErrorCode.errorKey(surface:)``
  (the base ``switch self``; the preceding cloud sign-in/service tuple switch
  only overrides wording for those surfaces and falls through for the rest);
* ``proto/v1/bindings/swift/ios-surface.json`` records the expected ``L10nKey``
  case (``swiftCase``) for every wire code.

The check fails when:

* a wire ``ErrorCode`` in ``proto/v1/error_codes.json`` has no recorded
  classification in ``ios-surface.json``, or a recorded ``wireAction`` drifts
  from ``error_codes.json``;
* a wire ``ErrorCode`` has no explicit ``ErrorCode::from_wire`` arm in Core;
* the Swift ``ErrorCode.errorKey`` base switch lacks a case for a Core
  ``ErrorCode`` variant, uses a ``default`` arm (which would hide a new wire
  code), or maps a variant to a different ``L10nKey`` case than recorded;
* a recorded ``swiftCase`` is not a defined ``L10nKey`` case;
* the generated Swift module exists but a required symbol is missing.

A recorded ``follow-up`` status means the wire action or recovery wording
recorded in ``error_codes.json`` still presents through a generic ``L10nKey``
(for example ``restart_pairing`` showing ``errorCancelled``, or
``policy_denied`` showing ``errorSecurity``). It is reported, not silently
ignored, and a new wire code cannot join it without an explicit snapshot edit.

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
SCHEMA = "whalerein/ios-surface/v2"
RUST_ERROR_REL = "crates/core/src/app_state/error.rs"


def load(root: Path) -> tuple[dict, dict]:
    codes = json.loads((root / ERROR_CODES_REL).read_text(encoding="utf-8"))
    surface = json.loads((root / SURFACE_REL).read_text(encoding="utf-8"))
    if surface.get("schema") != SCHEMA:
        raise SystemExit(
            f"{SURFACE_REL} has schema {surface.get('schema')!r}, expected {SCHEMA!r}"
        )
    return codes, surface


def _matching_brace(text: str, open_index: int) -> int:
    """Return the index of the ``}`` matching the ``{`` at ``open_index``."""
    depth = 0
    index = open_index
    in_line_comment = False
    in_block_comment = False
    in_string = False
    escaped = False
    while index < len(text):
        char = text[index]
        nxt = text[index + 1] if index + 1 < len(text) else ""
        if in_line_comment:
            if char == "\n":
                in_line_comment = False
            index += 1
            continue
        if in_block_comment:
            if char == "*" and nxt == "/":
                in_block_comment = False
                index += 2
                continue
            index += 1
            continue
        if in_string:
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == "/" and nxt == "/":
            in_line_comment = True
            index += 2
            continue
        if char == "/" and nxt == "*":
            in_block_comment = True
            index += 2
            continue
        if char == '"':
            in_string = True
        elif char == "{":
            depth += 1
        elif char == "}":
            depth -= 1
            if depth == 0:
                return index
        index += 1
    raise ValueError("unbalanced braces")


def _block_body(text: str, marker: str, description: str) -> str:
    stripped = _strip_comments(text)
    start = stripped.find(marker)
    if start == -1:
        raise ValueError(f"{description} not found")
    open_index = stripped.find("{", start + len(marker))
    if open_index == -1:
        raise ValueError(f"{description} has no body")
    close_index = _matching_brace(stripped, open_index)
    return stripped[open_index + 1 : close_index]


def _strip_comments(text: str) -> str:
    """Replace Swift/Rust comments with spaces, preserving newlines."""
    out: list[str] = []
    index = 0
    in_line_comment = False
    in_block_comment = False
    in_string = False
    escaped = False
    while index < len(text):
        char = text[index]
        nxt = text[index + 1] if index + 1 < len(text) else ""
        if in_line_comment:
            if char == "\n":
                in_line_comment = False
                out.append(char)
            else:
                out.append(" ")
            index += 1
            continue
        if in_block_comment:
            if char == "*" and nxt == "/":
                in_block_comment = False
                out.extend((" ", " "))
                index += 2
                continue
            out.append("\n" if char == "\n" else " ")
            index += 1
            continue
        if in_string:
            out.append(char)
            if escaped:
                escaped = False
            elif char == "\\":
                escaped = True
            elif char == '"':
                in_string = False
            index += 1
            continue
        if char == "/" and nxt == "/":
            in_line_comment = True
            out.extend((" ", " "))
            index += 2
            continue
        if char == "/" and nxt == "*":
            in_block_comment = True
            out.extend((" ", " "))
            index += 2
            continue
        if char == '"':
            in_string = True
        out.append(char)
        index += 1
    return "".join(out)


def rust_error_variants(rust_text: str) -> list[str]:
    """Parse Core's ``ErrorCode`` enum variants."""
    body = _block_body(
        rust_text, "pub enum ErrorCode", f"{RUST_ERROR_REL}'s ErrorCode enum"
    )
    variants: list[str] = []
    for line in _strip_comments(body).splitlines():
        match = re.match(r"([A-Z][A-Za-z0-9_]*)\s*,?\s*$", line.strip())
        if match:
            variants.append(match.group(1))
    if not variants:
        raise ValueError(f"{RUST_ERROR_REL}'s ErrorCode enum has no variants")
    return variants


def from_wire_mappings(rust_text: str) -> dict[str, str]:
    """Parse ``ErrorCode::from_wire`` wire names into Rust variants."""
    body = _block_body(
        rust_text,
        "pub fn from_wire(code: &str) -> Self",
        f"{RUST_ERROR_REL}'s from_wire function",
    )
    mappings: dict[str, str] = {}
    for names, variant in re.findall(
        r'((?:"[a-z0-9_]+"\s*\|\s*)*"[a-z0-9_]+")\s*=>\s*Self::([A-Za-z0-9_]+)',
        _strip_comments(body),
        re.DOTALL,
    ):
        for name in re.findall(r'"([a-z0-9_]+)"', names):
            mappings[name] = variant
    if not mappings:
        raise ValueError(f"{RUST_ERROR_REL}'s from_wire function has no mappings")
    return mappings


def swift_key_cases(swift_key_text: str, key_file: str) -> set[str]:
    """Parse the cases of the Swift ``L10nKey`` enum."""
    body = _block_body(
        swift_key_text, "enum L10nKey", f"{key_file}'s L10nKey enum"
    )
    cases: set[str] = set()
    for line in _strip_comments(body).splitlines():
        stripped = line.strip()
        if not stripped.startswith("case "):
            continue
        labels = stripped[len("case ") :].split("=", 1)[0]
        for label in labels.split(","):
            name = label.strip()
            if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", name):
                cases.add(name)
    if not cases:
        raise ValueError(f"{key_file}'s L10nKey enum has no cases")
    return cases


def swift_error_key_mappings(
    swift_text: str, mapping_file: str
) -> tuple[dict[str, str], list[str]]:
    """Parse ``ErrorCode.errorKey(surface:)`` variant -> ``L10nKey`` case.

    Only the base ``switch self`` is read; the preceding ``(surface, self)``
    tuple switch overrides Cloud wording and falls through to this mapping.
    """
    extension_body = _block_body(
        swift_text, "extension ErrorCode", f"{mapping_file}'s ErrorCode extension"
    )
    marker = "func errorKey(surface:"
    start = extension_body.find(marker)
    if start == -1:
        raise ValueError(f"{mapping_file} has no errorKey(surface:) mapping")
    open_index = extension_body.find("{", start)
    if open_index == -1:
        raise ValueError(f"{mapping_file}'s errorKey(surface:) has no body")
    close_index = _matching_brace(extension_body, open_index)
    function_body = _strip_comments(extension_body[open_index + 1 : close_index])

    switch_match = re.search(r"switch\s+self\s*\{", function_body)
    if switch_match is None:
        raise ValueError(
            f"{mapping_file}'s errorKey(surface:) has no exhaustive `switch self` mapping"
        )
    switch_open = function_body.find("{", switch_match.start())
    switch_close = _matching_brace(function_body, switch_open)
    switch_body = function_body[switch_open + 1 : switch_close]

    problems: list[str] = []
    if re.search(r"(?m)^\s*default\s*:", switch_body):
        problems.append(
            f"{mapping_file}'s ErrorCode.errorKey base switch has a default arm; "
            "add an explicit L10nKey case for every ErrorCode variant instead"
        )

    mappings: dict[str, str] = {}
    for labels, key_case in re.findall(
        r"case\s+([^:]+?)\s*:\s*(?:\n\s*)?(?:return\s+)?\.([A-Za-z_][A-Za-z0-9_]*)",
        switch_body,
        re.DOTALL,
    ):
        if re.search(r"\bwhere\b", labels):
            problems.append(
                f"{mapping_file}'s ErrorCode.errorKey has a conditional case arm "
                f"({labels.strip()}); the base mapping must be unconditional"
            )
            continue
        variants = re.findall(r"\.([A-Za-z_][A-Za-z0-9_]*)", labels)
        if not variants:
            problems.append(
                f"{mapping_file}'s ErrorCode.errorKey case arm {labels.strip()!r} "
                "does not name an ErrorCode variant"
            )
            continue
        for variant in variants:
            previous = mappings.get(variant)
            if previous is not None and previous != key_case:
                problems.append(
                    f"{mapping_file}'s ErrorCode.{variant} maps to both "
                    f".{previous} and .{key_case}"
                )
            mappings[variant] = key_case
    if not mappings:
        raise ValueError(
            f"{mapping_file}'s errorKey(surface:) maps no ErrorCode variants"
        )
    return mappings, problems


def lower_camel(rust_variant: str) -> str:
    return rust_variant[:1].lower() + rust_variant[1:]


def check(root: Path) -> dict:
    codes, surface = load(root)
    entries = surface["errorCodes"]
    problems: list[str] = []
    follow_ups: list[str] = []
    names = [entry["name"] for entry in codes["codes"]]
    actions = {entry["name"]: entry.get("action") for entry in codes["codes"]}
    for name in names:
        entry = entries.get(name)
        if entry is None:
            problems.append(f"wire code {name} has no Swift classification")
            continue
        if entry.get("status") not in ("mapped", "follow-up"):
            problems.append(f"{name} has invalid status {entry.get('status')!r}")
        if entry.get("status") == "follow-up":
            follow_ups.append(name)
        if entry.get("wireAction") != actions[name]:
            problems.append(
                f"{name} records wireAction {entry.get('wireAction')!r}, "
                f"error_codes.json says {actions[name]!r}"
            )
    for name in entries:
        if name not in names:
            problems.append(f"stale Swift classification for removed wire code {name}")

    mapping_rel = surface.get("swiftMappingFile", "")
    key_rel = surface.get("swiftKeyFile", "")
    mapping_file = root / mapping_rel if mapping_rel else None
    key_file = root / key_rel if key_rel else None

    key_cases: set[str] | None = None
    if not key_rel or key_file is None:
        problems.append("ios-surface.json has no swiftKeyFile")
    elif not key_file.is_file():
        problems.append(f"missing Swift L10nKey enum {key_rel}")
    else:
        try:
            key_cases = swift_key_cases(
                key_file.read_text(encoding="utf-8"), key_rel
            )
        except ValueError as error:
            problems.append(str(error))

    for name, entry in entries.items():
        swift_case = entry.get("swiftCase")
        if not isinstance(swift_case, str) or not swift_case:
            problems.append(f"{name} has no recorded swiftCase")
        elif key_cases is not None and swift_case not in key_cases:
            problems.append(
                f"{name} records L10nKey case {swift_case!r} that is not defined in {key_rel}"
            )

    rust_file = root / RUST_ERROR_REL
    wire_map: dict[str, str] = {}
    variants: list[str] = []
    rust_parsed = False
    if not rust_file.is_file():
        problems.append(f"missing Core app error mapping {RUST_ERROR_REL}")
    else:
        rust_text = rust_file.read_text(encoding="utf-8")
        try:
            wire_map = from_wire_mappings(rust_text)
            variants = rust_error_variants(rust_text)
            rust_parsed = True
        except ValueError as error:
            problems.append(str(error))

    swift_map: dict[str, str] = {}
    swift_parsed = False
    if not mapping_rel or mapping_file is None:
        problems.append("ios-surface.json has no swiftMappingFile")
    elif not mapping_file.is_file():
        problems.append(f"missing Swift error mapping {mapping_rel}")
    else:
        try:
            swift_map, mapping_problems = swift_error_key_mappings(
                mapping_file.read_text(encoding="utf-8"), mapping_rel
            )
            swift_parsed = True
            problems.extend(mapping_problems)
        except ValueError as error:
            problems.append(str(error))

    if swift_parsed:
        for variant in variants:
            swift_case = lower_camel(variant)
            if swift_case not in swift_map:
                problems.append(
                    f"Swift ErrorCode.errorKey mapping is missing {swift_case}"
                )
        if key_cases is not None:
            for swift_case, key_case in swift_map.items():
                if key_case not in key_cases:
                    problems.append(
                        f"Swift ErrorCode.errorKey maps {swift_case} to "
                        f"undefined L10nKey .{key_case}"
                    )

    if rust_parsed and swift_parsed:
        for name, entry in entries.items():
            variant = wire_map.get(name)
            if variant is None:
                problems.append(f"{name} has no explicit from_wire mapping")
                continue
            swift_case = lower_camel(variant)
            actual = swift_map.get(swift_case)
            recorded = entry.get("swiftCase")
            if actual is None:
                problems.append(
                    f"{name} maps to Swift-unmapped ErrorCode variant {swift_case}"
                )
            elif actual != recorded:
                problems.append(
                    f"{name} maps to Swift L10nKey .{actual}, recorded .{recorded}"
                )

    unique_problems = list(dict.fromkeys(problems))
    if unique_problems:
        raise SystemExit(
            "Swift surface drift:\n"
            + "\n".join(f"  - {item}" for item in unique_problems)
        )

    generated_rel = surface.get("generatedSwiftFile", "")
    generated = root / generated_rel if generated_rel else None
    generated_present = generated is not None and generated.is_file()
    if generated_present:
        module = generated.read_text(encoding="utf-8", errors="replace")
        for symbol in surface.get("requiredGeneratedSymbols", []):
            if symbol not in module:
                problems.append(f"generated Swift module is missing {symbol}")
    if problems:
        raise SystemExit(
            "Swift surface drift:\n" + "\n".join(f"  - {item}" for item in problems)
        )
    return {
        "codes": len(entries),
        "variants": len(variants),
        "followUps": sorted(follow_ups),
        "generatedSwiftChecked": generated_present,
    }


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[4])
    args = parser.parse_args(argv)
    result = check(args.root.resolve())
    generated = (
        "checked"
        if result["generatedSwiftChecked"]
        else "not built; checked in-tree surface only"
    )
    print(
        f"Swift surface drift check passed ({result['codes']} wire codes, "
        f"{result['variants']} Core variants, {len(result['followUps'])} recorded "
        f"follow-ups, generated module {generated})"
    )
    if result["followUps"]:
        print("recorded follow-ups: " + ", ".join(result["followUps"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
