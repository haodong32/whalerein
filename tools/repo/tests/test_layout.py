import subprocess

import pytest

from repo import layout


def test_layout_gate_ignores_metadata_and_build_output(tmp_path, monkeypatch):
    subprocess.run(["git", "init", "-q"], cwd=tmp_path, check=True)
    (tmp_path / ".gitignore").write_text("/target/\n")
    for name in ["services", "target", ".github"]:
        folder = tmp_path / name
        folder.mkdir()
        (folder / "file").touch()
    monkeypatch.chdir(tmp_path)
    layout.main()

    (tmp_path / "packages").mkdir()
    (tmp_path / "packages/file").touch()
    with pytest.raises(SystemExit, match="Unexpected top-level component directories: packages"):
        layout.main()
