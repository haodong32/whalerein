"""Offline image-first HTML gallery for golden snapshot results."""

from __future__ import annotations

import base64
import functools
import hashlib
import html
import json
import os
import shlex
import shutil
import struct
import subprocess
import sys
import tempfile
import webbrowser
from collections import Counter
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from string import Template
from urllib.parse import quote, urlsplit

from .model import atomic_write
from .snapshot_flows import build_continuity, state_rank

BUCKETS = (
    "01-root",
    "02-onboarding",
    "03-sessions",
    "04-conversation",
    "05-composer-controls",
    "06-rich-content",
    "07-settings",
    "hub-01-settings",
    "hub-02-pairing",
    "hub-03-advanced",
    "hub-04-enroll-modal",
)
BUCKET_TITLES = {
    "01-root": "Root and overlays",
    "02-onboarding": "Onboarding and pairing",
    "03-sessions": "Sessions and projects",
    "04-conversation": "Conversation and runtime",
    "05-composer-controls": "Composer and controls",
    "06-rich-content": "Rich content",
    "07-settings": "Settings and diagnostics",
    "hub-01-settings": "Hub settings & agents",
    "hub-02-pairing": "Hub standalone pairing",
    "hub-03-advanced": "Hub advanced & diagnostics",
    "hub-04-enroll-modal": "Hub self-hosted enrollment",
}
PLATFORM_TITLES = {"ios": "iOS", "hub": "Hub", "android": "Android"}
KINDS = ("screen", "sheet", "component")
KIND_TITLES = {"screen": "Screens", "sheet": "Sheets & Alerts", "component": "Components"}
KIND_SHORT = {"screen": "Screens", "sheet": "Sheets", "component": "Components"}
STATUS_TITLES = {"matched": "Matched", "changed": "Changed", "failed": "Failed", "new": "New"}
STATUS_CLASSES = {
    "matched": "badge-success",
    "changed": "badge-warning",
    "failed": "badge-error",
    "new": "badge-info",
}
STATUS_PRIORITY = {"changed": 0, "failed": 1, "new": 2, "matched": 3}
ATTENTION = {"changed", "failed", "new"}
FORM_FACTORS = {
    "iphone": "iPhone",
    "ipad": "iPad",
    "desktop": "Desktop",
    "narrow": "Narrow 360px",
}
THEMES = {"light": "Light", "dark": "Dark"}
FONT_SIZES = {"largefont": "Large font"}
FORM_FACTOR_ORDER = {"iphone": 0, "ipad": 1, "desktop": 2, "narrow": 3}
THEME_ORDER = {"light": 0, "dark": 1}
FONT_ORDER = {"default": 0, "largefont": 1}
UNKNOWN_BAND_ORDER = (len(FORM_FACTOR_ORDER), len(THEME_ORDER), len(FONT_ORDER))
ARTIFACT_RELATIVE = Path(".local-docs") / "snapshots"
REFERENCE_RELATIVE = Path("apps") / "ios" / "WhaleReinSnapshotTests" / "__Snapshots__"
HUB_REFERENCE_RELATIVE = Path("host") / "desktop" / "ui" / "test" / "__Snapshots__"


def artifact_root(repo_root):
    """Resolve the snapshot artifact root, honoring the harness override."""
    override = os.environ.get("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT")
    if override:
        return Path(override).expanduser().resolve()
    return (Path(repo_root) / ARTIFACT_RELATIVE).resolve()


def reference_root(repo_root):
    """Resolve the golden reference root, honoring the harness override."""
    override = os.environ.get("WHALEREIN_SNAPSHOT_REFERENCE_ROOT")
    if override:
        return Path(override).expanduser().resolve()
    return (Path(repo_root) / REFERENCE_RELATIVE).resolve()


def reference_roots(repo_root):
    """Golden roots the gallery may link to: iOS references and Hub references."""
    roots = [reference_root(repo_root)]
    hub = (Path(repo_root) / HUB_REFERENCE_RELATIVE).resolve()
    if hub not in roots:
        roots.append(hub)
    return tuple(roots)


def _text(value):
    if isinstance(value, str):
        return value
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        return str(value)
    return ""


def _esc(value):
    return html.escape(_text(value), quote=True)


def _read_json(path):
    try:
        document = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return document if isinstance(document, dict) else {}


def _read_results(path):
    try:
        text = path.read_text(encoding="utf-8")
    except OSError:
        return []
    if text.lstrip().startswith("["):
        try:
            document = json.loads(text)
        except ValueError:
            return []
        if not isinstance(document, list):
            return []
        # Match the JSONL reader: a record without a string id cannot be
        # deduplicated or linked and is skipped instead of crashing the report.
        return [
            item
            for item in document
            if isinstance(item, dict) and isinstance(item.get("id"), str) and item["id"]
        ]
    entries = []
    for line in text.splitlines():
        line = line.strip()
        if not line:
            continue
        try:
            item = json.loads(line)
        except ValueError:
            continue
        if isinstance(item, dict) and isinstance(item.get("id"), str) and item["id"]:
            entries.append(item)
    return entries


def _read_all_runs(artifacts):
    """Read legacy root run.json plus per-platform runs/<platform>.json manifests."""
    runs = {}
    legacy = _read_json(artifacts / "run.json")
    if legacy:
        platform = _text(legacy.get("platform")) or "ios"
        runs[platform] = legacy
    runs_dir = artifacts / "runs"
    if runs_dir.is_dir():
        for path in sorted(runs_dir.glob("*.json")):
            doc = _read_json(path)
            if doc:
                platform = _text(doc.get("platform")) or path.stem
                runs[platform] = doc
    return runs


def _read_all_results(artifacts):
    """Read legacy root results.jsonl plus per-platform results/<platform>.jsonl."""
    entries = _read_results(artifacts / "results.jsonl")
    results_dir = artifacts / "results"
    if results_dir.is_dir():
        for path in sorted(results_dir.glob("*.jsonl")):
            entries.extend(_read_results(path))
    return entries


def _dedupe(entries):
    """Keep the newest record per snapshot id, regardless of append order."""
    newest = {}
    for item in entries:
        key = item["id"]
        current = newest.get(key)
        if current is None:
            newest[key] = item
            continue
        recorded = _text(item.get("recordedAt"))
        previous = _text(current.get("recordedAt"))
        if recorded >= previous:
            newest[key] = item
    return list(newest.values())


def _status(item):
    status = _text(item.get("status"))
    return status if status in STATUS_TITLES else "failed"


def _available_views(status, refs):
    """Comparison tabs whose image actually exists; a lone image needs no tabs."""
    if status not in {"changed", "failed"}:
        return ["single"]
    views = []
    if refs.get("reference"):
        views.append("reference")
    if refs.get("actual"):
        views.append("actual")
    if refs.get("diff"):
        views.append("diff")
    if refs.get("reference") and refs.get("actual"):
        views.append("slider")
    return views if len(views) > 1 else ["single"]


