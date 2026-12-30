#!/usr/bin/env python3
"""Structural checks on every GitHub Actions workflow and composite action.

The release, Debian and PPA workflows keep building, signing and publishing in
separate jobs, and nothing in CI can run them. What CI can do is refuse an edit
that takes that structure apart: a workflow expression inside a shell body, a
write token next to a compiler, a checkout that leaves its token on disk.

Each rule prints one `ok` or `FAIL` line. The exit status is the number of
failed rules.

Usage: check-workflow-hardening.py [ROOT]

ROOT holds `workflows/` and `actions/`, and defaults to this repository's
`.github`.
"""

import re
import sys
from collections.abc import Iterator
from pathlib import Path

import yaml

# Every job that may hold a write scope, and the scopes it may hold.
WRITE_SCOPES = {
    ("release.yml", "publish"): {"contents"},
    ("release.yml", "promote-release"): {"contents"},
    ("release.yml", "attest"): {"id-token", "attestations"},
    ("debian_build.yml", "publish-deb"): {"contents"},
}

# The only action such a job may use: anything else is third-party code next to
# a write token. The attest job's scopes cannot change a release.
UPLOAD_JOB_ACTIONS = {"actions/download-artifact"}

BUILD_COMMAND = re.compile(r"\b(cargo|dpkg-buildpackage)\b")
NEWEST_RELEASE = re.compile(r"gh release list\b[^\n|]*(--limit[ =]|-L ?)1\b")
SECRET = re.compile(r"\bsecrets\.(?!GITHUB_TOKEN\b)|\bsecrets\[")

Files = dict[str, dict]


def jobs(workflows: Files) -> Iterator[tuple[str, str, dict]]:
    for name, workflow in workflows.items():
        for job_name, job in (workflow.get("jobs") or {}).items():
            yield name, job_name, job


def steps(workflows: Files, actions: Files) -> Iterator[tuple[str, dict]]:
    """Every step with a label that says where it is."""
    for name, job_name, job in jobs(workflows):
        for index, step in enumerate(job.get("steps") or []):
            yield f"{name}: {job_name}/{step.get('name', index)}", step
    for name, action in actions.items():
        for index, step in enumerate((action.get("runs") or {}).get("steps") or []):
            yield f"{name}: {step.get('name', index)}", step


def code(step: dict) -> str:
    """The step's shell body without its comment lines."""
    lines = (step.get("run") or "").splitlines()
    return "\n".join(line for line in lines if not line.lstrip().startswith("#"))


def write_scopes(permissions: object) -> set[str]:
    """The scopes a `permissions:` value grants beyond read."""
    if isinstance(permissions, dict):
        return {s for s, access in permissions.items() if access not in ("read", "none")}
    return set() if permissions in (None, "read-all") else {str(permissions)}


def action_of(step: dict) -> str:
    return str(step.get("uses", "")).split("@")[0]


def uses(step: dict, action: str) -> bool:
    return action_of(step).endswith(action)


def expand(job_steps: list[dict], actions: Files) -> Iterator[dict]:
    """The steps, each followed by those of the local composite action it uses."""
    for step in job_steps:
        yield step
        local = action_of(step)
        if local.startswith("./"):
            action = actions.get(f"actions/{Path(local).name}/action.yml") or {}
            yield from expand((action.get("runs") or {}).get("steps") or [], actions)


