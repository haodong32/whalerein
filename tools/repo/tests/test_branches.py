import subprocess
from pathlib import Path

import repo.branches as branches


def test_accepts_valid_standard_release_and_protected_branches():
    for name in (
        "main",
        "feat/session-sliding-renewal",
        "fix/foreground-reconnect-latency",
        "docs/branch-convention",
        "test/core-coverage",
        "refactor/app-state-bootstrap",
        "chore/upgrade-rust-toolchain",
        "ci/ios-simulator-cache",
        "feat/v2",
        "release/0.5.0",
        "release/1.2.3-rc.1",
        "release/10.20.30-rc.12",
    ):
        assert branches.branch_errors(name) == [], name


def test_rejects_empty_invalid_prefix_casing_and_separator_shapes():
    assert "empty" in branches.branch_errors("")[0]
    for name in (
        "codex/fix-reconnect",
        "feature/reconnect",
        "fix/Reconnect_Bug",
        "fix/reconnect_bug",
        "feat/a/b",
        "chore/branch-convention-",
        "chore/-branch-convention",
        "chore/branch--convention",
        "chore/",
        "release/next",
        "release/v0.5.0",
        "release/0.5",
        "release/0.5.0-",
        "release/2.0.0-beta.12",
        "release/0.5.0-abc",
        "release/01.02.003",
        "release/1.2.3-rc.01",
        "release/1.2.3-rc",
        "release/1.2.3-rc.",
        "release/1.2.3-rc.1.2",
        "release/1.2.3-beta.1",
        "random-branch",
    ):
        assert branches.branch_errors(name), name


def test_release_branch_accepts_only_stable_or_numbered_rc_versions():
    valid = (
        "release/0.5.0",
        "release/1.2.3-rc.1",
        "release/10.20.30-rc.12",
    )
    invalid = (
        "release/2.0.0-beta.12",
        "release/0.5.0-abc",
        "release/0.5.0-rc.0.1",
        "release/01.02.003",
        "release/1.02.3",
        "release/1.2.03",
        "release/1.2.3-rc.01",
        "release/1.2.3-RC.1",
        "release/1.2",
        "release/1.2.3.4",
        "release/1.2.3+build",
    )
    for name in valid:
        assert branches.branch_errors(name) == [], name
    for name in invalid:
        errors = branches.branch_errors(name)
        assert errors, name
        assert "release/<version>" in errors[0]


def test_rejects_branch_name_exceeding_length_limit():
    valid_at_limit = "feat/" + ("a" * (branches.BRANCH_LIMIT - len("feat/")))
    assert len(valid_at_limit) == branches.BRANCH_LIMIT
    assert branches.branch_errors(valid_at_limit) == []

    too_long = "feat/" + ("a" * (branches.BRANCH_LIMIT - len("feat/") + 1))
    errors = branches.branch_errors(too_long)
    assert any(str(branches.BRANCH_LIMIT) in item for item in errors)


def test_pre_push_validates_heads_skips_deletions_and_tags():
    sha = "a" * 40
    zero = "0" * 40
    valid_payload = "\n".join(
        [
            "",
            f"refs/heads/feat/valid-branch {sha} refs/heads/feat/valid-branch {zero}",
            f"refs/heads/main {sha} refs/heads/main {sha}",
            f"refs/tags/v0.5.0 {sha} refs/tags/v0.5.0 {zero}",
            f"(delete) {zero} refs/heads/codex/legacy-branch {sha}",
            f"refs/heads/codex/legacy-branch {zero} refs/heads/codex/legacy-branch {sha}",
        ]
    )
    assert branches.pre_push_errors(valid_payload) == []


def test_pre_push_rejects_invalid_local_remote_and_malformed_lines():
    sha = "b" * 40
    zero = "0" * 40
    payload = "\n".join(
        [
            f"refs/heads/codex/old-name {sha} refs/heads/codex/old-name {zero}",
            f"refs/heads/feat/good-local {sha} refs/heads/bad/remote {zero}",
            "not-a-valid-line",
        ]
    )
    errors = branches.pre_push_errors(payload)
    assert len(errors) == 3
    assert "codex/old-name" in errors[0]
    assert "bad/remote" in errors[1]
    assert "malformed" in errors[2]


def test_main_supports_cli_args_and_stdin_modes():
    sha = "c" * 40
    zero = "0" * 40
    assert branches.main(["feat/good-branch", "release/1.0.0"]) == 0
    assert branches.main(["codex/bad-branch"]) == 1
    assert (
        branches.main(
            [],
            stdin_text=f"refs/heads/fix/ok {sha} refs/heads/fix/ok {zero}\n",
        )
        == 0
    )
    assert (
        branches.main(
            [],
            stdin_text=f"refs/heads/codex/nope {sha} refs/heads/codex/nope {zero}\n",
        )
        == 1
    )


def test_pre_push_hook_script_rejects_invalid_branch_before_git_lfs():
    root = Path(__file__).resolve().parents[3]
    hook = root / "tools/hooks/pre-push"
    sha = "d" * 40
    zero = "0" * 40
    completed = subprocess.run(
        [str(hook), "origin", "https://example.invalid/repo.git"],
        input=f"refs/heads/codex/invalid-push {sha} refs/heads/codex/invalid-push {zero}\n",
        capture_output=True,
        text=True,
        check=False,
    )
    assert completed.returncode == 1
    assert "codex/invalid-push" in completed.stderr
