"""Declarative UI flow graphs and semantic state ordering for the snapshot gallery."""

from __future__ import annotations

import re

# Lifecycle progression tiers so states within a screen or component read in a
# natural happy-path -> intermediate -> degraded -> error order rather than A-Z.
_STATE_TIERS: tuple[tuple[str, ...], ...] = (
    ("startup-loading", "loading", "restoring", "idle-loading", "catalog-loading", "host-loading"),
    (
        "empty",
        "no-sessions",
        "project-empty",
        "empty-no-hosts",
        "empty-no-sessions",
        "filtered-empty",
        "search-empty",
        "host-no-hosts",
        "sessions-without-projects",
    ),
    (
        "idle",
        "default",
        "signed-out",
        "cloud-signed-out",
        "not-downloaded",
        "agent-selection",
        "standalone-unset",
        "off",
    ),
    (
        "starting",
        "requesting",
        "scanner-requesting",
        "authorizing",
        "completing",
        "pending",
        "preparing",
        "waiting",
        "applying",
        "submitting",
        "export-preparing",
        "cloud-signing-out",
        "cloud-sign-out-pending",
    ),
    (
        "connecting",
        "auto-connecting",
        "ready-connecting",
        "scanner-authorized",
        "clipboard-pill",
        "manual-link-drawer",
        "ca-drawer",
    ),
    (
        "ready",
        "runtime-ready",
        "live",
        "healthy",
        "content",
        "loaded",
        "active",
        "connected",
        "authorized-connected",
        "cloud-signed-in",
        "cloud-production-active",
        "standalone",
        "standalone-active",
        "confirmed",
        "succeeded",
        "plain",
        "markdown",
        "overview-idle",
        "single-item",
    ),
    (
        "running",
        "overview-running",
        "working",
        "thinking",
        "queued",
        "unread",
        "needs-confirmation",
        "streaming",
        "in-progress",
        "editing",
        "multiline",
        "selected",
        "expanded",
        "multi-item",
        "all-stacked",
    ),
    (
        "degraded",
        "reconnecting",
        "stale",
        "warning",
        "archived",
        "overview-cached",
        "long-overflow",
        "too-large",
        "folded",
    ),
    (
        "offline",
        "host-offline",
        "agent-offline",
        "not-running",
        "unavailable",
        "denied",
        "scanner-denied",
        "camera-unavailable",
        "expired",
        "revoked",
        "abandoned",
        "interrupted",
        "unknown",
    ),
    (
        "failed",
        "error",
        "sign-in-error",
        "refresh-failed",
        "host-failed",
        "export-failed",
        "forget-failure",
        "configuration-failure",
        "upgrade-required",
        "cold-launch",
        "terminal",
    ),
)

_TOKEN_RANK: dict[str, int] = {}
for _tier_index, _tokens in enumerate(_STATE_TIERS):
    for _token_index, _token in enumerate(_tokens):
        _TOKEN_RANK[_token] = _tier_index * 100 + _token_index

_FALLBACK_RANK = len(_STATE_TIERS) * 100


def state_rank(state: str) -> tuple[int, str]:
    """Return a deterministic lifecycle sort key for a snapshot state slug."""
    normalized = (state or "").strip().lower()
    if normalized in _TOKEN_RANK:
        return (_TOKEN_RANK[normalized], normalized)
    best = _FALLBACK_RANK
    for token, rank in _TOKEN_RANK.items():
        if normalized.startswith(token + "-") or normalized.endswith("-" + token):
            if rank < best:
                best = rank
    if best == _FALLBACK_RANK:
        parts = [part for part in re.split(r"[-_]+", normalized) if part]
        for part in parts:
            rank = _TOKEN_RANK.get(part)
            if rank is not None and rank < best:
                best = rank
    return (best, normalized)


def _node(
    node_id: str,
    kind: str,
    component: str,
    *,
    title: str,
    col: int,
    row: int,
    default_state: str = "",
    sheets: tuple[dict[str, str], ...] = (),
) -> dict[str, object]:
    return {
        "id": node_id,
        "kind": kind,
        "component": component,
        "title": title,
        "col": col,
        "row": row,
        "defaultState": default_state,
        "sheets": list(sheets),
    }