def _variant_fields(variant):
    tokens = [token for token in _text(variant).split("_") if token]
    theme = next((token for token in tokens if token in THEMES), "")
    form_factor = next((token for token in tokens if token in FORM_FACTORS), "")
    font_size = "largefont" if "largefont" in tokens else ("default" if tokens else "")
    labels = [
        FORM_FACTORS.get(form_factor),
        THEMES.get(theme),
        FONT_SIZES.get(font_size),
    ]
    tags = [label for label in labels if label]
    return theme, form_factor, font_size, tags or ["Unknown dimensions"]


def _variant_band(variant):
    """Deterministic variant band: form factor, then theme, then font size."""
    tokens = [token for token in _text(variant).split("_") if token]
    form_factor = next((token for token in tokens if token in FORM_FACTORS), "")
    theme = next((token for token in tokens if token in THEMES), "")
    font_size = "largefont" if "largefont" in tokens else ("default" if tokens else "")
    if not form_factor or not theme:
        return {"key": "unknown", "label": "Other variants", "order": UNKNOWN_BAND_ORDER}
    order = (
        FORM_FACTOR_ORDER[form_factor],
        THEME_ORDER[theme],
        FONT_ORDER.get(font_size, 0),
    )
    key = f"{form_factor}_{theme}" + ("_largefont" if font_size == "largefont" else "")
    label = f"{FORM_FACTORS[form_factor]} · {THEMES[theme]}"
    if font_size == "largefont":
        label += " · Large font"
    if (form_factor, theme, font_size) in (
        ("iphone", "light", "default"),
        ("desktop", "light", "default"),
    ):
        label += " (default)"
    return {"key": key, "label": label, "order": order}


def _bucket_title(bucket):
    return BUCKET_TITLES.get(bucket, bucket or "Unclassified")


def _kind_title(kind):
    return KIND_TITLES.get(kind, kind or "Other")


def _anchor(identifier):
    return "snapshot-" + hashlib.sha1(identifier.encode("utf-8")).hexdigest()[:12]


def _component_anchor(bucket, kind, component):
    digest = hashlib.sha1(f"{bucket}/{kind}/{component}".encode()).hexdigest()[:12]
    return "component-" + digest


def _reproduce(item):
    test = _text(item.get("test"))
    subject = test or _text(item.get("component"))
    platform = _text(item.get("platform")).lower()
    if platform == "hub":
        # Node selects against the full test name, which joins the describe and
        # test names with a space; `test` is recorded as `<describe>/<test>`.
        subject = subject.replace("/", " ", 1)
        return f"./repo test hub-snapshot --only {shlex.quote(subject)}"
    return f"./repo test ios-snapshot --only {shlex.quote(subject)}"


MAX_IMAGE_DIMENSION = 1200
WEBP_QUALITY = "82"


def _png_dimensions(data):
    """Read width/height from a PNG IHDR header without decoding the image."""
    if len(data) < 24 or data[:8] != b"\x89PNG\r\n\x1a\n" or data[12:16] != b"IHDR":
        return None
    width, height = struct.unpack(">II", data[16:24])
    return (width, height) if width and height else None


def _scaled_dimensions(dimensions, limit=MAX_IMAGE_DIMENSION):
    width, height = dimensions
    longest = max(width, height)
    if longest <= limit:
        return None
    scale = limit / longest
    return (max(1, round(width * scale)), max(1, round(height * scale)))


def _webp_bytes(path, dimensions):
    """Encode a WebP with cwebp; downscales only when the image exceeds the limit."""
    executable = shutil.which("cwebp")
    if executable is None:
        return None
    scaled = _scaled_dimensions(dimensions)
    arguments = [executable, "-quiet", "-q", WEBP_QUALITY]
    if scaled is not None:
        arguments.extend(["-resize", str(scaled[0]), str(scaled[1])])
    arguments.extend([str(path), "-o", "-"])
    try:
        result = subprocess.run(arguments, capture_output=True, timeout=60, check=False)
    except (OSError, subprocess.SubprocessError, ValueError):
        return None
    payload = result.stdout
    if result.returncode != 0 or payload[:4] != b"RIFF" or payload[8:12] != b"WEBP":
        return None
    return payload


def _sips_png_bytes(path, dimensions):
    """Resize an oversized PNG with macOS sips; returns None when no resize is needed."""
    if sys.platform != "darwin":
        return None
    executable = shutil.which("sips")
    if executable is None or _scaled_dimensions(dimensions) is None:
        return None
    with tempfile.TemporaryDirectory(prefix="whalerein-snapshot-") as directory:
        destination = Path(directory) / "resized.png"
        try:
            result = subprocess.run(
                [executable, "-Z", str(MAX_IMAGE_DIMENSION), str(path), "--out", str(destination)],
                capture_output=True,
                timeout=60,
                check=False,
            )
        except (OSError, subprocess.SubprocessError, ValueError):
            return None
        if result.returncode != 0 or not destination.is_file():
            return None
        return destination.read_bytes()


def _data_uri(payload, mime):
    return f"data:{mime};base64," + base64.b64encode(payload).decode("ascii")


def _embed_image(path, embedded, report):
    """Inline one image as a data URI, deduplicated by source content hash."""
    payload = path.read_bytes()
    digest = hashlib.sha256(payload).hexdigest()
    if digest in embedded:
        report["deduplicated"] += 1
        return embedded[digest]
    dimensions = _png_dimensions(payload) or (0, 0)
    if dimensions[0]:
        webp = _webp_bytes(path, dimensions)
        if webp is not None:
            uri = _data_uri(webp, "image/webp")
            report["webp"] += 1
        else:
            resized = _sips_png_bytes(path, dimensions)
            if resized is not None:
                uri = _data_uri(resized, "image/png")
                report["resized"] += 1
            else:
                uri = _data_uri(payload, "image/png")
                report["original"] += 1
    else:
        uri = _data_uri(payload, "image/png")
        report["original"] += 1
    embedded[digest] = uri
    report["embedded"] += 1
    return uri


