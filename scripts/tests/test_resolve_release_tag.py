"""Behaviour of the resolve-release-tag composite action, with a stub `gh`."""

from pathlib import Path

import pytest
from workflow_yaml import ACTIONS, Sandbox, step_body

BODY = step_body(ACTIONS / "resolve-release-tag" / "action.yml", "Resolve release tag")

# Knows two tags; v1.3.0 is the latest release. `main` exists only as a branch,
# so a lookup under refs/tags does not find it.
GH = """
echo "$2" >> "$HOME/calls"
case "$2" in
  repos/example/project/releases/latest) echo v1.3.0 ;;
  repos/example/project/git/ref/tags/v1.2.3) echo refs/tags/v1.2.3 ;;
  repos/example/project/git/ref/tags/v1.3.0) echo refs/tags/v1.3.0 ;;
  *) echo 'gh: Not Found (HTTP 404)' >&2; exit 1 ;;
esac
"""


@pytest.fixture
def sandbox(tmp_path: Path) -> Sandbox:
    sandbox = Sandbox(tmp_path)
    sandbox.stub("gh", GH)
    return sandbox


def test_existing_tag(sandbox: Sandbox) -> None:
    result = sandbox.run(BODY, CANDIDATE="v1.2.3", FALLBACK="none")
    assert result.returncode == 0, result.stdout + result.stderr
    assert sandbox.outputs() == {"tag": "v1.2.3", "version": "1.2.3"}


@pytest.mark.parametrize(
    "candidate",
    [
        'v1.2.3";touch sentinel;#',
        "v1.2.3$(touch sentinel)",
        "v1.2.3`touch sentinel`",
        "v1.2.3\ntag=v9.9.9",
        "main",
        "test-windows-build",
        "v1.2.3/../../heads/main",
        "refs/tags/v1.2.3",
    ],
)
def test_anything_else_is_rejected_before_a_lookup(sandbox: Sandbox, candidate: str) -> None:
    result = sandbox.run(BODY, CANDIDATE=candidate, FALLBACK="latest-release")
    assert result.returncode == 1
    assert result.stdout.startswith("::error::")
    assert len(result.stdout.splitlines()) == 1
    assert sandbox.outputs() == {}
    assert not (sandbox.work / "sentinel").exists()
    assert not (sandbox.home / "calls").exists()


def test_missing_tag_is_rejected(sandbox: Sandbox) -> None:
    result = sandbox.run(BODY, CANDIDATE="v9.9.9", FALLBACK="none")
    assert result.returncode == 1
    assert "::error::could not find the tag" in result.stdout
    assert sandbox.outputs() == {}


def test_empty_tag_without_fallback(sandbox: Sandbox) -> None:
    result = sandbox.run(BODY, CANDIDATE="", FALLBACK="none")
    assert result.returncode == 0
    assert sandbox.outputs() == {"tag": "", "version": ""}


def test_empty_tag_falls_back_to_the_latest_release(sandbox: Sandbox) -> None:
    result = sandbox.run(BODY, CANDIDATE="", FALLBACK="latest-release")
    assert result.returncode == 0, result.stdout + result.stderr
    assert sandbox.outputs() == {"tag": "v1.3.0", "version": "1.3.0"}


def test_unknown_fallback_is_rejected(sandbox: Sandbox) -> None:
    assert sandbox.run(BODY, CANDIDATE="", FALLBACK="newest").returncode == 1
