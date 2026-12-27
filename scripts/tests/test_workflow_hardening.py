"""The structural checker passes on this repository and fails on each fixture."""

import re
import subprocess
import sys
from pathlib import Path

import pytest
import yaml
from workflow_yaml import ROOT, WORKFLOWS

CHECKER = ROOT / "scripts" / "check-workflow-hardening.py"
FIXTURES = Path(__file__).resolve().parent / "fixtures" / "workflows"


def run_checker(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(CHECKER), *args], capture_output=True, text=True, check=False
    )


def test_repository_passes() -> None:
    result = run_checker()
    assert result.returncode == 0, result.stdout
    assert result.stdout.count("  ok  ") == 7


@pytest.mark.parametrize("fixture", sorted(p.name for p in FIXTURES.iterdir()))
def test_fixture_fails_its_rule_only(fixture: str) -> None:
    result = run_checker(str(FIXTURES / fixture))
    failed = [line.split()[1] for line in result.stdout.splitlines() if "FAIL" in line]
    assert failed == [f"{fixture.split('-')[1]}:"], result.stdout
    assert result.returncode == 1


def test_every_rule_has_a_fixture() -> None:
    assert {p.name.split("-")[1] for p in FIXTURES.iterdir()} == set("1234567")


def test_an_empty_directory_is_not_a_pass(tmp_path: Path) -> None:
    assert run_checker(str(tmp_path)).returncode != 0


def test_release_job_graph() -> None:
    release = yaml.safe_load((WORKFLOWS / "release.yml").read_text(encoding="utf-8"))
    jobs = release["jobs"]
    assert {name for name, job in jobs.items() if "environment" in job} == {
        "sign-macos",
        "sign-windows",
    }
    assert {"build", "sign-macos", "sign-windows"} <= set(jobs["publish"]["needs"])
    assert "publish" in jobs["attest"]["needs"]
    assert "publish" in jobs["promote-release"]["needs"]
    # `!cancelled()` alone would run these after a failed setup, whose outputs
    # may already be set.
    for job in ("sign-macos", "sign-windows", "publish"):
        assert "needs.setup.result == 'success'" in jobs[job]["if"]
    # An empty tag is a dry run. attest and promote-release require publish.
    assert "needs.setup.outputs.tag != ''" in jobs["publish"]["if"]
    for job in ("attest", "promote-release"):
        assert "needs.publish.result == 'success'" in jobs[job]["if"]


def test_signed_targets_match_the_build_matrix() -> None:
    """The signing jobs name their targets; the build matrix has its own list."""
    release = yaml.safe_load((WORKFLOWS / "release.yml").read_text(encoding="utf-8"))
    body = next(s["run"] for s in release["jobs"]["setup"]["steps"] if s.get("id") == "resolve")
    matrix = yaml.safe_load(body.split("ALL='", 1)[1].split("'", 1)[0])
    built = {entry["target"]: entry["asset_name"] for entry in matrix}
    windows = release["jobs"]["sign-windows"]["strategy"]["matrix"]["include"]
    assert {e["target"]: e["asset_name"] for e in windows} == {
        t: a for t, a in built.items() if t.endswith("-pc-windows-msvc")
    }
    assert release["jobs"]["sign-macos"]["env"]["ASSET"] == f"{built['aarch64-apple-darwin']}.zip"


def test_release_builds_of_the_amd_plugin_unwind() -> None:
    """The crate refuses to compile with the release profile's panic = "abort"."""
    builds = []
    for path in sorted(WORKFLOWS.glob("*.yml")):
        for job in yaml.safe_load(path.read_text(encoding="utf-8"))["jobs"].values():
            for step in job.get("steps") or []:
                env = (step.get("env") or {}).get("CARGO_PROFILE_RELEASE_PANIC")
                for line in (step.get("run") or "").splitlines():
                    if (
                        re.search(r"\bcargo build\b", line)
                        and re.search(r"--release\b", line)
                        and re.search(r"all-smi-amd-plugin|--workspace\b|--all\b", line)
                    ):
                        unwinds = env == "unwind" or "CARGO_PROFILE_RELEASE_PANIC=unwind " in line
                        builds.append((path.name, unwinds))
    assert sorted(builds) == [("ci.yml", True), ("release.yml", True)]