def _resolve_image(value, repo_root, output_dir, bundle, embed, copied, embedded, report):
    raw = _text(value).strip()
    if not raw:
        return None
    path = Path(raw)
    if not path.is_absolute():
        path = repo_root / path
    path = path.resolve()
    allowed_roots = (artifact_root(repo_root), *reference_roots(repo_root))
    if not any(path.is_relative_to(allowed) for allowed in allowed_roots):
        report["missing"] += 1
        return None
    if not path.is_file():
        report["missing"] += 1
        return None
    if embed:
        return _embed_image(path, embedded, report)
    if not bundle:
        return Path(os.path.relpath(path, output_dir)).as_posix()
    digest = hashlib.sha256(path.read_bytes()).hexdigest()
    name = digest + (path.suffix.lower() or ".png")
    destination = output_dir / "images" / name
    if name not in copied:
        destination.parent.mkdir(parents=True, exist_ok=True)
        if not destination.exists():
            shutil.copyfile(path, destination)
        copied[name] = Path("images", name).as_posix()
    return copied[name]


def _state_count(count):
    return f"{count} state" if count == 1 else f"{count} states"


def _variant_labels(record):
    labels = []
    if record["theme"] == "dark":
        labels.append("Dark")
    if record["form_factor"] == "ipad":
        labels.append("iPad")
    if record["font_size"] == "largefont":
        labels.append("Large font")
    return labels


def _noteworthy(record):
    """Chips rendered on a snapshot tile; calm snapshots get none."""
    labels = []
    if record["status"] in ATTENTION:
        labels.append(STATUS_TITLES[record["status"]])
    labels.extend(_variant_labels(record))
    return labels


def _search_text(record):
    item = record["item"]
    return " ".join(
        (
            _text(item.get("id")),
            _text(item.get("component")),
            _text(item.get("state")),
            record["bucket"],
            _text(item.get("test")),
            _text(item.get("variant")),
            record["band"]["label"],
            record["theme"],
            record["form_factor"],
            record["font_size"],
        )
    ).lower()


def _tile_attributes(record):
    item = record["item"]
    return (
        f'data-snapshot="{record["anchor"]}" data-id="{_esc(item.get("id"))}" '
        f'data-platform="{_esc(record["platform"])}" '
        f'data-bucket="{_esc(record["bucket"])}" data-kind="{_esc(record["kind"])}" '
        f'data-component="{_esc(item.get("component"))}" data-state="{_esc(item.get("state"))}" '
        f'data-status="{_esc(record["status"])}" data-theme="{_esc(record["theme"])}" '
        f'data-form-factor="{_esc(record["form_factor"])}" '
        f'data-font-size="{_esc(record["font_size"])}" '
        f'data-search="{_esc(_search_text(record))}"'
    )


def _tile_frame(record):
    item = record["item"]
    ref = record["refs"]["reference"] or record["refs"]["actual"]
    if ref:
        image = (
            f'<img class="tile-image" src="{_esc(ref)}" alt="{_esc(item.get("id"))}" '
            'loading="lazy" decoding="async">'
        )
    else:
        image = (
            '<span class="tile-missing metadata">Image unavailable'
            f"<span>{_esc(item.get('id'))}</span></span>"
        )
    chips = []
    status = record["status"]
    if status in ATTENTION:
        chips.append(
            f'<span class="badge {STATUS_CLASSES[status]} badge-xs">{STATUS_TITLES[status]}</span>'
        )
    chips.extend(
        f'<span class="badge badge-neutral badge-xs">{_esc(label)}</span>'
        for label in _variant_labels(record)
    )
    overlay = f'<span class="tile-chips">{"".join(chips)}</span>' if chips else ""
    return f'<span class="tile-frame">{image}{overlay}</span>'


def _filmstrip_tile(record, css, ordinal=None, anchor=None):
    item = record["item"]
    component = _text(item.get("component"))
    state = _text(item.get("state"))
    label = f"{component} {state}"
    identity = f' id="{_esc(anchor)}"' if anchor else ""
    badge = f'<span class="tile-ordinal">{ordinal:02d}</span>' if ordinal else ""
    return (
        f'<button type="button" class="snapshot-thumb filmstrip-tile {css}"{identity} '
        f'{_tile_attributes(record)} aria-label="{_esc(label)}">'
        f"{_tile_frame(record)}{badge}"
        '<span class="tile-caption">'
        f'<span class="tile-state" data-state-label="{_esc(state)}" '
        f'title="{_esc(state)}">{_esc(state)}</span>'
        f'<span class="tile-component" data-component-label="{_esc(component)}" '
        f'title="{_esc(component)}">{_esc(component)}</span>'
        "</span></button>"
    )


def _card_thumb(record):
    item = record["item"]
    state = _text(item.get("state"))
    label = f"{_text(item.get('component'))} {state}"
    return (
        f'<button type="button" class="snapshot-thumb card-thumb" '
        f'{_tile_attributes(record)} aria-label="{_esc(label)}">'
        f"{_tile_frame(record)}"
        f'<span class="tile-caption"><span class="tile-state" '
        f'data-state-label="{_esc(state)}" title="{_esc(state)}">'
        f"{_esc(state)}</span></span></button>"
    )


def _component_card(component, records, ordinal, anchor=None):
    kind = records[0]["kind"]
    body = "".join(_card_thumb(record) for record in records)
    identity = f' id="{_esc(anchor)}"' if anchor else ""
    return (
        f'<article class="component-card"{identity} '
        f'data-component="{_esc(component)}" data-kind="{_esc(kind)}" '
        f'data-ordinal="{ordinal:02d}">'
        '<header class="component-card-head">'
        f'<span class="ordinal">{ordinal:02d}</span>'
        f'<h4 data-component-label="{_esc(component)}" title="{_esc(component)}">'
        f"{_esc(component)}</h4>"
        f'<span class="kind-tag">{_esc(_kind_title(kind))}</span>'
        f'<span class="metadata">{_esc(_state_count(len(records)))}</span></header>'
        f'<div class="component-states">{body}</div></article>'
    )


def _grouped_components(records):
    groups = {}
    for record in records:
        groups.setdefault(_text(record["item"].get("component")), []).append(record)
    for values in groups.values():
        values.sort(
            key=lambda record: (
                state_rank(_text(record["item"].get("state"))),
                record["anchor"],
            )
        )
    return sorted(groups.items())


