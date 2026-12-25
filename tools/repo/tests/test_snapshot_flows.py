"""Declarative snapshot flows must match the production navigation they depict."""

from repo.reports import snapshot_flows


def _record(platform, bucket, kind, component, state, variant="desktop_light"):
    return {
        "item": {
            "id": f"{platform}/{bucket}/{kind}/{component}/{state}__{variant}",
            "platform": platform,
            "bucket": bucket,
            "kind": kind,
            "component": component,
            "state": state,
            "variant": variant,
        },
        "platform": platform,
        "bucket": bucket,
        "kind": kind,
        "status": "matched",
        "band": {"order": 0, "key": variant, "label": variant},
        "refs": {"reference": "reference.png"},
        "anchor": f"anchor-{platform}-{component}-{state}-{variant}",
    }


def _flow(records, flow_id):
    continuity = snapshot_flows.build_continuity(records)
    flow = next(flow for flow in continuity["flows"] if flow["id"] == flow_id)
    return flow, continuity["byAnchor"]


def _edges(flow):
    return {(edge["from"], edge["to"]): edge for edge in flow["edges"]}


def test_hub_overview_flow_includes_settings_pairing_and_legacy_advanced_entries():
    records = [
        _record("hub", "hub-01-settings", "screen", "settings", "cloud-ready"),
        _record("hub", "hub-03-advanced", "screen", "advanced", "cloud"),
        _record("hub", "hub-04-enroll-modal", "sheet", "enroll-modal", "empty"),
        _record("hub", "hub-02-pairing", "screen", "pairing", "waiting"),
        _record("hub", "hub-02-pairing", "screen", "pairing", "legacy-relay"),
    ]

    flow, by_anchor = _flow(records, "hub-overview")
    edges = _edges(flow)

    # Settings has "Pair new device" for a configured Standalone server, and the
    # legacy pairing notice opens Advanced settings.
    assert edges[("settings", "pairing")]["label"] == "Pair new device"
    assert edges[("pairing", "advanced")]["label"] == "Open Advanced settings"
    assert edges[("settings", "advanced")]["label"] == "Advanced"
    assert edges[("settings", "enroll")]["label"] == "Connect self-hosted"
    assert edges[("enroll", "pairing")]["label"] == "Pair first phone"
    assert edges[("advanced", "enroll")]["label"] == "Change server / CA"

    settings = by_anchor["anchor-hub-settings-cloud-ready-desktop_light"]
    assert [link["title"] for link in settings["flow"]["next"]] == [
        "Advanced",
        "Enroll server modal",
        "Pair a device",
    ]
    pairing = by_anchor["anchor-hub-pairing-waiting-desktop_light"]
    assert [link["title"] for link in pairing["flow"]["next"]] == ["Advanced"]


def test_ios_settings_flow_attributes_each_confirmation_to_its_presenting_screen():
    records = [
        _record("ios", "07-settings", "screen", "settings", "cloud-signed-in"),
        _record("ios", "07-settings", "screen", "settings", "standalone"),
        _record("ios", "07-settings", "screen", "settings-service", "cloud-production-active"),
        _record("ios", "07-settings", "screen", "settings-device-management", "idle"),
        _record("ios", "07-settings", "screen", "settings-support", "idle"),
        _record("ios", "07-settings", "sheet", "diagnostics", "idle-loading"),
        _record("ios", "07-settings", "sheet", "settings-confirmation-alert", "sign-out-cloud"),
        _record("ios", "07-settings", "sheet", "settings-confirmation-alert", "switch-service"),
        _record("ios", "07-settings", "sheet", "settings-confirmation-alert", "forget-device"),
    ]

    flow, by_anchor = _flow(records, "ios-settings-hub")
    edges = _edges(flow)

    # SettingsView owns the Cloud sign-out alert; SettingsServiceView owns the
    # switch-service alert; device management owns Forget device.
    sign_out = edges[("settings", "confirm-alert")]
    assert sign_out["label"] == "Sign out"
    assert sign_out["targetState"] == "sign-out-cloud"
    switch = edges[("service", "confirm-alert")]
    assert switch["label"] == "Switch service"
    assert switch["targetState"] == "switch-service"
    forget = edges[("devices", "confirm-alert")]
    assert forget["label"] == "Forget device"
    assert forget["targetState"] == "forget-device"
    assert "Standalone" in edges[("settings", "devices")]["label"]

    service = by_anchor["anchor-ios-settings-service-cloud-production-active-desktop_light"]
    switch_link = next(
        link for link in service["flow"]["next"] if link["title"] == "Confirmation alert"
    )
    assert switch_link["action"] == "Switch service"
    assert (
        switch_link["anchor"]
        == "anchor-ios-settings-confirmation-alert-switch-service-desktop_light"
    )

    devices = by_anchor["anchor-ios-settings-device-management-idle-desktop_light"]
    forget_link = next(
        link for link in devices["flow"]["next"] if link["title"] == "Confirmation alert"
    )
    assert (
        forget_link["anchor"]
        == "anchor-ios-settings-confirmation-alert-forget-device-desktop_light"
    )


def test_ios_onboarding_flow_auto_connects_a_sole_host_and_keeps_directory_fallback():
    records = [
        _record("ios", "02-onboarding", "screen", "cloud-welcome", "signed-out"),
        _record("ios", "02-onboarding", "screen", "cloud-sign-in-progress", "starting"),
        _record("ios", "02-onboarding", "screen", "cloud-auto-connecting", "auto-connecting"),
        _record("ios", "02-onboarding", "screen", "cloud-directory", "loaded"),
        _record("ios", "02-onboarding", "screen", "standalone-pairing", "scanner-authorized"),
        _record("ios", "02-onboarding", "sheet", "pairing-confirmation", "pending"),
        _record("ios", "03-sessions", "screen", "session-list", "content"),
    ]

    flow, by_anchor = _flow(records, "ios-onboarding")
    edges = _edges(flow)

    # A sole online host is auto-connected and opened; the directory is the
    # show-all-hosts/fallback path and the picker path when no sole host exists.
    assert edges[("cloud-auto", "sessions")]["label"] == "Auto-connect sole host"
    assert "Show all hosts" in edges[("cloud-auto", "cloud-dir")]["label"]
    assert edges[("cloud-progress", "cloud-dir")]["label"] == "Multiple or offline hosts"
    assert edges[("cloud-dir", "sessions")]["label"] == "Select host"

    auto = by_anchor["anchor-ios-cloud-auto-connecting-auto-connecting-desktop_light"]
    assert {link["title"] for link in auto["flow"]["next"]} == {"Sessions", "Cloud directory"}
    directory = by_anchor["anchor-ios-cloud-directory-loaded-desktop_light"]
    assert {link["title"] for link in directory["flow"]["prev"]} == {
        "Auto-connecting",
        "Sign-in progress",
    }