def _edge(
    source: str,
    target: str,
    label: str = "",
    *,
    style: str = "primary",
    target_state: str = "",
) -> dict[str, str]:
    return {
        "from": source,
        "to": target,
        "label": label,
        "style": style,
        "targetState": target_state,
    }


def _sheet(component: str, title: str, *, default_state: str = "") -> dict[str, str]:
    return {
        "kind": "sheet",
        "component": component,
        "title": title,
        "defaultState": default_state,
    }


FLOW_DEFINITIONS: tuple[dict[str, object], ...] = (
    {
        "id": "ios-onboarding",
        "platform": "ios",
        "title": "Onboarding & entry",
        "description": (
            "Cloud and Standalone entry paths from the welcome screen: Cloud "
            "auto-connects a sole online Host, falls back to the computer directory, "
            "and Standalone pairs a device. Both converge on sessions."
        ),
        "nodes": [
            _node(
                "cloud-welcome",
                "screen",
                "cloud-welcome",
                title="Welcome",
                col=0,
                row=0,
                default_state="signed-out",
            ),
            _node(
                "cloud-progress",
                "screen",
                "cloud-sign-in-progress",
                title="Sign-in progress",
                col=1,
                row=0,
                default_state="starting",
            ),
            _node(
                "cloud-auto",
                "screen",
                "cloud-auto-connecting",
                title="Auto-connecting",
                col=2,
                row=0,
                default_state="auto-connecting",
            ),
            _node(
                "cloud-dir",
                "screen",
                "cloud-directory",
                title="Cloud directory",
                col=3,
                row=0,
                default_state="loaded",
            ),
            _node(
                "standalone-pair",
                "screen",
                "standalone-pairing",
                title="Standalone pairing",
                col=1,
                row=1,
                default_state="scanner-authorized",
            ),
            _node(
                "pair-confirm",
                "sheet",
                "pairing-confirmation",
                title="Pairing confirmation",
                col=2,
                row=1,
                default_state="pending",
            ),
            _node(
                "sessions",
                "screen",
                "session-list",
                title="Sessions",
                col=4,
                row=0,
                default_state="content",
            ),
        ],
        "edges": [
            _edge("cloud-welcome", "cloud-progress", "Sign in with Cloud"),
            _edge("cloud-progress", "cloud-auto", "Authorized"),
            _edge(
                "cloud-progress",
                "cloud-dir",
                "Multiple or offline hosts",
                style="branch",
            ),
            _edge("cloud-auto", "sessions", "Auto-connect sole host"),
            _edge(
                "cloud-auto",
                "cloud-dir",
                "Show all hosts / connect failed",
                style="branch",
            ),
            _edge("cloud-dir", "sessions", "Select host"),
            _edge("cloud-welcome", "standalone-pair", "Use Standalone", style="branch"),
            _edge("standalone-pair", "pair-confirm", "Scan / paste", style="branch"),
            _edge("pair-confirm", "sessions", "Approve", style="branch"),
        ],
    },
    {
        "id": "ios-sessions-conversation",
        "platform": "ios",
        "title": "Sessions & conversation",
        "description": (
            "Navigating host sessions and project groupings into a conversation, "
            "with loading, empty, and reconnect/unavailable branches."
        ),
        "nodes": [
            _node(
                "session-list",
                "screen",
                "session-list",
                title="Session list",
                col=0,
                row=0,
                default_state="content",
                sheets=(
                    _sheet("session-projects-sheet", "Projects directory", default_state="content"),
                    _sheet("host-agents", "Host agents", default_state="all-states"),
                    _sheet("session-create", "New session", default_state="agent-selection"),
                    _sheet("session-details", "Session details", default_state="overview-running"),
                ),
            ),
            _node(
                "projects",
                "screen",
                "session-list-projects",
                title="Projects overview",
                col=1,
                row=1,
                default_state="content",
            ),
            _node(
                "project-sessions",
                "screen",
                "project-sessions",
                title="Project sessions",
                col=2,
                row=1,
                default_state="content",
                sheets=(
                    _sheet("session-create", "New session", default_state="directory-recent"),
                    _sheet(
                        "session-create-remote-browser",
                        "Host directory browser",
                        default_state="workspace",
                    ),
                    _sheet("session-details", "Session details", default_state="overview-idle"),
                ),
            ),
            _node(
                "conv-loading",
                "screen",
                "conversation-loading",
                title="Loading",
                col=1,
                row=0,
                default_state="loading",
            ),
            _node(
                "conv-empty",
                "screen",
                "conversation-empty",
                title="Empty",
                col=2,
                row=0,
                default_state="empty",
            ),
            _node(
                "conv-live",
                "screen",
                "conversation-transcript",
                title="Live conversation",
                col=3,
                row=0,
                default_state="live",
                sheets=(
                    _sheet(
                        "composer-options",
                        "Model & effort",
                        default_state="active-models-efforts",
                    ),
                    _sheet("pending-queue-edit", "Queue edit", default_state="editing"),
                    _sheet(
                        "attachment-preview-sheet",
                        "Attachment preview",
                        default_state="markdown-preview",
                    ),
                    _sheet(
                        "remote-file-browser",
                        "Remote file browser",
                        default_state="multi-select-workspace",
                    ),
                    _sheet(
                        "composer-draft-preview",
                        "Pre-send preview",
                        default_state="remote-reference-metadata",
                    ),
                ),
            ),
            _node(
                "image-lightbox",
                "screen",
                "image-lightbox",
                title="Image viewer",
                col=3,
                row=2,
                default_state="single-image",
            ),
            _node(
                "conv-reconnecting",
                "screen",
                "conversation-reconnecting",
                title="Reconnecting",
                col=4,
                row=0,
                default_state="reconnecting",
            ),
            _node(
                "conv-unavailable",
                "screen",
                "conversation-unavailable",
                title="Unavailable",
                col=4,
                row=1,
                default_state="unavailable",
            ),
        ],
        "edges": [
            _edge("session-list", "conv-loading", "Open session"),
            _edge("conv-loading", "conv-empty", "No messages"),
            _edge("conv-empty", "conv-live", "First turn"),
            _edge("session-list", "projects", "Projects tab", style="branch"),
            _edge("projects", "project-sessions", "Open project", style="branch"),
            _edge("project-sessions", "conv-live", "Open session", style="branch"),
            _edge("conv-live", "image-lightbox", "Tap image"),
            _edge("conv-live", "conv-reconnecting", "Link drop", style="branch"),
            _edge("conv-live", "conv-unavailable", "Ended / offline", style="branch"),
            _edge("conv-reconnecting", "conv-unavailable", "Timed out", style="branch"),
        ],
    },
    {
        "id": "ios-settings-hub",
        "platform": "ios",
        "title": "Settings & diagnostics",
        "description": (
            "Settings fan-out into service configuration, Standalone device "
            "management, support export and diagnostics; sign-out, switch-service "
            "and forget-device confirmations are attributed to the screen that "
            "presents them."
        ),
        "nodes": [
            _node(
                "settings",
                "screen",
                "settings",
                title="Settings",
                col=0,
                row=0,
                default_state="cloud-signed-in",
            ),
            _node(
                "service",
                "screen",
                "settings-service",
                title="Service settings",
                col=1,
                row=0,
                default_state="cloud-production-active",
            ),
            _node(
                "devices",
                "screen",
                "settings-device-management",
                title="Device management",
                col=1,
                row=1,
                default_state="idle",
            ),
            _node(
                "support",
                "screen",
                "settings-support",
                title="Support & export",
                col=1,
                row=2,
                default_state="idle",
            ),
            _node(
                "diagnostics",
                "sheet",
                "diagnostics",
                title="Diagnostics",
                col=2,
                row=2,
                default_state="idle-loading",
            ),
            _node(
                "confirm-alert",
                "sheet",
                "settings-confirmation-alert",
                title="Confirmation alert",
                col=2,
                row=0,
                default_state="sign-out-cloud",
            ),
        ],
        "edges": [
            _edge("settings", "service", "Service"),
            _edge("settings", "devices", "Devices (Standalone)", style="branch"),
            _edge("settings", "support", "Support", style="branch"),
            _edge(
                "settings",
                "confirm-alert",
                "Sign out",
                style="branch",
                target_state="sign-out-cloud",
            ),
            _edge(
                "service",
                "confirm-alert",
                "Switch service",
                style="branch",
                target_state="switch-service",
            ),
            _edge(
                "devices",
                "confirm-alert",
                "Forget device",
                style="branch",
                target_state="forget-device",
            ),
            _edge("support", "diagnostics", "View logs", style="branch"),
        ],
    },
    {
        "id": "ios-root-blocking",
        "platform": "ios",
        "title": "Root & blocking states",
        "description": (
            "Startup gate branching into keychain lock, revoked recovery, "
            "or the split-view root placeholder."
        ),
        "nodes": [
            _node(
                "root",
                "screen",
                "root-view",
                title="Root view",
                col=0,
                row=0,
                default_state="restoring",
            ),
            _node(
                "keychain",
                "screen",
                "keychain-locked",
                title="Keychain locked",
                col=1,
                row=0,
                default_state="cold-launch",
            ),
            _node(
                "revoked",
                "screen",
                "revoked-device",
                title="Revoked device",
                col=1,
                row=1,
                default_state="standalone-pair",
            ),
            _node(
                "placeholder",
                "screen",
                "conversation-root-placeholder",
                title="Root placeholder",
                col=1,
                row=2,
                default_state="ready",
            ),
        ],
        "edges": [
            _edge("root", "keychain", "Keychain locked", style="branch"),
            _edge("root", "revoked", "Device revoked", style="branch"),
            _edge("root", "placeholder", "Ready (split view)"),
        ],
    },
    {
        "id": "hub-overview",
        "platform": "hub",
        "title": "Hub windows & self-hosted pairing",
        "description": (
            "Main Hub settings window branching to Advanced diagnostics, "
            "self-hosted server enrollment modal, and Standalone device pairing."
        ),
        "nodes": [
            _node(
                "settings",
                "screen",
                "settings",
                title="Hub settings",
                col=0,
                row=0,
                default_state="cloud-ready",
            ),
            _node(
                "advanced",
                "screen",
                "advanced",
                title="Advanced",
                col=1,
                row=0,
                default_state="cloud",
            ),
            _node(
                "enroll",
                "sheet",
                "enroll-modal",
                title="Enroll server modal",
                col=1,
                row=1,
                default_state="empty",
            ),
            _node(
                "pairing",
                "screen",
                "pairing",
                title="Pair a device",
                col=2,
                row=1,
                default_state="waiting",
            ),
        ],
        "edges": [
            _edge("settings", "advanced", "Advanced"),
            _edge("settings", "enroll", "Connect self-hosted", style="branch"),
            _edge("settings", "pairing", "Pair new device", style="branch"),
            _edge("enroll", "pairing", "Pair first phone", style="branch"),
            _edge("advanced", "enroll", "Change server / CA", style="branch"),
            _edge("pairing", "advanced", "Open Advanced settings", style="branch"),
        ],
    },
)