def _kind_section(kind, records):
    bands = {}
    for record in records:
        key = record["band"]["key"]
        entry = bands.setdefault(key, {"band": record["band"], "records": []})
        entry["records"].append(record)
    ordered = sorted(
        bands.values(), key=lambda entry: entry["band"]["order"] + (entry["band"]["key"],)
    )
    # A component appears in every band it has snapshots for, but the component
    # index has one jump target. Anchor only the first band occurrence so the
    # page never repeats an element id.
    anchored = set()
    band_blocks = []
    for entry in ordered:
        band = entry["band"]
        rows = entry["records"]
        groups = _grouped_components(rows)
        if kind in ("screen", "sheet"):
            css = "screen-tile" if kind == "screen" else "sheet-tile"
            container = "screen-filmstrip" if kind == "screen" else "sheet-filmstrip"
            tiles = []
            for position, (component, items) in enumerate(groups, start=1):
                anchor = None
                if component not in anchored:
                    anchor = _component_anchor(rows[0]["bucket"], kind, component)
                    anchored.add(component)
                for index, record in enumerate(items):
                    tiles.append(
                        _filmstrip_tile(
                            record,
                            css,
                            ordinal=position if index == 0 else None,
                            anchor=anchor if index == 0 else None,
                        )
                    )
            body = f'<div class="{container}">{"".join(tiles)}</div>'
        else:
            cards = []
            for position, (component, items) in enumerate(groups, start=1):
                anchor = None
                if component not in anchored:
                    anchor = _component_anchor(rows[0]["bucket"], kind, component)
                    anchored.add(component)
                cards.append(_component_card(component, items, position, anchor))
            body = f'<div class="component-masonry">{"".join(cards)}</div>'
        band_blocks.append(
            f'<div class="variant-band" data-band="{_esc(band["key"])}">'
            f'<h4 class="band-heading">{_esc(band["label"])}'
            f'<span class="band-count">{len(rows)}</span></h4>{body}</div>'
        )
    return (
        f'<section class="kind-section" data-kind="{_esc(kind)}">'
        f'<h3 class="kind-heading">{_esc(_kind_title(kind))}'
        f'<span class="kind-count">{len(records)}</span></h3>' + "".join(band_blocks) + "</section>"
    )


def _bucket_section(bucket, records):
    kinds = {}
    for record in records:
        kinds.setdefault(record["kind"], []).append(record)

    def kind_rank(kind):
        return (KINDS.index(kind) if kind in KINDS else len(KINDS), kind)

    body = "".join(_kind_section(kind, kinds[kind]) for kind in sorted(kinds, key=kind_rank))
    platforms = sorted({record["platform"] for record in records})
    platform_attr = " ".join(platforms)
    return (
        f'<section class="bucket-section" id="bucket-{_esc(bucket)}" '
        f'data-bucket="{_esc(bucket)}" data-platforms="{_esc(platform_attr)}">'
        '<div class="bucket-heading">'
        f'<h2>{_esc(bucket)}<span class="bucket-title">{_esc(_bucket_title(bucket))}</span></h2>'
        f'<span class="metadata">{len(records)} snapshots</span>'
        "</div>" + body + "</section>"
    )


def _status_breakdown(records):
    counts = Counter(record["status"] for record in records)
    changed = counts.get("changed", 0) + counts.get("failed", 0)
    return (
        f'<span class="status-count status-ok">{counts.get("matched", 0)} matched</span>'
        f'<span class="status-count status-attention">{changed} changed</span>'
        f'<span class="status-count status-new">{counts.get("new", 0)} new</span>'
    )


def _sidebar_item(bucket, records):
    counts = Counter(record["kind"] for record in records)
    chips = "".join(
        f'<button type="button" class="kind-chip" data-kind-filter="{_esc(kind)}" '
        f'aria-pressed="false" title="Filter to {_esc(KIND_SHORT[kind])}">'
        f"{_esc(KIND_SHORT[kind])} {counts[kind]}</button>"
        for kind in KINDS
        if counts.get(kind)
    )
    platforms = sorted({record["platform"] for record in records})
    platform_attr = " ".join(platforms)
    return (
        f'<div class="bucket-row" data-platforms="{_esc(platform_attr)}">'
        f'<button type="button" class="bucket-link" data-bucket-filter="{_esc(bucket)}" '
        f'aria-pressed="false">'
        f'<span class="bucket-link-name">{_esc(bucket)}</span>'
        f'<span class="bucket-link-count">{len(records)}</span>'
        f'<span class="bucket-link-sub">{_esc(_bucket_title(bucket))}</span>'
        f'<span class="bucket-link-status">{_status_breakdown(records)}</span>'
        "</button>"
        f'<span class="bucket-link-kinds">{chips}</span>'
        "</div>"
    )


def _bucket_menu_item(bucket, records):
    return (
        f'<button type="button" class="filter-option" data-bucket-filter="{_esc(bucket)}" '
        f'aria-pressed="false"><span>{_esc(bucket)}</span>'
        f'<span class="badge badge-ghost badge-xs">{len(records)}</span></button>'
    )


def _kind_menu_item(kind):
    return (
        f'<button type="button" class="filter-option" data-kind-filter="{_esc(kind)}" '
        f'aria-pressed="false"><span>{_esc(KIND_TITLES[kind])}</span></button>'
    )


def _layout_group():
    return (
        '<div class="filter-group"><span class="filter-group-title">Layout</span>'
        '<div class="segmented layout-toggle" role="group" aria-label="Component card layout">'
        '<button type="button" class="layout-option active" data-layout="compact" '
        'aria-pressed="true">Compact</button>'
        '<button type="button" class="layout-option" data-layout="ordered" '
        'aria-pressed="false">Ordered</button>'
        "</div></div>"
    )


def _display_group(name, label, options):
    buttons = "".join(
        f'<button type="button" class="filter-option" data-{name}-filter="{_esc(value)}" '
        f'aria-pressed="false"><span>{_esc(title)}</span></button>'
        for value, title in options
    )
    return (
        f'<div class="filter-group"><span class="filter-group-title">{_esc(label)}</span>'
        f"{buttons}</div>"
    )


def _status_chip(value, label, count, status):
    badge_cls = {
        "total": "badge-ghost",
        "matched": "badge-success",
        "changed": "badge-warning",
        "new": "badge-info",
    }.get(status, "badge-ghost")
    return (
        f'<button type="button" class="btn btn-xs btn-ghost chip status-chip chip-{status}" '
        f'data-status-filter="{_esc(value)}" data-status-bucket="{_esc(status)}" '
        f'aria-pressed="false">'
        f'<span class="badge {badge_cls} badge-xs" data-chip-count>{count}</span>'
        f"<span>{_esc(label)}</span></button>"
    )


