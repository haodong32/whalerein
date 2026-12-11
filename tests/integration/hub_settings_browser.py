"""Exercise the shipping Hub settings UI on the native Linux runner."""

from pathlib import Path
import shutil
import subprocess

import pytest

from environment import ROOT


@pytest.fixture(scope="module")
def hub_settings_browser(tmp_path_factory):
    """Stage the checked-out frontend with its locked native-test dependencies."""
    workspace = tmp_path_factory.mktemp("hub-settings-browser")
    installed = Path("/opt/whalerein-hub-test")
    ignored = shutil.ignore_patterns("node_modules", "dist", ".data")
    for path in ("apps/desktop/ui", "ui", "assets/brand"):
        shutil.copytree(ROOT / path, workspace / path, ignore=ignored)
    (workspace / "node_modules").symlink_to(installed / "node_modules", target_is_directory=True)
    for path in ("apps/desktop/ui/node_modules", "ui/node_modules"):
        shutil.copytree(installed / path, workspace / path, symlinks=True)

    def verify(name):
        result = subprocess.run(
            ["node", "--test", "--test-reporter=tap", f"--test-name-pattern=^{name}$", "test/hub.test.mjs"],
            cwd=workspace / "apps/desktop/ui",
            capture_output=True,
            text=True,
            timeout=90,
        )
        assert result.returncode == 0, "Hub settings browser acceptance failed"
        assert "# pass 1" in result.stdout, "Hub settings browser acceptance was not selected"

    return verify
