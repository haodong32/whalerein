"""Offline snapshot gallery: image-first layout, filtering contract and escaping."""

import base64
import json
import re
import shutil
import subprocess
from pathlib import Path
from types import SimpleNamespace

import pytest

from repo.reports import snapshot_html

PNG = bytes.fromhex(
    "89504e470d0a1a0a0000000d49484452000000010000000108060000001f15c489"
    "0000000a49444154789c6360000002000154a24f5f0000000049454e44ae426082"
)
DIFF = PNG + b"\x00"

REFERENCE_ROOT = "apps/ios/WhaleReinSnapshotTests/__Snapshots__"
ACTUAL_ROOT = ".local-docs/snapshots/latest"


def _record(bucket, kind, component, state, variant, status, **overrides):
    record = {
        "id": f"ios/{bucket}/{kind}/{component}/{state}__{variant}",
        "platform": "ios",
        "bucket": bucket,
        "kind": kind,
        "component": component,
        "state": state,
        "variant": variant,
        "status": status,
        "reference": f"{REFERENCE_ROOT}/{bucket}/{kind}/{component}/{state}__{variant}.png",
        "actual": f"{ACTUAL_ROOT}/{bucket}/{kind}/{component}/{state}__{variant}.png",
        "diff": None,
        "test": f"{component.title().replace('-', '')}Snapshots/test_{state.replace('-', '_')}",
        "recordedAt": "2026-12-20T10:00:00Z",
    }
    record.update(overrides)
    return record


def _write(path, content=PNG):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)


@pytest.fixture
def gallery(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_REFERENCE_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    root.mkdir()
    changed = _record(
        "01-root",
        "component",
        "connection-status",
        "online",
        "iphone_light",
        "changed",
        diff=f"{ACTUAL_ROOT}/01-root/component/connection-status/online__iphone_light.diff.png",
    )
    duplicate = {**changed, "status": "matched", "recordedAt": "2026-12-20T11:00:00Z"}
    screen = _record(
        "06-rich-content",
        "screen",
        "conversation",
        "live",
        "iphone_light",
        "matched",
    )
    sheet = _record(
        "06-rich-content",
        "sheet",
        "tool-output",
        "detail",
        "ipad_dark",
        "new",
        reference=None,
    )
    failed = _record(
        "06-rich-content",
        "component",
        "markdown-code-block",
        "python-basic",
        "iphone_light_largefont",
        "failed",
        actual=f"{ACTUAL_ROOT}/06-rich-content/component/markdown-code-block/missing.png",
    )
    hostile = _record(
        "07-settings",
        "component",
        "<script>alert('x')</script>",
        "</code><img src=x onerror=alert(1)>",
        "weird",
        "changed",
        reference=None,
        actual=f"{ACTUAL_ROOT}/07-settings/component/hostile.png",
        test='"><script>alert(1)</script>',
    )
    android = _record(
        "03-sessions",
        "component",
        "session-row",
        "running",
        "iphone_dark",
        "new",
        platform="android",
        reference=None,
    )
    unknown = _record(
        "99-extra",
        "widget",
        "mystery",
        "state",
        "",
        "unexpected",
        platform="web",
        reference=None,
        actual=None,
    )
    results = [changed, duplicate, screen, sheet, failed, hostile, android, unknown]
    for record in (changed, screen, sheet, hostile, android):
        if record["reference"]:
            _write(root / record["reference"])
        if record["actual"]:
            _write(root / record["actual"])
    _write(root / changed["diff"], DIFF)
    _write(root / failed["reference"])
    artifacts.mkdir(parents=True, exist_ok=True)
    (artifacts / "results.jsonl").write_text(
        "\n".join(json.dumps(record) for record in results) + "\nnot-json\n"
    )
    (artifacts / "run.json").write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "platform": "ios",
                "generatedAt": "2026-12-20T10:00:00Z",
                "mode": "verify",
                "runConfiguration": {
                    "xcode": "Xcode 27.3 (27C47)",
                    "simulator": "iPhone 18 Pro",
                    "runtime": "iOS 27.2",
                    "arch": "arm64",
                    "gitCommit": "f7889515",
                    "displayScale": 2.0,
                    "precision": 1.0,
                    "perceptualPrecision": 0.98,
                },
            }
        )
    )
    return root, artifacts


def test_snapshot_gallery_is_image_first_with_working_filter_controls(gallery):
    root, artifacts = gallery
    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert outcome["results"] == 7
    assert outcome["components"] == 7
    assert outcome["platforms"] == ["android", "ios", "web"]
    assert outcome["buckets"] == [
        "01-root",
        "03-sessions",
        "06-rich-content",
        "07-settings",
        "99-extra",
    ]
    assert outcome["mode"] == "verify"
    assert page.count('class="snapshot-thumb') == 7
    assert 'id="topbar"' in page
    assert 'id="snapshot-search"' in page
    assert 'placeholder="Search component, state or id   ( / )"' in page
    assert 'id="bucket-sidebar"' in page
    assert 'id="overview-dialog"' in page
    assert 'id="lightbox"' in page
    assert 'id="bucket-menu"' in page
    assert 'id="kind-menu"' in page
    assert 'id="display-menu"' in page
    assert 'data-size="m"' in page
    assert 'id="clear-filters"' in page
    assert 'id="result-count"' in page
    assert 'class="stats' not in page
    assert "snapshot-card" not in page
    assert 'id="snapshot-filters"' not in page