def _run_configuration_single(run):
    configuration = run.get("runConfiguration")
    configuration = configuration if isinstance(configuration, dict) else {}
    mode = _text(run.get("mode")) or "unknown"
    platform = _text(run.get("platform")) or "ios"
    if platform == "hub":
        rows = [
            ("Mode", {"record": "Record", "verify": "Verify"}.get(mode, mode)),
            ("Browser", _text(configuration.get("chromium"))),
            ("OS", _text(configuration.get("os"))),
            ("Architecture", _text(configuration.get("arch"))),
            ("Git commit", _text(configuration.get("gitCommit"))),
            ("Display scale", _text(configuration.get("displayScale"))),
            ("Precision", _text(configuration.get("precision"))),
        ]
    else:
        rows = [
            ("Mode", {"record": "Record", "verify": "Verify"}.get(mode, mode)),
            ("Xcode", _text(configuration.get("xcode"))),
            ("Simulator", _text(configuration.get("simulator"))),
            ("Runtime", _text(configuration.get("runtime"))),
            ("Architecture", _text(configuration.get("arch"))),
            ("Git commit", _text(configuration.get("gitCommit"))),
            ("Display scale", _text(configuration.get("displayScale"))),
            ("Precision", _text(configuration.get("precision"))),
            ("Perceptual precision", _text(configuration.get("perceptualPrecision"))),
        ]
    cells = "".join(
        f'<div class="run-config-row"><span class="run-config-label">{_esc(label)}</span>'
        f'<span class="run-config-value">{_esc(value or "Not recorded")}</span></div>'
        for label, value in rows
    )
    return f'<div class="run-config-grid">{cells}</div>', mode


def _run_configuration(runs):
    if not runs:
        return '<p class="metadata">No run.json recorded for this gallery.</p>', "unknown"
    if len(runs) == 1:
        only = next(iter(runs.values()))
        return _run_configuration_single(only)
    blocks = []
    modes = set()
    for platform in sorted(runs):
        grid, mode = _run_configuration_single(runs[platform])
        modes.add(mode)
        title = PLATFORM_TITLES.get(platform, platform.upper())
        blocks.append(
            f'<div class="run-config-platform"><h4 class="run-config-platform-title">'
            f"{_esc(title)}</h4>{grid}</div>"
        )
    overall_mode = next(iter(modes)) if len(modes) == 1 else "mixed"
    return "".join(blocks), overall_mode


def _run_environment(run):
    """Summarize the run's platform environment for the gallery header."""
    configuration = run.get("runConfiguration")
    configuration = configuration if isinstance(configuration, dict) else {}
    if (_text(run.get("platform")) or "ios") == "hub":
        keys = ("chromium", "os", "arch")
        fallback = "Browser not recorded"
    else:
        keys = ("simulator", "runtime", "arch")
        fallback = "Simulator not recorded"
    return (
        " · ".join(value for value in (_text(configuration.get(key)) for key in keys) if value)
        or fallback
    )


def _bucket_row(bucket, records):
    statuses = Counter(record["status"] for record in records)
    platforms = " ".join(sorted({record["platform"] for record in records}))
    # A component is identified by (kind, component): the same name may be both
    # a screen and a sheet (for example "invitation"), and the component index
    # lists both. Counting plain names would undercount this bucket.
    components = len(
        {(record["kind"], _text(record["item"].get("component"))) for record in records}
    )
    changed = statuses.get("changed", 0) + statuses.get("failed", 0)
    return (
        f'<tr data-platforms="{_esc(platforms)}"><td><a class="link" href="#bucket-{_esc(bucket)}">'
        f"{_esc(bucket)} · {_esc(_bucket_title(bucket))}</a></td>"
        f"<td>{components}</td><td>{len(records)}</td>"
        f"<td>{statuses.get('matched', 0)}</td><td>{changed}</td>"
        f"<td>{statuses.get('new', 0)}</td></tr>"
    )


def _attention_item(record):
    item = record["item"]
    return (
        f'<li class="attention-item"><button type="button" class="attention-link" '
        f'data-attention="{record["anchor"]}">'
        f'<span class="badge {STATUS_CLASSES[record["status"]]} badge-sm">'
        f"{STATUS_TITLES[record['status']]}</span>"
        f'<span class="attention-name">{_esc(item.get("component"))} · '
        f"{_esc(item.get('state'))}</span>"
        f"<code>{_esc(item.get('id'))}</code></button></li>"
    )


_HUB_WINDOW_TITLES = {
    "settings": "WhaleRein Hub",
    "pairing": "Pair a device",
    "advanced": "Advanced",
    "enroll-modal": "WhaleRein Hub",
}


def _flow_node_html(node, position, platform="ios"):
    states = node["states"]
    default_anchor = node["defaultAnchor"]
    initial = next((entry for entry in states if entry["anchor"] == default_anchor), states[0])
    image_src = initial["image"]
    is_desktop = platform == "hub"
    is_screen = node["kind"] in ("screen", "sheet")
    if image_src:
        img = (
            f'<img class="flow-step-img" src="{_esc(image_src)}" '
            f'alt="{_esc(node["title"])} {_esc(initial["state"])}" '
            'loading="lazy" decoding="async">'
        )
    else:
        img = '<span class="tile-missing metadata">Image unavailable</span>'
    pills = ""
    if len(states) > 1:
        pill_buttons = "".join(
            f'<button type="button" class="btn btn-xs rounded-full flow-state-pill'
            f"{' btn-neutral active' if entry['anchor'] == initial['anchor'] else ' btn-ghost'}"
            f'" data-flow-state="{_esc(entry["anchor"])}" '
            f'data-flow-image="{_esc(entry["image"])}" '
            f'data-flow-label="{_esc(entry["state"])}" '
            f'aria-pressed="{"true" if entry["anchor"] == initial["anchor"] else "false"}">'
            f"{_esc(entry['state'])}</button>"
            for entry in states
        )
        pills = (
            f'<div class="flow-states" role="group" '
            f'aria-label="States for {_esc(node["title"])}">{pill_buttons}</div>'
        )
    sheets_html = ""
    if node["sheets"]:
        chips = "".join(
            f'<button type="button" class="flow-sheet-chip" '
            f'data-flow-open="{_esc(sheet["anchor"])}">'
            '<span class="flow-sheet-glyph" aria-hidden="true">&#8627;</span>'
            f"<span>{_esc(sheet['title'])}</span></button>"
            for sheet in node["sheets"]
        )
        sheets_html = f'<div class="flow-sheets">{chips}</div>'
    if is_desktop:
        kind_class = "flow-step--desktop"
    elif is_screen:
        kind_class = "flow-step--device"
    else:
        kind_class = "flow-step--component"
    window_bar = ""
    if is_desktop:
        win_title = _HUB_WINDOW_TITLES.get(node["component"], node["title"])
        window_bar = (
            '<span class="flow-window-bar" aria-hidden="true">'
            '<span class="flow-window-dots">'
            '<span class="flow-dot flow-dot--close"></span>'
            '<span class="flow-dot flow-dot--min"></span>'
            '<span class="flow-dot flow-dot--max"></span>'
            "</span>"
            f'<span class="flow-window-title">{_esc(win_title)}</span>'
            "</span>"
        )
    state_count = f'<span class="flow-step-count">{len(states)}</span>' if len(states) > 1 else ""
    col = int(node["col"]) + 1
    row = int(node["row"]) + 1
    return (
        f'<article class="flow-step {kind_class}" data-flow-node="{_esc(node["id"])}" '
        f'data-flow-step="{_esc(node["component"])}" '
        f'style="grid-column:{col};grid-row:{row};">'
        '<div class="flow-step-meta">'
        f'<span class="flow-step-num">{position:02d}</span>'
        f'<span class="flow-step-title" title="{_esc(node["title"])}">{_esc(node["title"])}</span>'
        f"{state_count}"
        "</div>"
        f'<button type="button" class="flow-step-preview" '
        f'data-flow-open="{_esc(initial["anchor"])}" '
        f'aria-label="Open {_esc(node["title"])} {_esc(initial["state"])}">'
        f'<span class="flow-step-frame">{window_bar}{img}</span>'
        "</button>"
        '<div class="flow-step-caption">'
        f'<span class="flow-step-active-state">{_esc(initial["state"])}</span>'
        f'<span class="flow-step-kind">{_esc(KIND_SHORT.get(node["kind"], node["kind"]))}</span>'
        "</div>"
        f"{pills}{sheets_html}"
        "</article>"
    )