def _pick_preferred_variant(records: list[dict[str, object]]) -> str:
    """Choose the default variant band for a component group."""
    ordered = sorted(
        records,
        key=lambda record: (
            record["band"]["order"],
            record["band"]["key"],
            record["anchor"],
        ),
    )
    return str(ordered[0]["item"].get("variant") or "")


def _pick_default_anchor(
    states: list[dict[str, str]],
    preferred_state: str,
) -> str:
    if preferred_state:
        for entry in states:
            if entry["state"] == preferred_state:
                return entry["anchor"]
    return states[0]["anchor"]


def _state_anchor(node: dict[str, object], state: str) -> str:
    """Return the anchor for a specific state, falling back to the node default."""
    if state:
        for entry in node["states"]:
            if entry["state"] == state:
                return entry["anchor"]
    return str(node["defaultAnchor"])


def _resolve_states(
    records: list[dict[str, object]],
    preferred_variant: str = "",
) -> list[dict[str, str]]:
    if not records:
        return []
    variant = preferred_variant or _pick_preferred_variant(records)
    chosen = [r for r in records if str(r["item"].get("variant") or "") == variant]
    if not chosen:
        chosen = records
    by_state: dict[str, dict[str, object]] = {}
    for record in chosen:
        state = str(record["item"].get("state") or "")
        by_state.setdefault(state, record)
    ordered = sorted(by_state.values(), key=lambda r: state_rank(str(r["item"].get("state") or "")))
    return [
        {
            "state": str(record["item"].get("state") or ""),
            "anchor": str(record["anchor"]),
            "status": str(record["status"]),
            "image": str(record["refs"].get("reference") or record["refs"].get("actual") or ""),
        }
        for record in ordered
    ]