def check(workflows: Files, actions: Files) -> list[tuple[str, list[str]]]:
    """Each rule with the places that break it."""
    every_step = list(steps(workflows, actions))

    interpolated = [where for where, step in every_step if "${{" in str(step.get("run", ""))]

    top_level = [
        name
        for name, workflow in workflows.items()
        if workflow.get("permissions") is None or write_scopes(workflow["permissions"])
    ]

    not_allowed = [
        f"{name}: {job_name} ({', '.join(sorted(extra))})"
        for name, job_name, job in jobs(workflows)
        if (extra := write_scopes(job.get("permissions")) - WRITE_SCOPES.get((name, job_name), set()))
    ]

    mixed = []
    for name, job_name, job in jobs(workflows):
        writes = "contents" in write_scopes(job.get("permissions"))
        # Secrets count as well as the environment, because repository secrets
        # need none. Outside release.yml the PPA job signs what it vendored.
        shared_env = str(workflows[name].get("env") or "")
        signs = name == "release.yml" and (
            "environment" in job or bool(SECRET.search(str(job) + shared_env))
        )
        for step in expand(job.get("steps") or [], actions):
            if (writes or signs) and (found := BUILD_COMMAND.search(code(step))):
                mixed.append(f"{name}: {job_name} runs {found[1]}")
            if writes and uses(step, "actions/checkout"):
                mixed.append(f"{name}: {job_name} checks out a repository")
        if writes and "environment" in job:
            mixed.append(f"{name}: {job_name} names an environment")

    persisted = [
        where
        for where, step in every_step
        if uses(step, "actions/checkout")
        and str((step.get("with") or {}).get("persist-credentials")).lower() != "false"
    ]

    uploads = [
        where
        for where, step in every_step
        if uses(step, "softprops/action-gh-release") or NEWEST_RELEASE.search(code(step))
    ]
    uploads += [
        f"{name}: {job_name} uses {action_of(step)}"
        for name, job_name, job in jobs(workflows)
        if "contents" in write_scopes(job.get("permissions"))
        for step in job.get("steps") or []
        if "uses" in step
        and action_of(step) not in UPLOAD_JOB_ACTIONS
        and not uses(step, "actions/checkout")  # rule 4 reports it
    ]

    cached = []
    for step in (
        step
        for name, _, job in jobs(workflows)
        if name == "release.yml"
        for step in job.get("steps") or []
    ):
        label = str(step.get("name") or step.get("uses"))
        if uses(step, "actions/setup-protoc"):
            # Its cache step is switched off by an input.
            if str((step.get("with") or {}).get("cache")).lower() != "false":
                cached.append(f"release.yml: {label} does not pass cache: 'false'")
            continue
        cached += [
            f"release.yml: {label} uses {action_of(inner)}"
            for inner in expand([step], actions)
            if "cache" in action_of(inner).lower()
        ]

    return [
        ("1: no run: body contains a workflow expression", interpolated),
        ("2: every workflow declares top-level permissions, read at most", top_level),
        ("3: write scopes appear only on the allow-listed jobs", not_allowed),
        ("4: no job that can write or sign also builds", mixed),
        ("5: every checkout sets persist-credentials: false", persisted),
        ("6: no upload action next to a write token, no newest-release guess", uploads),
        ("7: release.yml restores nothing from the Actions cache", cached),
    ]


def load(paths: list[Path], root: Path) -> Files:
    files = {}
    for path in paths:
        # `actions/<name>/action.yml` needs its directory to be told apart.
        name = path.name if path.parent.name == "workflows" else str(path.relative_to(root))
        files[name] = yaml.safe_load(path.read_text(encoding="utf-8"))
    return files


def main(argv: list[str]) -> int:
    default = Path(__file__).resolve().parents[1] / ".github"
    root = Path(argv[1]) if len(argv) > 1 else default
    workflows = load(sorted((root / "workflows").glob("*.y*ml")), root)
    actions = load(sorted((root / "actions").glob("*/action.y*ml")), root)
    if not workflows:
        sys.stderr.write(f"no workflow files under {root}\n")
        return 1

    failures = 0
    for rule, offenders in check(workflows, actions):
        print(f"  {'FAIL' if offenders else 'ok  '}  {rule}")
        for offender in offenders:
            print(f"          {offender}")
        failures += bool(offenders)
    return failures


if __name__ == "__main__":
    sys.exit(main(sys.argv))