def _flows_html(flows):
    if not flows:
        return ""
    nav_pills = [
        '<button type="button" class="btn btn-xs rounded-full btn-neutral flow-nav-pill active" '
        'data-flow-filter="" aria-pressed="true">'
        f'All flows <span class="badge badge-xs badge-ghost flow-nav-count">{len(flows)}</span>'
        "</button>"
    ]
    cards = []
    for flow in flows:
        nodes = flow["nodes"]
        edges = flow["edges"]
        first_anchor = nodes[0]["defaultAnchor"]
        nav_pills.append(
            f'<button type="button" class="btn btn-xs rounded-full btn-ghost flow-nav-pill" '
            f'data-flow-filter="{_esc(flow["id"])}" '
            f'data-flow-platform="{_esc(flow["platform"])}" aria-pressed="false">'
            f"{_esc(flow['title'])}</button>"
        )
        node_html = "".join(
            _flow_node_html(node, index, flow["platform"])
            for index, node in enumerate(nodes, start=1)
        )
        cols = int(flow["cols"])
        cards.append(
            f'<section class="flow-card" id="flow-{_esc(flow["id"])}" '
            f'data-flow-id="{_esc(flow["id"])}" '
            f'data-flow-platform="{_esc(flow["platform"])}">'
            '<header class="flow-card-head">'
            '<div class="flow-card-titlewrap">'
            f"<h3>{_esc(flow['title'])}</h3>"
            f'<p class="metadata">{_esc(flow["description"])}</p></div>'
            '<div class="flow-card-actions">'
            f'<span class="flow-step-total">{len(nodes)} nodes · {len(edges)} transitions</span>'
            f'<button type="button" class="btn btn-xs btn-neutral" '
            f'data-flow-walkthrough="{_esc(flow["id"])}" '
            f'data-flow-open="{_esc(first_anchor)}">Walk through &rarr;</button>'
            "</div></header>"
            '<div class="flow-canvas"><div class="flow-scroll">'
            f'<div class="flow-graph" data-flow-graph="{_esc(flow["id"])}" '
            f'style="--flow-cols:{cols};">'
            '<svg class="flow-edges-svg" aria-hidden="true"></svg>'
            '<div class="flow-edge-labels" aria-hidden="true"></div>'
            f"{node_html}"
            "</div></div></div>"
            "</section>"
        )
    nav = f'<nav class="flow-nav" aria-label="Filter flows">{"".join(nav_pills)}</nav>'
    return nav + "".join(cards)


def _destination(output, artifacts):
    """Resolve the gallery path; an existing directory receives index.html."""
    if output is None:
        return artifacts / "index.html"
    raw = Path(output).expanduser()
    directory = str(output).endswith(("/", os.sep)) or raw.is_dir()
    return (raw / "index.html" if directory else raw).resolve()