def _compact_grid(nodes: list[dict[str, object]]) -> tuple[int, int]:
    """Compact sparse column/row indices after filtering missing nodes."""
    cols = sorted({int(node["col"]) for node in nodes})
    rows = sorted({int(node["row"]) for node in nodes})
    col_map = {value: idx for idx, value in enumerate(cols)}
    row_map = {value: idx for idx, value in enumerate(rows)}
    for node in nodes:
        node["col"] = col_map[int(node["col"])]
        node["row"] = row_map[int(node["row"])]
    return len(cols), len(rows)


def build_continuity(records: list[dict[str, object]]) -> dict[str, object]:
    """Compute resolved UI flow graphs and per-snapshot continuity links."""
    by_component: dict[tuple[str, str, str], list[dict[str, object]]] = {}
    by_state_group: dict[tuple[str, str, str, str, str], list[dict[str, object]]] = {}
    by_variant_group: dict[tuple[str, str, str, str, str], list[dict[str, object]]] = {}

    for record in records:
        item = record["item"]
        platform = str(record["platform"])
        bucket = str(record["bucket"])
        kind = str(record["kind"])
        component = str(item.get("component") or "")
        state = str(item.get("state") or "")
        variant = str(item.get("variant") or "")
        by_component.setdefault((platform, kind, component), []).append(record)
        by_state_group.setdefault((platform, bucket, kind, component, variant), []).append(record)
        by_variant_group.setdefault((platform, bucket, kind, component, state), []).append(record)

    resolved_flows: list[dict[str, object]] = []
    flow_nav_by_component: dict[tuple[str, str, str], dict[str, object]] = {}

    for definition in FLOW_DEFINITIONS:
        platform = str(definition["platform"])
        resolved_nodes: list[dict[str, object]] = []
        node_by_id: dict[str, dict[str, object]] = {}
        for raw_node in definition["nodes"]:
            key = (platform, str(raw_node["kind"]), str(raw_node["component"]))
            matches = by_component.get(key)
            if not matches:
                continue
            states = _resolve_states(matches)
            if not states:
                continue
            default_anchor = _pick_default_anchor(states, str(raw_node.get("defaultState") or ""))
            resolved_sheets: list[dict[str, str]] = []
            for sheet in raw_node.get("sheets") or []:
                sheet_matches = by_component.get(
                    (platform, str(sheet["kind"]), str(sheet["component"]))
                )
                if not sheet_matches:
                    continue
                sheet_states = _resolve_states(sheet_matches)
                if not sheet_states:
                    continue
                resolved_sheets.append(
                    {
                        "title": str(sheet["title"]),
                        "component": str(sheet["component"]),
                        "anchor": _pick_default_anchor(
                            sheet_states, str(sheet.get("defaultState") or "")
                        ),
                    }
                )
            node = {
                "id": str(raw_node["id"]),
                "kind": str(raw_node["kind"]),
                "component": str(raw_node["component"]),
                "title": str(raw_node["title"]),
                "col": int(raw_node["col"]),
                "row": int(raw_node["row"]),
                "defaultAnchor": default_anchor,
                "states": states,
                "sheets": resolved_sheets,
            }
            resolved_nodes.append(node)
            node_by_id[node["id"]] = node
        if len(resolved_nodes) < 2:
            continue
        resolved_edges: list[dict[str, str]] = []
        for edge in definition["edges"]:
            source = str(edge["from"])
            target = str(edge["to"])
            if source not in node_by_id or target not in node_by_id:
                continue
            target_state = str(edge.get("targetState") or "")
            resolved_edges.append(
                {
                    "from": source,
                    "to": target,
                    "label": str(edge.get("label") or ""),
                    "style": str(edge.get("style") or "primary"),
                    "targetState": target_state,
                    "targetAnchor": _state_anchor(node_by_id[target], target_state),
                }
            )
        cols, rows = _compact_grid(resolved_nodes)
        resolved_flows.append(
            {
                "id": str(definition["id"]),
                "platform": platform,
                "title": str(definition["title"]),
                "description": str(definition["description"]),
                "cols": cols,
                "rows": rows,
                "nodes": resolved_nodes,
                "edges": resolved_edges,
            }
        )
        # Populate multi-branch incoming/outgoing links for Lightbox navigation.
        for node in resolved_nodes:
            comp_key = (platform, str(node["kind"]), str(node["component"]))
            nav = flow_nav_by_component.setdefault(
                comp_key,
                {"flowTitle": str(definition["title"]), "prev": [], "next": [], "sheets": []},
            )
            if not nav["sheets"] and node["sheets"]:
                nav["sheets"] = list(node["sheets"])
        for edge in resolved_edges:
            src = node_by_id[edge["from"]]
            dst = node_by_id[edge["to"]]
            src_nav = flow_nav_by_component[(platform, str(src["kind"]), str(src["component"]))]
            dst_nav = flow_nav_by_component[(platform, str(dst["kind"]), str(dst["component"]))]
            out_link = {
                "title": str(dst["title"]),
                "action": edge["label"],
                "anchor": edge["targetAnchor"],
            }
            in_link = {
                "title": str(src["title"]),
                "action": edge["label"],
                "anchor": str(src["defaultAnchor"]),
            }
            if all(link["anchor"] != out_link["anchor"] for link in src_nav["next"]):
                src_nav["next"].append(out_link)
            if all(link["anchor"] != in_link["anchor"] for link in dst_nav["prev"]):
                dst_nav["prev"].append(in_link)

    continuity_by_anchor: dict[str, dict[str, object]] = {}
    for record in records:
        item = record["item"]
        platform = str(record["platform"])
        bucket = str(record["bucket"])
        kind = str(record["kind"])
        component = str(item.get("component") or "")
        state = str(item.get("state") or "")
        variant = str(item.get("variant") or "")

        state_peers = sorted(
            by_state_group[(platform, bucket, kind, component, variant)],
            key=lambda peer: (state_rank(str(peer["item"].get("state") or "")), peer["anchor"]),
        )
        variant_peers = sorted(
            by_variant_group[(platform, bucket, kind, component, state)],
            key=lambda peer: (peer["band"]["order"], peer["band"]["key"], peer["anchor"]),
        )
        continuity_by_anchor[str(record["anchor"])] = {
            "states": [
                {
                    "state": str(peer["item"].get("state") or ""),
                    "anchor": str(peer["anchor"]),
                    "status": str(peer["status"]),
                }
                for peer in state_peers
            ],
            "variants": [
                {
                    "label": str(peer["band"]["label"]),
                    "variant": str(peer["item"].get("variant") or ""),
                    "anchor": str(peer["anchor"]),
                }
                for peer in variant_peers
            ],
            "flow": flow_nav_by_component.get((platform, kind, component)),
        }

    return {"flows": resolved_flows, "byAnchor": continuity_by_anchor}