def test_snapshot_gallery_groups_buckets_kinds_and_components_in_order(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert page.index('id="bucket-01-root"') < page.index('id="bucket-03-sessions"')
    assert page.index('id="bucket-06-rich-content"') < page.index('id="bucket-07-settings"')
    section = page.split('id="bucket-06-rich-content"', 1)[1]
    screens = section.index('data-kind="screen"')
    sheets = section.index('data-kind="sheet"')
    components = section.index('data-kind="component"')
    assert screens < sheets < components
    assert (
        section.index("Screens")
        < section.index("Sheets &amp; Alerts")
        < section.index("Components")
    )
    assert "screen-filmstrip" in section
    assert "component-masonry" in section
    assert "connection-status" in page


def test_snapshot_gallery_escapes_untrusted_text_everywhere(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert "<script>alert(1)</script>" not in page
    assert "<script>alert('x')</script>" not in page
    assert "&lt;script&gt;alert(&#x27;x&#x27;)&lt;/script&gt;" in page
    assert '<img src="x"' not in page
    embedded = page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0]
    assert "<script" not in embedded
    assert "\\u003cscript\\u003e" in embedded


def test_snapshot_gallery_uses_file_relative_thumbnail_image_references(gallery):
    root, artifacts = gallery
    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert (
        'src="../../apps/ios/WhaleReinSnapshotTests/__Snapshots__/01-root/component/'
        'connection-status/online__iphone_light.png"' in page
    )
    assert '"actual": "latest/01-root/component/connection-status/' in page
    assert outcome["missing_images"] == 1
    assert "Image unavailable" in page
    assert 'loading="lazy"' in page and 'decoding="async"' in page
    assert 'class="tile-frame"' in page
    assert 'class="tile-caption"' in page


def test_snapshot_gallery_bundles_images_content_addressed(gallery):
    root, artifacts = gallery
    destination = root / "bundle" / "index.html"
    outcome = snapshot_html.render(root, output=destination, bundle_images=True)
    page = destination.read_text()

    assert outcome["bundled_images"] > 0
    copied = sorted((destination.parent / "images").iterdir())
    assert len(copied) == outcome["bundled_images"]
    assert all(len(path.stem) == 64 for path in copied)
    assert 'src="images/' in page
    assert "../../apps/ios" not in page
    assert len(copied) < 7


def test_snapshot_gallery_empty_artifacts_render_an_empty_state(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "empty"
    root.mkdir()
    outcome = snapshot_html.render(root)
    page = (root / ".local-docs/snapshots/index.html").read_text()

    assert outcome["results"] == 0
    assert outcome["platforms"] == []
    assert outcome["mode"] == "unknown"
    assert page.count('class="thumb"') == 0
    assert "No snapshots recorded at" in page
    assert "No snapshots need attention." in page
    assert "No run.json recorded for this gallery." in page
    assert "Run './repo test ios-snapshot'" in page
    assert "<span></span>" not in page
    assert 'data-attention-count="0"' in page


def test_snapshot_gallery_honors_artifact_root_override(tmp_path, monkeypatch):
    root = tmp_path / "worktree"
    root.mkdir()
    artifacts = tmp_path / "elsewhere"
    artifacts.mkdir()
    record = _record(
        "01-root", "component", "badge", "on", "iphone_light", "new", reference=None, actual=None
    )
    (artifacts / "results.jsonl").write_text(json.dumps(record) + "\n")
    monkeypatch.setenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", str(artifacts))

    outcome = snapshot_html.render(root)
    assert outcome["html"] == str(artifacts / "index.html")
    assert outcome["results"] == 1
    explicit = snapshot_html.render(root, artifact_directory=artifacts, output=tmp_path / "x.html")
    assert explicit["results"] == 1
    assert (tmp_path / "x.html").is_file()
    directory = tmp_path / "directory"
    directory.mkdir()
    nested = snapshot_html.render(root, artifact_directory=artifacts, output=directory)
    assert nested["html"] == str(directory / "index.html")
    assert (directory / "index.html").is_file()


def test_snapshot_gallery_tolerates_array_results_and_unknown_values(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)
    record = _record(
        "99-extra",
        "widget",
        "mystery",
        "state",
        "",
        "unexpected",
        platform="web",
        reference=None,
        actual=None,
    )
    (artifacts / "results.jsonl").write_text(json.dumps([record]))
    (artifacts / "run.json").write_text("{not json")

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    assert outcome["results"] == 1
    assert outcome["mode"] == "unknown"
    assert 'data-status="failed"' in page
    assert "99-extra" in page
    assert "web" in page


def test_snapshot_gallery_exposes_thumbnail_filters_sidebar_and_lightbox(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    for attribute in (
        "data-bucket",
        "data-kind",
        "data-status",
        "data-theme",
        "data-form-factor",
        "data-font-size",
        "data-search",
        "data-snapshot",
    ):
        assert attribute in page
    assert 'data-status-filter="attention"' in page
    assert 'data-bucket-filter=""' in page
    assert 'data-bucket-filter="01-root"' in page
    assert 'data-kind-filter="screen"' in page
    assert 'data-theme-filter="dark"' in page
    assert 'data-form-filter="ipad"' in page
    assert 'data-font-filter="largefont"' in page
    assert 'class="kind-tag"' in page
    assert "tile-chips" in page
    assert "variant-band" in page
    assert 'data-band="iphone_light"' in page
    assert 'data-band="ipad_dark"' in page
    assert ">Dark<" in page
    assert ">iPad<" in page
    assert ">Large font<" in page
    assert 'data-theme="dark"' in page
    assert 'data-form-factor="ipad"' in page
    assert 'data-font-size="largefont"' in page
    assert 'id="lb-copy-id"' in page
    assert 'id="lb-copy-reproduce"' in page
    assert 'id="lb-zoom"' in page
    assert 'id="lb-prev"' in page
    assert 'id="lb-next"' in page
    assert 'id="lb-tabs"' in page
    assert "Before / After" in page
    assert "Pixel diff" in page
    assert "Reference" in page and "Actual" in page
    embedded = json.loads(page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0])
    for item in embedded["items"]:
        assert item["status"].title() not in item["tags"]
    assert "Third-party license: daisyUI 5.5.14" in page
    assert "--thumb-h:160px" in page
    assert "--thumb-h:230px" in page
    assert "--thumb-h:320px" in page


def test_snapshot_gallery_overview_drawer_holds_summary_and_run_config(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    overview = page.split('id="overview-dialog"', 1)[1]

    assert "Snapshot overview" in overview
    assert "Needs attention" in overview
    assert "data-attention=" in overview
    assert "Buckets" in overview
    assert "Xcode 27.3 (27C47)" in overview
    assert "Xcode 27.3 (27C47)" not in page.split('id="overview-dialog"', 1)[0]
    assert "f7889515" in overview
    assert "0.98" in overview
    assert "Run configuration" in overview
    assert 'data-attention-count="5"' in page
    assert 'id="attention-banner"' in page


def test_snapshot_gallery_renders_screen_and_sheet_filmstrips_and_component_masonry(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    # Screens and sheets are justified filmstrips with uniform two-line captions.
    assert page.count('class="screen-filmstrip"') == 1
    assert page.count('class="sheet-filmstrip"') == 1
    assert page.count('class="snapshot-thumb filmstrip-tile screen-tile"') == 1
    assert page.count('class="snapshot-thumb filmstrip-tile sheet-tile"') == 1
    assert 'class="snapshot-thumb filmstrip-tile sheet-tile"' in page
    sheet_section = page.split('data-kind="sheet"', 1)[1].split("</section>", 1)[0]
    assert "sheet-filmstrip" in sheet_section
    assert "component-masonry" not in sheet_section
    screen_section = page.split('data-kind="screen"', 1)[1].split("</section>", 1)[0]
    assert "screen-filmstrip" in screen_section
    assert "component-masonry" not in screen_section

    # Every filmstrip tile carries state then component caption lines with titles;
    # card thumbs carry only the state caption.
    assert page.count('class="tile-state" data-state-label=') == 7
    assert page.count('class="tile-component" data-component-label=') == 2
    assert 'class="tile-chips"' in page
    assert "tile-status" not in page

    # Masonry holds only component-kind cards (sheets no longer use cards).
    assert page.count('class="component-card"') == 5
    assert page.count('class="component-masonry"') >= 1
    # Default layout is the dense compact masonry; ordered mode is an opt-in override.
    masonry = page.split(".component-masonry {", 1)[1].split("}", 1)[0]
    assert "columns:3" in masonry
    card_block = page.split(".component-card {", 1)[1].split("}", 1)[0]
    assert "break-inside:avoid" in card_block
    ordered_block = page.split(".layout-ordered .component-masonry {", 1)[1].split("}", 1)[0]
    assert "display:grid" in ordered_block
    assert "minmax(330px,1fr)" in ordered_block
    assert ".component-card .ordinal { display:none" in page
    assert ".layout-ordered .component-card .ordinal { display:inline-flex" in page
    assert "component-card-head" in page
    assert "component-states" in page
    assert page.count('class="snapshot-thumb card-thumb"') == 5
    assert 'class="component-card"' in page
    assert 'data-component="tool-output"' in page
    assert 'data-component="conversation"' in page
    assert page.count('data-component="tool-output"') == 1
    assert page.count('data-component="conversation"') == 1

    # Uniform caption block and pluralization.
    assert ">1 state<" in page
    assert "1 states" not in page
    assert "0 states" not in page
    assert "height:2.5em" in page


def test_snapshot_gallery_orders_and_labels_variant_bands(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "bands"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)
    variants = [
        ("alpha", "state-b", "iphone_light"),
        ("alpha", "state-a", "iphone_light"),
        ("alpha", "state-a", "iphone_light_largefont"),
        ("beta", "state-a", "iphone_dark"),
        ("beta", "state-a", "iphone_dark_largefont"),
        ("gamma", "state-a", "ipad_light"),
        ("gamma", "state-a", "weird"),
    ]
    records = [
        _record(
            "01-root",
            "component",
            component,
            state,
            variant,
            "matched",
            reference=None,
            actual=None,
        )
        for component, state, variant in variants
    ]
    (artifacts / "results.jsonl").write_text(
        "\n".join(json.dumps(record) for record in records) + "\n"
    )
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    section = page.split('data-kind="component"', 1)[1]

    band_order = [
        "iphone_light",
        "iphone_light_largefont",
        "iphone_dark",
        "iphone_dark_largefont",
        "ipad_light",
        "unknown",
    ]
    positions = {band: section.index(f'data-band="{band}"') for band in band_order}
    assert positions == dict(sorted(positions.items(), key=lambda item: band_order.index(item[0])))
    assert positions["iphone_dark"] < positions["ipad_light"]
    assert "iPhone · Light (default)" in section
    assert "iPhone · Light · Large font" in section
    assert "iPhone · Dark" in section
    assert "iPhone · Dark · Large font" in section
    assert "iPad · Light" in section
    assert "Other variants" in section

    default_band = section.split('data-band="iphone_light"', 1)[1].split(
        '<div class="variant-band"', 1
    )[0]
    assert 'class="band-count">2<' in default_band
    assert default_band.index('data-state="state-a"') < default_band.index('data-state="state-b"')
    # A component may appear once per band: alpha is carded in default and large font.
    alpha_cards = re.findall(r'<article class="component-card"[^>]*data-component="alpha"', section)
    assert len(alpha_cards) == 2


def test_snapshot_gallery_lightbox_uses_split_canvas_and_inspector(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    lightbox = page.split('id="lightbox"', 1)[1]

    assert 'class="lb-shell"' in lightbox
    assert 'class="lb-main"' in lightbox
    assert 'class="lb-inspector"' in lightbox
    assert 'class="lb-stage-bar"' in lightbox
    assert 'class="lb-bar"' in lightbox
    assert 'class="lb-foot"' in lightbox
    assert 'id="lb-copy-id"' in lightbox
    assert 'id="lb-copy-reproduce"' in lightbox
    assert 'id="lb-zoom"' in lightbox
    assert 'id="lb-prev"' in lightbox and 'id="lb-next"' in lightbox
    assert "actual size" in page.lower()
    assert "window.location.pathname + window.location.search" in page
    assert "new URLSearchParams(window.location.search).get('theme')" in page


def test_snapshot_gallery_inline_script_only_references_existing_element_ids(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    script = page.rsplit("<script>", 1)[1].split("</script>", 1)[0]
    referenced = set(re.findall(r"getElementById\('([^']+)'\)", script))
    referenced.update(re.findall(r"byId\(\'([^\']+)\'\)", script))
    missing = {identifier for identifier in referenced if f'id="{identifier}"' not in page}
    assert not missing
    assert "Object.values(filterIds)" not in script
    assert "filterIds" not in script


def test_snapshot_gallery_inline_scripts_parse_as_javascript(gallery, tmp_path):
    """The gallery's inline filters and lightbox still need parse-level protection."""
    if not shutil.which("node"):
        pytest.skip("node unavailable")
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    scripts = []
    for match in re.finditer(r"<script([^>]*)>(.*?)</script>", page, re.S):
        attributes, body = match.groups()
        if "application/json" in attributes or "src=" in attributes:
            continue
        scripts.append(body)
    assert len(scripts) >= 3
    for index, script in enumerate(scripts):
        source = tmp_path / f"gallery-inline-{index}.js"
        source.write_text(script)
        completed = subprocess.run(
            ["node", "--check", str(source)],
            capture_output=True,
            text=True,
            timeout=20,
        )
        assert completed.returncode == 0, completed.stderr


OVERSIZED_PNG = (
    b"\x89PNG\r\n\x1a\n"
    + b"\x00\x00\x00\x0dIHDR"
    + (2000).to_bytes(4, "big")
    + (3000).to_bytes(4, "big")
    + b"\x08\x06\x00\x00\x00"
    + b"fake-pixels"
)
WEBP_BYTES = b"RIFF\x16\x00\x00\x00WEBPVP8 " + b"fake-webp-payload"


def _fake_tool(available):
    def which(name):
        return f"/usr/bin/{name}" if name in available else None

    return which


def test_snapshot_gallery_embeds_images_as_webp_data_uris(gallery, monkeypatch):
    root, artifacts = gallery
    oversized = root / changed_actual(root)
    oversized.write_bytes(OVERSIZED_PNG)
    calls = []

    def fake_run(arguments, **kwargs):
        calls.append(list(arguments))
        return SimpleNamespace(returncode=0, stdout=WEBP_BYTES)

    monkeypatch.setattr(snapshot_html.shutil, "which", _fake_tool({"cwebp"}))
    monkeypatch.setattr(snapshot_html.subprocess, "run", fake_run)
    destination = root / "embedded" / "index.html"
    outcome = snapshot_html.render(root, output=destination, embed_images=True)
    page = destination.read_text()

    assert outcome["image_mode"] == "embedded"
    assert outcome["embedded_images"] == 3
    assert outcome["embedded_webp"] == 3
    assert outcome["embedded_original_png"] == 0
    assert outcome["deduplicated_images"] > 0
    assert "data:image/webp;base64," in page
    assert "data:image/png;base64," not in page
    assert 'src="images/' not in page
    assert "Image unavailable" in page
    resize_calls = [call for call in calls if "-resize" in call]
    assert resize_calls and "800" in resize_calls[0] and "1200" in resize_calls[0]
    assert (
        page.count('"data:image/webp;base64,')
        or page.count("data:image/webp;base64,") > (outcome["embedded_images"])
    )


def changed_actual(root):
    record = json.loads((root / ".local-docs/snapshots/results.jsonl").read_text().splitlines()[0])
    return record["actual"]


def test_snapshot_gallery_embeds_original_png_without_transcoder(gallery, monkeypatch):
    root, artifacts = gallery
    (root / changed_actual(root)).write_bytes(b"not really an image")
    monkeypatch.setattr(snapshot_html.shutil, "which", _fake_tool(set()))
    destination = root / "embedded-png" / "index.html"
    outcome = snapshot_html.render(root, output=destination, embed_images=True)
    page = destination.read_text()

    assert outcome["embedded_original_png"] == 3
    assert outcome["embedded_webp"] == 0
    embedded = re.search(r"data:image/png;base64,([A-Za-z0-9+/=]+)", page)
    assert embedded is not None
    assert base64.b64decode(embedded.group(1)).startswith(b"\x89PNG")


def test_snapshot_gallery_embeds_sips_resized_png_on_macos(gallery, monkeypatch):
    root, artifacts = gallery
    (root / changed_actual(root)).write_bytes(OVERSIZED_PNG)
    monkeypatch.setattr(snapshot_html.sys, "platform", "darwin")
    monkeypatch.setattr(snapshot_html.shutil, "which", _fake_tool({"sips"}))

    def fake_run(arguments, **kwargs):
        destination = Path(arguments[arguments.index("--out") + 1])
        destination.write_bytes(b"\x89PNG\r\n\x1a\nresized")
        return SimpleNamespace(returncode=0, stdout=b"")

    monkeypatch.setattr(snapshot_html.subprocess, "run", fake_run)
    destination = root / "embedded-sips" / "index.html"
    outcome = snapshot_html.render(root, output=destination, embed_images=True)
    page = destination.read_text()

    assert outcome["embedded_resized_png"] == 1
    assert outcome["embedded_original_png"] == 2
    assert "data:image/png;base64," in page


def test_snapshot_gallery_rejects_bundle_and_embed_together(gallery):
    root, artifacts = gallery
    with pytest.raises(ValueError, match="mutually exclusive"):
        snapshot_html.render(root, bundle_images=True, embed_images=True)


def test_snapshot_gallery_embed_never_upscales_small_images(gallery, monkeypatch):
    root, artifacts = gallery
    calls = []

    def fake_run(arguments, **kwargs):
        calls.append(list(arguments))
        return SimpleNamespace(returncode=0, stdout=WEBP_BYTES)

    monkeypatch.setattr(snapshot_html.shutil, "which", _fake_tool({"cwebp"}))
    monkeypatch.setattr(snapshot_html.subprocess, "run", fake_run)
    snapshot_html.render(root, output=root / "small" / "index.html", embed_images=True)
    assert calls and all("-resize" not in call for call in calls)


def test_snapshot_gallery_falls_back_when_cwebp_fails(gallery, monkeypatch):
    root, artifacts = gallery
    monkeypatch.setattr(snapshot_html.shutil, "which", _fake_tool({"cwebp"}))
    monkeypatch.setattr(
        snapshot_html.subprocess,
        "run",
        lambda arguments, **kwargs: SimpleNamespace(returncode=1, stdout=b"not-webp"),
    )
    outcome = snapshot_html.render(
        root, output=root / "failed-webp" / "index.html", embed_images=True
    )
    assert outcome["embedded_webp"] == 0
    assert outcome["embedded_original_png"] == 2


def test_snapshot_gallery_has_sticky_band_context_and_back_to_top(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert ".bucket-heading { position:sticky" in page
    assert ".band-heading { position:sticky" in page
    assert "scroll-margin-top:calc(" in page
    assert "--topbar-h" in page and "--mobile-nav-h" in page
    assert 'id="back-to-top"' in page
    assert 'aria-label="Back to top"' in page
    assert "prefers-reduced-motion: reduce" in page
    assert "backToTop.hidden" in page
    assert "window.scrollTo" in page
    band_block = page.split(".band-heading {", 1)[1].split("}", 1)[0]
    assert "background:var(--color-base-200)" in band_block
    assert "opacity:" not in band_block
    assert "border-bottom:1px solid var(--color-base-300)" in band_block
    assert "z-index:24" in band_block
    bucket_block = page.split(".bucket-heading {", 1)[1].split("}", 1)[0]
    assert "background:var(--color-base-200)" in bucket_block
    assert "z-index:25" in bucket_block


def test_snapshot_gallery_lightbox_has_share_download_and_band_label(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    lightbox = page.split('id="lightbox"', 1)[1]

    assert 'id="lb-copy-link"' in lightbox
    assert 'id="lb-download" download' in lightbox
    assert 'id="lb-band"' in lightbox
    assert "Copy link" in lightbox
    assert "Download" in lightbox
    assert "copyLinkButton.setAttribute('data-copy', base + '#'" in page
    assert "downloadButton.setAttribute('download'" in page
    assert "window.location.href.split('#')[0]" in page
    assert "bandNode.textContent = item.band" in page
    assert '"band":' in page
    assert "iPhone \\u00b7 Light (default)" in page


def test_snapshot_gallery_sidebar_kind_breakdown_is_clickable(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    sidebar = page.split('id="bucket-sidebar"', 1)[1].split("</aside>", 1)[0]

    assert 'class="kind-chip"' in sidebar
    assert 'data-kind-filter="component"' in sidebar
    assert 'data-kind-filter="screen"' in sidebar
    assert 'aria-pressed="false"' in sidebar
    assert ".kind-chip.active" in page
    assert "updatePressed('[data-kind-filter]'" in page


def test_snapshot_gallery_overview_indexes_components_and_bands_show_ordinals(gallery):
    root, artifacts = gallery
    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    overview = page.split('id="overview-dialog"', 1)[1]

    assert "component-index" in overview
    assert ">Component<" in overview and ">Bands<" in overview
    assert overview.count("component-jump") == outcome["components"] == 7
    assert 'data-jump="component-' in overview
    assert "iPhone · Light (default)" in overview
    assert "iPhone · Dark" in overview or "iPad · Light" in overview
    assert 'class="ordinal"' in page
    assert 'data-ordinal="' in page
    assert 'class="tile-ordinal"' in page
    assert "[data-jump]" in page
    assert "jump-highlight" in page


def test_snapshot_gallery_search_highlights_captions_and_variant_tokens(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert "function highlightLabel(" in page
    assert "document.createElement('mark')" in page
    assert ".tile-caption mark" in page
    assert 'data-state-label="' in page
    assert 'data-component-label="' in page
    assert "Search component, state or id   ( / )" in page
    assert "Escape" in page and "clearButton.click()" in page
    variant_tokens = re.findall(r'data-search="([^"]*)"', page)
    assert variant_tokens
    assert any("iphone" in token and "light" in token for token in variant_tokens)


def test_snapshot_gallery_has_persisted_compact_ordered_layout_toggle(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    menu = page.split('id="display-menu"', 1)[1].split("</details>", 1)[0]
    overview = page.split('id="overview-dialog"', 1)[1]

    assert 'role="group" aria-label="Component card layout"' in menu
    assert 'data-layout="compact"' in menu and 'aria-pressed="true"' in menu
    assert 'data-layout="ordered"' in menu and 'aria-pressed="false"' in menu
    assert ">Compact<" in menu and ">Ordered<" in menu
    assert "snapshot-gallery-layout" in page
    assert "layout-ordered" in page
    assert "var savedLayout = 'compact'" in page
    assert "document.documentElement.classList.toggle('layout-ordered', ordered)" in page
    assert "document.body.dataset.cardLayout" in page
    assert "setLayout('compact', true)" in page
    assert "Compact</strong> layout" in overview
    assert "Ordered</strong> layout" in overview
    assert "Display → Layout" in overview


def _copy_button_targets(script):
    """Resolve the DOM elements the lightbox copy handler attaches its listener to.

    The wiring block iterates over button references and reads ``data-copy`` from
    each one. A reference is either a literal DOM id or a variable assigned from
    ``byId('<id>')`` earlier in the script.
    """
    handler = script.find("getAttribute('data-copy')")
    assert handler != -1, "copy handler missing from the report script"
    array_source = None
    for line in reversed(script[:handler].splitlines()):
        if "].forEach(function (" in line and "[" in line:
            array_source = line[line.index("[") + 1 : line.index("].forEach(function (")]
            break
    assert array_source is not None, "copy-button wiring block missing from the report script"
    targets = []
    for token in (part.strip() for part in array_source.split(",")):
        token = token.strip("[] ")
        if not token:
            continue
        literal = re.fullmatch(r"['\"]([^'\"]+)['\"]", token)
        if literal:
            targets.append(literal.group(1))
            continue
        assignment = re.search(rf"\b{re.escape(token)}\s*=\s*byId\(['\"]([^'\"]+)['\"]\)", script)
        assert assignment, f"{token} is neither a DOM id nor a byId() variable"
        targets.append(assignment.group(1))
    return targets


def test_snapshot_gallery_lightbox_copy_buttons_are_wired_to_existing_elements(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    script = page.rsplit("<script>", 1)[1].split("</script>", 1)[0]

    targets = _copy_button_targets(script)
    assert set(targets) == {"lb-copy-id", "lb-copy-reproduce", "lb-copy-link"}
    for target in targets:
        assert f'id="{target}"' in page


def test_snapshot_gallery_bucket_component_count_matches_component_index(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)
    records = [
        _record(
            "02-onboarding",
            "screen",
            "invitation",
            "empty",
            "iphone_light",
            "matched",
            reference=None,
            actual=None,
        ),
        _record(
            "02-onboarding",
            "sheet",
            "invitation",
            "confirm",
            "iphone_light",
            "matched",
            reference=None,
            actual=None,
        ),
    ]
    (artifacts / "results.jsonl").write_text(
        "".join(json.dumps(record) + "\n" for record in records)
    )

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    overview = page.split('id="overview-dialog"', 1)[1]

    # A component identity is (bucket, kind, component). "invitation" is both a
    # screen and a sheet, so the component index lists two entries and the
    # bucket summary and footer must count both.
    assert overview.count('class="component-jump link"') == 2
    assert outcome["components"] == 2
    assert f"{outcome['components']} components" in page
    assert re.search(
        r'<td><a class="link" href="#bucket-02-onboarding">02-onboarding · '
        r"Onboarding and pairing</a></td><td>2</td><td>2</td>",
        overview,
    )


def test_snapshot_gallery_component_anchors_are_unique_across_variant_bands(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)
    records = []
    for variant in ("iphone_light", "iphone_dark"):
        records.append(
            _record(
                "04-conversation",
                "component",
                "connection-status",
                "online",
                variant,
                "matched",
                reference=None,
                actual=None,
            )
        )
        records.append(
            _record(
                "01-root",
                "screen",
                "conversation-root-placeholder",
                "restoring",
                variant,
                "matched",
                reference=None,
                actual=None,
            )
        )
    (artifacts / "results.jsonl").write_text(
        "".join(json.dumps(record) + "\n" for record in records)
    )

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    # A component rendered in more than one variant band is one index entry;
    # its jump anchor must exist exactly once so links target a single element
    # and the document does not repeat ids.
    ids = re.findall(r'\bid="([^"]+)"', page)
    duplicates = sorted({identifier for identifier in ids if ids.count(identifier) > 1})
    assert not duplicates, f"duplicate element ids: {duplicates}"
    for target in re.findall(r'data-jump="([^"]+)"', page):
        assert ids.count(target) == 1, f"jump target {target} must be unique"
    overview = page.split('id="overview-dialog"', 1)[1]
    assert overview.count("component-jump") == outcome["components"] == 2


def test_snapshot_gallery_skips_array_results_without_an_id(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)
    valid = _record(
        "01-root",
        "component",
        "badge",
        "on",
        "iphone_light",
        "matched",
        reference=None,
        actual=None,
    )
    (artifacts / "results.jsonl").write_text(
        json.dumps([valid, {"status": "matched"}, {"id": "", "status": "new"}])
    )

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    # The JSON-array fallback must apply the same id validation as the JSONL
    # reader instead of crashing inside deduplication.
    assert outcome["results"] == 1
    assert 'data-id="ios/01-root/component/badge/on__iphone_light"' in page


@pytest.mark.parametrize(
    ("status", "sources", "expected"),
    [
        (
            "changed",
            ("reference", "actual", "diff"),
            ["reference", "actual", "diff", "slider"],
        ),
        ("changed", ("reference", "actual"), ["reference", "actual", "slider"]),
        ("changed", ("reference", "diff"), ["reference", "diff"]),
        ("changed", ("actual", "diff"), ["actual", "diff"]),
        ("failed", ("reference", "actual"), ["reference", "actual", "slider"]),
        ("changed", ("actual",), ["single"]),
        ("changed", ("reference",), ["single"]),
        ("changed", (), ["single"]),
        ("matched", ("reference", "actual", "diff"), ["single"]),
    ],
)
def test_lightbox_views_only_include_available_images(status, sources, expected):
    refs = {
        name: (f"{name}.png" if name in sources else None)
        for name in ("reference", "actual", "diff")
    }
    assert snapshot_html._available_views(status, refs) == expected


def test_snapshot_gallery_embeds_available_lightbox_views(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    embedded = json.loads(page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0])
    by_id = {item["id"]: item for item in embedded["items"]}

    assert all("views" in item for item in embedded["items"])
    for item in embedded["items"]:
        for view in item["views"]:
            if view in ("reference", "actual", "diff"):
                assert item[view] is not None, f"{item['id']} offers {view} without an image"
        if "slider" in item["views"]:
            assert item["reference"] is not None and item["actual"] is not None

    failed = by_id[
        "ios/06-rich-content/component/markdown-code-block/python-basic__iphone_light_largefont"
    ]
    assert failed["actual"] is None and failed["diff"] is None
    assert failed["views"] == ["single"]

    assert "return Array.isArray(item.views)" in page
    assert "item.views" in page
    assert "current.actual || current.reference || current.diff" in page


def test_state_rank_orders_lifecycle_before_alphabetical():
    from repo.reports import snapshot_flows

    states = ["failed", "reconnecting", "live", "loading", "empty", "custom-zeta", "custom-alpha"]
    ordered = sorted(states, key=snapshot_flows.state_rank)
    assert ordered == [
        "loading",
        "empty",
        "live",
        "reconnecting",
        "failed",
        "custom-alpha",
        "custom-zeta",
    ]
    assert snapshot_flows.state_rank("host-offline-cached") < snapshot_flows.state_rank(
        "refresh-failed"
    )
    assert snapshot_flows.state_rank("my-custom-loading-view") < snapshot_flows.state_rank(
        "my-custom-error-view"
    )


def test_snapshot_gallery_builds_ios_flows_and_lightbox_continuity(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_REFERENCE_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    artifacts.mkdir(parents=True)

    records = [
        _record(
            "02-onboarding", "screen", "cloud-welcome", "sign-in-error", "iphone_light", "matched"
        ),
        _record(
            "02-onboarding", "screen", "cloud-welcome", "signed-out", "iphone_light", "matched"
        ),
        _record("02-onboarding", "screen", "cloud-welcome", "signed-out", "iphone_dark", "matched"),
        _record(
            "02-onboarding",
            "screen",
            "cloud-sign-in-progress",
            "starting",
            "iphone_light",
            "matched",
        ),
        _record(
            "02-onboarding",
            "screen",
            "standalone-pairing",
            "scanner-authorized",
            "iphone_light",
            "matched",
        ),
        _record("02-onboarding", "screen", "cloud-directory", "failed", "iphone_light", "matched"),
        _record("02-onboarding", "screen", "cloud-directory", "loading", "iphone_light", "matched"),
        _record("02-onboarding", "screen", "cloud-directory", "loaded", "iphone_light", "matched"),
        _record("03-sessions", "screen", "session-list", "content", "iphone_light", "matched"),
        _record(
            "03-sessions", "sheet", "session-create", "agent-selection", "iphone_light", "matched"
        ),
        _record(
            "04-conversation",
            "screen",
            "conversation-transcript",
            "live",
            "iphone_light",
            "matched",
        ),
    ]
    for record in records:
        _write(root / record["reference"])
    (artifacts / "results.jsonl").write_text("\n".join(json.dumps(r) for r in records) + "\n")

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    embedded = json.loads(page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0])
    by_id = {item["id"]: item for item in embedded["items"]}

    assert outcome["flows"] >= 1
    assert 'id="view-mode-switch" role="group" aria-label="Gallery view">' in page
    assert 'id="flow-ios-onboarding"' in page
    assert "flow-graph" in page
    assert "flow-edges-svg" in page
    assert "flow-state-pill" in page
    assert "flow-sheet-chip" in page
    assert "New session" in page
    assert "flow-nav-pill" in page
    assert "Walk through" in page
    assert 'id="lb-continuity"' in page

    welcome = by_id["ios/02-onboarding/screen/cloud-welcome/signed-out__iphone_light"]
    assert [s["state"] for s in welcome["states"]] == ["signed-out", "sign-in-error"]
    assert [v["variant"] for v in welcome["variants"]] == ["iphone_light", "iphone_dark"]
    assert [link["title"] for link in welcome["flow"]["next"]] == [
        "Sign-in progress",
        "Standalone pairing",
    ]

    directory = by_id["ios/02-onboarding/screen/cloud-directory/loaded__iphone_light"]
    assert [s["state"] for s in directory["states"]] == ["loading", "loaded", "failed"]
    assert [link["title"] for link in directory["flow"]["next"]] == ["Sessions"]

    sessions = by_id["ios/03-sessions/screen/session-list/content__iphone_light"]
    assert [sheet["title"] for sheet in sessions["flow"]["sheets"]] == ["New session"]


def test_snapshot_gallery_merges_multi_platform_runs_and_hub_flows(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_REFERENCE_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    (artifacts / "runs").mkdir(parents=True)
    (artifacts / "results").mkdir(parents=True)

    ios_rec = _record(
        "02-onboarding", "screen", "cloud-welcome", "signed-out", "iphone_light", "matched"
    )
    hub_settings = _record(
        "hub-01-settings",
        "screen",
        "settings",
        "cloud-ready",
        "desktop_light",
        "matched",
        platform="hub",
        id="hub/hub-01-settings/screen/settings/cloud-ready__desktop_light",
        reference="host/desktop/ui/test/__Snapshots__/hub-01-settings/screen/settings/cloud-ready__desktop_light.png",
        actual=".local-docs/snapshots/latest/hub/hub-01-settings/screen/settings/cloud-ready__desktop_light.png",
    )
    hub_enroll = _record(
        "hub-04-enroll-modal",
        "sheet",
        "enroll-modal",
        "empty",
        "desktop_light",
        "matched",
        platform="hub",
        id="hub/hub-04-enroll-modal/sheet/enroll-modal/empty__desktop_light",
        reference="host/desktop/ui/test/__Snapshots__/hub-04-enroll-modal/sheet/enroll-modal/empty__desktop_light.png",
        actual=".local-docs/snapshots/latest/hub/hub-04-enroll-modal/sheet/enroll-modal/empty__desktop_light.png",
    )
    for rec in (ios_rec, hub_settings, hub_enroll):
        _write(root / rec["reference"])
    (artifacts / "results/ios.jsonl").write_text(json.dumps(ios_rec) + "\n")
    (artifacts / "results/hub.jsonl").write_text(
        json.dumps(hub_settings) + "\n" + json.dumps(hub_enroll) + "\n"
    )
    (artifacts / "runs/ios.json").write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "platform": "ios",
                "mode": "verify",
                "runConfiguration": {"xcode": "Xcode 27.3"},
            }
        )
    )
    (artifacts / "runs/hub.json").write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "platform": "hub",
                "mode": "verify",
                "runConfiguration": {"chromium": "Chromium 140"},
            }
        )
    )

    outcome = snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()
    embedded = json.loads(page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0])
    by_id = {item["id"]: item for item in embedded["items"]}

    assert outcome["platforms"] == ["hub", "ios"]
    assert outcome["flows"] == 1
    assert 'class="join segmented" id="view-mode-switch"' in page
    assert 'id="platform-switch" role="group" aria-label="Platform">' in page
    assert 'id="flow-hub-overview"' in page
    assert "Chromium 140" in page
    assert "Xcode 27.3" in page
    assert "./repo test hub-snapshot --only " in by_id[hub_settings["id"]]["reproduce"]
    assert "./repo test ios-snapshot --only " in by_id[ios_rec["id"]]["reproduce"]


def test_snapshot_gallery_hub_only_header_names_browser_and_os(tmp_path, monkeypatch):
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_REFERENCE_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    (artifacts / "runs").mkdir(parents=True)
    (artifacts / "results").mkdir(parents=True)
    record = _record(
        "hub-01-settings",
        "screen",
        "settings",
        "cloud-ready",
        "desktop_light",
        "matched",
        platform="hub",
        id="hub/hub-01-settings/screen/settings/cloud-ready__desktop_light",
    )
    _write(root / record["reference"])
    (artifacts / "results/hub.jsonl").write_text(json.dumps(record) + "\n")
    (artifacts / "runs/hub.json").write_text(
        json.dumps(
            {
                "schemaVersion": 1,
                "platform": "hub",
                "mode": "verify",
                "runConfiguration": {
                    "chromium": "Chromium 140",
                    "os": "Linux 6.8",
                    "arch": "x64",
                    "gitCommit": "abc1234",
                },
            }
        )
    )

    snapshot_html.render(root)

    page = (artifacts / "index.html").read_text()
    assert "Generated: " in page
    assert "Chromium 140 · Linux 6.8 · x64" in page
    assert "Simulator not recorded" not in page


def test_hub_snapshot_reproduce_matches_the_native_describe_test_name(tmp_path, monkeypatch):
    """Hub `--only` selects a substring of Node's `<describe> <test>` full name."""
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_ARTIFACT_ROOT", raising=False)
    monkeypatch.delenv("WHALEREIN_SNAPSHOT_REFERENCE_ROOT", raising=False)
    root = tmp_path / "worktree"
    artifacts = root / ".local-docs/snapshots"
    (artifacts / "results").mkdir(parents=True)
    record = _record(
        "hub-01-settings",
        "screen",
        "settings",
        "cloud-ready",
        "desktop_light",
        "matched",
        platform="hub",
        id="hub/hub-01-settings/screen/settings/cloud-ready__desktop_light",
        test="hub-01-settings/settings/cloud-ready",
    )
    _write(root / record["reference"])
    (artifacts / "results/hub.jsonl").write_text(json.dumps(record) + "\n")

    snapshot_html.render(root)

    page = (artifacts / "index.html").read_text()
    embedded = json.loads(page.split('id="snapshot-data">', 1)[1].split("</script>", 1)[0])
    item = embedded["items"][0]
    assert item["reproduce"] == (
        "./repo test hub-snapshot --only 'hub-01-settings settings/cloud-ready'"
    )


def test_snapshot_server_serves_lightweight_html_and_original_pngs(gallery):
    import threading
    import urllib.request

    root, artifacts = gallery
    outcome = snapshot_html.render(root)
    assert outcome["image_mode"] == "relative"
    server, url = snapshot_html.create_server(root, outcome["html"])
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with urllib.request.urlopen(url, timeout=5) as response:
            assert response.status == 200
            body = response.read().decode("utf-8")
            assert "WhaleRein Snapshot Report" in body
        image_url = (
            url.rsplit("/.local-docs/", 1)[0]
            + "/apps/ios/WhaleReinSnapshotTests/__Snapshots__/01-root/component/"
            "connection-status/online__iphone_light.png"
        )
        with urllib.request.urlopen(image_url, timeout=5) as img_response:
            assert img_response.status == 200
            assert img_response.read() == PNG
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    with pytest.raises(ValueError, match="must be inside repository root"):
        snapshot_html.create_server(root, root.parent / "outside.html")


def test_snapshot_gallery_exposes_daisyui_controls_theme_toggle_and_flow_hooks(gallery):
    root, artifacts = gallery
    snapshot_html.render(root)
    page = (artifacts / "index.html").read_text()

    assert 'id="theme-toggle"' in page
    assert 'class="join segmented" id="platform-switch"' in page
    assert 'class="chips" role="group" aria-label="Status filters" data-catalog-only' in page
    assert 'class="search" data-catalog-only' in page
    assert (
        'class="filter-menus" role="group" aria-label="Snapshot filters" data-catalog-only' in page
    )
    assert 'data-status-bucket="total"' in page
    assert 'data-status-bucket="changed"' in page
    assert "updatePlatformCounts()" in page
    assert "data-flow-walkthrough" in page
