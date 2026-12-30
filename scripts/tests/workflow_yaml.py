"""Run the `run:` body of a workflow or action step from the committed YAML.

The tests execute what ships, not a copy of it, so an edit that breaks a step
fails here even if nobody updates the test.
"""

import os
import subprocess
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"
ACTIONS = ROOT / ".github" / "actions"


def step_body(path: Path, name: str) -> str:
    """The `run:` body of the only step called `name` in `path`."""
    document = yaml.safe_load(path.read_text(encoding="utf-8"))
    groups = [document["runs"]] if "runs" in document else document["jobs"].values()
    found = [s["run"] for g in groups for s in g.get("steps", []) if s.get("name") == name]
    assert len(found) == 1, f"{len(found)} steps named {name!r} in {path.name}"
    return found[0]


class Sandbox:
    """A working directory with stub commands ahead of the real ones on PATH."""

    def __init__(self, tmp_path: Path) -> None:
        self.work = tmp_path / "work"
        self.home = tmp_path / "home"
        self.temp = tmp_path / "runner-temp"
        self.bin = tmp_path / "bin"
        for directory in (self.work, self.home, self.temp, self.bin):
            directory.mkdir()
        self.output = tmp_path / "output"
        self.output.touch()

    def stub(self, name: str, script: str) -> None:
        path = self.bin / name
        path.write_text(f"#!/bin/bash\n{script}\n", encoding="utf-8")
        path.chmod(0o755)

    def run(self, body: str, **env: str) -> subprocess.CompletedProcess[str]:
        # The options GitHub uses for `shell: bash`. A step without a `shell:`
        # gets only `-e`, so its body has to set pipefail itself.
        return subprocess.run(
            ["bash", "--noprofile", "--norc", "-eo", "pipefail", "-c", body],
            cwd=self.work,
            env={
                "PATH": f"{self.bin}:{os.environ['PATH']}",
                "HOME": str(self.home),
                "RUNNER_TEMP": str(self.temp),
                "GITHUB_OUTPUT": str(self.output),
                "GITHUB_ENV": str(self.output),
                "GITHUB_PATH": str(self.output),
                "GITHUB_REPOSITORY": "example/project",
                **env,
            },
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )

    def outputs(self) -> dict[str, str]:
        lines = self.output.read_text(encoding="utf-8").splitlines()
        return dict(line.split("=", 1) for line in lines)
