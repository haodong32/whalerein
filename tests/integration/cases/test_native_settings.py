"""Browser acceptance for the settings window now owned by the desktop Hub."""

import pytest

from hub_settings_browser import hub_settings_browser

pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_settings_advanced_fields_and_network_failure_copy(rust_scenario, hub_settings_browser):
    """The Hub renders its current relay address field and a recoverable network error."""
    hub_settings_browser("test_native_settings_advanced_fields_and_network_failure_copy")
    assert rust_scenario.access.child.poll() is None
    assert rust_scenario.plugin.child.poll() is None


def test_native_settings_narrow_theme_and_keyboard(rust_scenario, rust_paired_device, hub_settings_browser):
    """Narrow system themes and keyboard confirmation leave a cancelled revocation intact."""
    device_id = rust_paired_device.identity["device_id"]
    grant = rust_scenario.active_grant(device_id)
    assert grant
    hub_settings_browser("test_native_settings_narrow_theme_and_keyboard")
    assert rust_scenario.active_grant(device_id) == grant
