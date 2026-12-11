"""Browser acceptance for the settings window now owned by the desktop Hub."""

import pytest


pytestmark = pytest.mark.__getattr__("native-dsh")


def test_native_settings_advanced_fields_and_network_failure_copy(rust_scenario, hub_settings_browser):
    """The Hub renders its current relay address field and a recoverable network error."""
    hub_settings_browser("test_native_settings_advanced_fields_and_network_failure_copy")
    assert rust_scenario.access.child.poll() is None
    assert rust_scenario.plugin.child.poll() is None