def render(
    repo_root,
    output=None,
    *,
    bundle_images=False,
    embed_images=False,
    artifact_directory=None,
):
    """Read saved snapshot artifacts and write one offline HTML gallery page."""
    if bundle_images and embed_images:
        raise ValueError("bundle_images and embed_images are mutually exclusive")
    repo_root = Path(repo_root).resolve()
    artifacts = (
        Path(artifact_directory).resolve() if artifact_directory else artifact_root(repo_root)
    )
    destination = _destination(output, artifacts)
    destination.parent.mkdir(parents=True, exist_ok=True)
    runs = _read_all_runs(artifacts)
    run = runs.get("ios") or (next(iter(runs.values())) if runs else {})
    entries = _dedupe(_read_all_results(artifacts))
    report = {
        "missing": 0,
        "embedded": 0,
        "webp": 0,
        "resized": 0,
        "original": 0,
        "deduplicated": 0,
    }
    copied = {}
    embedded = {}
    records = []
    for item in entries:
        theme, form_factor, font_size, tags = _variant_fields(item.get("variant"))
        refs = {
            field: _resolve_image(
                item.get(field),
                repo_root,
                destination.parent,
                bundle_images,
                embed_images,
                copied,
                embedded,
                report,
            )
            for field in ("reference", "actual", "diff")
        }
        records.append(
            {
                "item": item,
                "status": _status(item),
                "platform": _text(item.get("platform")) or "unknown",
                "bucket": _text(item.get("bucket")) or "unclassified",
                "kind": _text(item.get("kind")) or "component",
                "theme": theme,
                "form_factor": form_factor,
                "font_size": font_size,
                "tags": tags,
                "band": _variant_band(item.get("variant")),
                "refs": refs,
                "anchor": _anchor(_text(item.get("id"))),
            }
        )

    def order(record):
        bucket = record["bucket"]
        kind = record["kind"]
        band = record["band"]
        return (
            BUCKETS.index(bucket) if bucket in BUCKETS else len(BUCKETS),
            bucket,
            KINDS.index(kind) if kind in KINDS else len(KINDS),
            kind,
            band["order"],
            band["key"],
            _text(record["item"].get("component")),
            state_rank(_text(record["item"].get("state"))),
            _text(record["item"].get("id")),
        )

    records.sort(key=order)
    continuity = build_continuity(records)
    flows = continuity["flows"]
    continuity_by_anchor = continuity["byAnchor"]
    by_bucket = {}
    for record in records:
        by_bucket.setdefault(record["bucket"], []).append(record)
    ordered_buckets = [bucket for bucket in BUCKETS if bucket in by_bucket] + sorted(
        bucket for bucket in by_bucket if bucket not in BUCKETS
    )

    status_counts = Counter(record["status"] for record in records)
    changed = status_counts.get("changed", 0) + status_counts.get("failed", 0)
    attention_items = [record for record in records if record["status"] in ATTENTION]
    attention_items.sort(key=lambda record: (STATUS_PRIORITY[record["status"]], order(record)))

    sidebar_items = (
        '<div class="bucket-row bucket-row-all">'
        '<button type="button" class="bucket-link bucket-link-all" '
        'data-bucket-filter="" aria-pressed="false">'
        '<span class="bucket-link-name">All snapshots</span>'
        f'<span class="bucket-link-count">{len(records)}</span>'
        '<span class="bucket-link-sub">Every bucket</span></button></div>'
        + "".join(_sidebar_item(bucket, by_bucket[bucket]) for bucket in ordered_buckets)
    )
    bucket_menu_items = (
        '<button type="button" class="filter-option filter-option-all" '
        'data-bucket-filter="" aria-pressed="false"><span>All buckets</span>'
        f'<span class="badge badge-ghost badge-xs">{len(records)}</span></button>'
    ) + "".join(_bucket_menu_item(bucket, by_bucket[bucket]) for bucket in ordered_buckets)
    kind_menu_items = (
        '<button type="button" class="filter-option filter-option-all" '
        'data-kind-filter="" aria-pressed="false"><span>All kinds</span>'
        f'<span class="badge badge-ghost badge-xs">{len(records)}</span></button>'
    ) + "".join(_kind_menu_item(kind) for kind in KINDS)
    display_items = (
        _layout_group()
        + _display_group(
            "theme",
            "Theme",
            [("", "All themes"), *((key, value) for key, value in THEMES.items())],
        )
        + _display_group(
            "form",
            "Form factor",
            [("", "All form factors"), *((key, value) for key, value in FORM_FACTORS.items())],
        )
        + _display_group(
            "font",
            "Font size",
            [
                ("", "All font sizes"),
                ("default", "Default"),
                ("largefont", "Large font"),
            ],
        )
    )
    chips = (
        _status_chip("", "Total", len(records), "total")
        + _status_chip("matched", "Matched", status_counts.get("matched", 0), "matched")
        + _status_chip("attention", "Changed", changed, "changed")
        + _status_chip("new", "New", status_counts.get("new", 0), "new")
    )
    sections = "".join(_bucket_section(bucket, by_bucket[bucket]) for bucket in ordered_buckets)
    run_configuration, mode = _run_configuration(runs)
    platforms = sorted({record["platform"] for record in records})
    platform_buttons = [
        '<button type="button" class="btn btn-xs join-item btn-neutral active" '
        'data-platform-filter="" aria-pressed="true">All</button>'
    ] + [
        f'<button type="button" class="btn btn-xs join-item btn-ghost" '
        f'data-platform-filter="{_esc(p)}" aria-pressed="false">'
        f"{_esc(PLATFORM_TITLES.get(p, p.upper()))}</button>"
        for p in platforms
    ]
    platform_switch_html = "".join(platform_buttons)
    platform_switch_hidden = "" if len(platforms) > 1 else " hidden"
    generated = _text(run.get("generatedAt")) or "Not recorded"
    configuration = run.get("runConfiguration")
    configuration = configuration if isinstance(configuration, dict) else {}
    environment = _run_environment(run)
    commit = _text(configuration.get("gitCommit")) or "Not recorded"
    attention = (
        "".join(_attention_item(record) for record in attention_items)
        or '<li class="metadata">No snapshots need attention.</li>'
    )
    bucket_rows = "".join(_bucket_row(bucket, by_bucket[bucket]) for bucket in ordered_buckets) or (
        '<tr><td colspan="6">No snapshots recorded.</td></tr>'
    )
    component_index = {}
    for record in records:
        key = (record["bucket"], record["kind"], _text(record["item"].get("component")))
        entry = component_index.setdefault(key, {"states": 0, "bands": {}})
        entry["states"] += 1
        entry["bands"][record["band"]["key"]] = record["band"]
    # One component per component-index row, so the footer, the bucket summary
    # and the index always agree on the same identity.
    components = len(component_index)

    def index_rank(key):
        bucket, kind, component = key
        return (
            BUCKETS.index(bucket) if bucket in BUCKETS else len(BUCKETS),
            bucket,
            KINDS.index(kind) if kind in KINDS else len(KINDS),
            kind,
            component,
        )

    component_rows = []
    for key in sorted(component_index, key=index_rank):
        bucket, kind, component = key
        entry = component_index[key]
        bands = sorted(
            entry["bands"].values(),
            key=lambda band: band["order"] + (band["key"],),
        )
        labels = " · ".join(band["label"] for band in bands)
        anchor = _component_anchor(bucket, kind, component)
        component_rows.append(
            "<tr><td>"
            f'<button type="button" class="component-jump link" data-jump="{_esc(anchor)}">'
            f"{_esc(component)}</button></td>"
            f"<td>{_esc(bucket)}</td><td>{_esc(_kind_title(kind))}</td>"
            f'<td>{entry["states"]}</td><td class="component-bands">{_esc(labels)}</td></tr>'
        )
    component_rows_html = "".join(component_rows) or (
        '<tr><td colspan="5">No components recorded.</td></tr>'
    )
    if records:
        empty_state = (
            '<p id="empty-state" class="empty-state" hidden>No snapshots match the current '
            'filters. <button type="button" class="btn btn-xs" id="empty-clear">'
            "Clear filters</button></p>"
        )
    else:
        empty_state = (
            '<p id="empty-state" class="empty-state alert alert-warning">No snapshots recorded at '
            f"{_esc(str(artifacts))}. Run './repo test ios-snapshot' to collect results.</p>"
        )
    attention_banner = (
        f'<button type="button" class="attention-banner" id="attention-banner" '
        f'data-overview-open><span class="badge badge-warning badge-sm">'
        f"{len(attention_items)} need attention</span> Review changed snapshots</button>"
        if attention_items
        else '<span id="attention-banner" hidden></span>'
    )
    lightbox_items = [
        {
            "anchor": record["anchor"],
            "id": _text(record["item"].get("id")),
            "status": record["status"],
            "bucket": record["bucket"],
            "kind": record["kind"],
            "component": _text(record["item"].get("component")),
            "state": _text(record["item"].get("state")),
            "variant": _text(record["item"].get("variant")),
            "band": record["band"]["label"],
            "tags": [
                label
                for label in _noteworthy(record)
                if label != STATUS_TITLES.get(record["status"])
            ],
            "test": _text(record["item"].get("test")),
            "reproduce": _reproduce(record["item"]),
            "views": _available_views(record["status"], record["refs"]),
            **(continuity_by_anchor.get(record["anchor"]) or {}),
            **record["refs"],
        }
        for record in records
    ]
    data_json = json.dumps({"items": lightbox_items, "flows": flows}, sort_keys=True)
    for token, replacement in (("&", "\\u0026"), ("<", "\\u003c"), (">", "\\u003e")):
        data_json = data_json.replace(token, replacement)
    template_root = Path(__file__).parent
    page = Template((template_root / "templates" / "snapshot-report.html").read_text()).substitute(
        css=(template_root / "assets" / "daisyui.css").read_text(),
        license=_esc((template_root / "assets" / "daisyui.LICENSE").read_text()),
        mode=_esc({"record": "Record", "verify": "Verify"}.get(mode, mode)),
        mode_class="badge-warning" if mode == "record" else "badge-ghost",
        generated=_esc(generated),
        environment=_esc(environment),
        commit=_esc(commit),
        total=len(records),
        changed=changed,
        attention_count=len(attention_items),
        components=components,
        chips=chips,
        sidebar_items=sidebar_items,
        bucket_menu_items=bucket_menu_items,
        kind_menu_items=kind_menu_items,
        display_items=display_items,
        sections=sections,
        attention=attention,
        bucket_rows=bucket_rows,
        component_index_rows=component_rows_html,
        component_total=len(component_index),
        run_configuration=run_configuration,
        empty_state=empty_state,
        attention_banner=attention_banner,
        flows_html=_flows_html(flows),
        flows_switch_hidden="" if flows else " hidden",
        platform_switch_html=platform_switch_html,
        platform_switch_hidden=platform_switch_hidden,
        data_json=data_json,
    )
    atomic_write(destination, page)
    return {
        "html": str(destination),
        "results": len(records),
        "components": components,
        "platforms": sorted({record["platform"] for record in records}),
        "buckets": ordered_buckets,
        "flows": len(flows),
        "mode": mode,
        "image_mode": "embedded" if embed_images else ("bundled" if bundle_images else "relative"),
        "bundled_images": len(copied),
        "embedded_images": len(embedded),
        "embedded_webp": report["webp"],
        "embedded_resized_png": report["resized"],
        "embedded_original_png": report["original"],
        "deduplicated_images": report["deduplicated"],
        "missing_images": report["missing"],
    }


_LOOPBACK_HOSTS = frozenset({"127.0.0.1", "localhost", "::1"})


class _QuietHandler(SimpleHTTPRequestHandler):
    # Loopback binds accept only loopback Host headers so a rebinding page
    # cannot read the repository through the gallery server. Requests without
    # a usable Host (HTTP/1.0 or hand-crafted) fail closed on those binds only;
    # explicitly non-loopback programmatic binds keep their previous behavior.
    ALLOWED_HOSTS: frozenset[str] | None = None
    # The gallery server is scoped to the gallery page and its snapshot images,
    # not the repository that happens to contain them; `.git`, source and
    # adjacent local files must stay unreadable even on loopback.
    ALLOWED_ROOTS: tuple[Path, ...] = ()
    ALLOWED_FILES: frozenset[Path] = frozenset()

    def log_message(self, format, *args):  # noqa: A002
        return

    def _allowed_host(self):
        if self.ALLOWED_HOSTS is None:
            return True
        host = (self.headers.get("Host") or "").strip()
        if not host:
            return False
        try:
            hostname = urlsplit("//" + host).hostname
        except ValueError:
            return False
        return (hostname or "").lower() in self.ALLOWED_HOSTS

    def _reject_foreign_host(self):
        if self._allowed_host():
            return False
        self.send_error(403, "Forbidden host")
        return True

    def _is_allowed_target(self, target):
        try:
            resolved = target.resolve(strict=False)
        except (OSError, RuntimeError):
            return False
        if resolved in self.ALLOWED_FILES:
            return True
        return any(resolved == root or root in resolved.parents for root in self.ALLOWED_ROOTS)

    def _allowed_path(self):
        candidate = Path(super().translate_path(self.path))
        if not self._is_allowed_target(candidate):
            return False
        try:
            resolved = candidate.resolve(strict=False)
            if resolved.is_dir():
                for index_name in getattr(self, "index_pages", ("index.html", "index.htm")):
                    index_path = resolved / index_name
                    if index_path.exists() or index_path.is_symlink():
                        if not self._is_allowed_target(index_path):
                            return False
        except (OSError, RuntimeError):
            return False
        return True

    def _reject_forbidden_path(self):
        if self._allowed_path():
            return False
        self.send_error(403, "Forbidden path")
        return True

    def do_GET(self):
        if self._reject_foreign_host() or self._reject_forbidden_path():
            return
        super().do_GET()

    def do_HEAD(self):
        if self._reject_foreign_host() or self._reject_forbidden_path():
            return
        super().do_HEAD()


def create_server(repo_root, html_path, *, host="127.0.0.1", port=0):
    """Bind a local read-only HTTP server scoped to the gallery and its images."""
    if not 0 <= port <= 65535:
        raise ValueError("--port must be between 0 and 65535")
    repo_root = Path(repo_root).resolve()
    html_path = Path(html_path).resolve()
    try:
        rel_url = html_path.relative_to(repo_root).as_posix()
    except ValueError as exc:
        raise ValueError(
            f"gallery path {html_path} must be inside repository root {repo_root} to use --serve"
        ) from exc
    allowed_roots = (
        artifact_root(repo_root),
        *reference_roots(repo_root),
        (html_path.parent / "images").resolve(),
    )
    attributes = {
        "ALLOWED_ROOTS": allowed_roots,
        "ALLOWED_FILES": frozenset({html_path}),
    }
    if host in _LOOPBACK_HOSTS:
        attributes["ALLOWED_HOSTS"] = _LOOPBACK_HOSTS
    handler_cls = type("_GalleryHandler", (_QuietHandler,), attributes)
    handler = functools.partial(handler_cls, directory=str(repo_root))
    try:
        server = ThreadingHTTPServer((host, port), handler)
    except OSError as exc:
        raise ValueError(f"cannot serve gallery on {host}:{port}: {exc.strerror or exc}") from exc
    bound_host, bound_port = server.server_address[:2]
    url = f"http://{bound_host}:{bound_port}/{quote(rel_url, safe='/')}"
    return server, url


def serve(repo_root, html_path, *, host="127.0.0.1", port=0, open_browser=True, on_ready=None):
    """Serve the snapshot gallery over local HTTP until interrupted."""
    server, url = create_server(repo_root, html_path, host=host, port=port)
    if on_ready is not None:
        on_ready(url)
    if open_browser:
        webbrowser.open(url)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return url


def refresh_gallery(runner, root):
    """Regenerate the offline gallery; a render failure never masks the run."""
    try:
        outcome = render(root)
    except Exception as exc:
        runner.out.error(f"Snapshot gallery could not be rendered: {exc}")
        return None
    runner.out.info("Snapshot gallery: " + outcome["html"])
    return outcome
