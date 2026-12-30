"""The release steps that verify downloads, handle key material and upload."""

import hashlib
import io
import re
import tarfile
import zipfile
from pathlib import Path

import pytest
import yaml
from workflow_yaml import ACTIONS, WORKFLOWS, Sandbox, step_body

PROTOC = step_body(ACTIONS / "setup-protoc" / "action.yml", "Install protoc (if cache miss)")
SIGNING = ACTIONS / "macos-signing-setup" / "action.yml"
RCODESIGN = step_body(SIGNING, "Install rcodesign")
SIGN_MACOS = step_body(WORKFLOWS / "release.yml", "Sign macOS binary")
PACKAGE_LINUX = step_body(WORKFLOWS / "release.yml", "Package Linux binary (tar.gz)")
PUBLISH = step_body(WORKFLOWS / "release.yml", "Upload to the release")
DEBIAN = step_body(WORKFLOWS / "debian_build.yml", "Download release binary")

# Copies $HOME/served to the path after `-o`.
CURL = """
while [ $# -gt 0 ]; do
  if [ "$1" = -o ]; then cp "$HOME/served" "$2"; exit; fi
  shift
done
exit 2
"""


@pytest.fixture
def sandbox(tmp_path: Path) -> Sandbox:
    sandbox = Sandbox(tmp_path)
    sandbox.stub("curl", CURL)
    # Present on macOS and on GitHub's Linux images, but not everywhere.
    sandbox.stub("shasum", 'shift 2; exec sha256sum "$@"')
    return sandbox


def tar_gz(name: str, content: bytes) -> bytes:
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
        info = tarfile.TarInfo(name)
        info.size, info.mode = len(content), 0o755
        archive.addfile(info, io.BytesIO(content))
    return buffer.getvalue()


def expecting(body: str, content: bytes) -> str:
    """`body` with every recorded SHA-256 replaced by that of `content`."""
    body, count = re.subn(r"\b[0-9a-f]{64}\b", hashlib.sha256(content).hexdigest(), body)
    assert count > 0
    return body


# --- protoc


def protoc_archive() -> bytes:
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("bin/protoc", "protoc")
    return buffer.getvalue()


def test_protoc_with_an_unexpected_checksum_is_not_installed(sandbox: Sandbox) -> None:
    (sandbox.home / "served").write_bytes(protoc_archive())
    result = sandbox.run(PROTOC, VERSION="31.1", PLATFORM="linux-x86_64")
    assert result.returncode != 0
    assert not (sandbox.home / ".local").exists()


def test_protoc_with_the_expected_checksum_is_installed(sandbox: Sandbox) -> None:
    (sandbox.home / "served").write_bytes(protoc_archive())
    body = expecting(PROTOC, protoc_archive())
    result = sandbox.run(body, VERSION="31.1", PLATFORM="linux-x86_64")
    assert result.returncode == 0, result.stdout + result.stderr
    assert (sandbox.home / ".local/protoc-31.1/bin/protoc").exists()


def test_protoc_without_a_recorded_checksum_is_refused(sandbox: Sandbox) -> None:
    result = sandbox.run(PROTOC, VERSION="99.0", PLATFORM="linux-x86_64")
    assert result.returncode == 1
    assert "::error::no checksum recorded" in result.stdout


# --- rcodesign


RCODESIGN_ARCHIVE = tar_gz("apple-codesign/rcodesign", b"#!/bin/sh\necho 'rcodesign 0.29.0'\n")


def test_rcodesign_with_an_unexpected_checksum_is_not_installed(sandbox: Sandbox) -> None:
    (sandbox.home / "served").write_bytes(RCODESIGN_ARCHIVE)
    result = sandbox.run(RCODESIGN, SIGNING_READY="true")
    assert result.returncode != 0
    assert not (sandbox.home / ".rcodesign").exists()


def test_rcodesign_with_the_expected_checksum_is_installed(sandbox: Sandbox) -> None:
    (sandbox.home / "served").write_bytes(RCODESIGN_ARCHIVE)
    result = sandbox.run(expecting(RCODESIGN, RCODESIGN_ARCHIVE), SIGNING_READY="true")
    assert result.returncode == 0, result.stdout + result.stderr
    assert (sandbox.home / ".rcodesign/rcodesign").exists()


# --- key material


def test_cleanup_runs_even_when_signing_setup_fails(sandbox: Sandbox) -> None:
    steps = yaml.safe_load((WORKFLOWS / "release.yml").read_text())["jobs"]["sign-macos"]["steps"]
    names = [step["name"] for step in steps]
    index = names.index("Clean up macOS signing files")
    assert names.index("Sign macOS binary") < index < names.index("Notarize macOS binary")
    cleanup = steps[index]
    assert cleanup["if"] == "always()"

    # Setup can fail before exporting PEM_FILE or entering the signing step.
    files = [sandbox.temp / name for name in ("original.p12", "signing.pem")]
    for path in files:
        path.touch()
    for _ in range(2):
        result = sandbox.run(cleanup["run"])
        assert result.returncode == 0, result.stderr
        assert not any(path.exists() for path in files)


def test_promotion_requires_successful_attestation() -> None:
    jobs = yaml.safe_load((WORKFLOWS / "release.yml").read_text())["jobs"]
    promote = jobs["promote-release"]
    assert "attest" in promote["needs"]
    assert "&& needs.attest.result == 'success' &&" in " ".join(promote["if"].split())


def test_certificate_password_is_not_an_argument() -> None:
    body = step_body(SIGNING, "Prepare signing certificate (rcodesign)")
    assert "pass:" not in body
    assert "-passin env:APPLE_CERTIFICATE_PASSWORD" in body


@pytest.mark.parametrize("rcodesign_status", [0, 1])
def test_private_key_does_not_outlive_the_signing_step(
    sandbox: Sandbox, rcodesign_status: int
) -> None:
    pem = sandbox.temp / "signing.pem"
    pem.write_text("key", encoding="utf-8")
    (sandbox.work / "unsigned").mkdir()
    (sandbox.work / "unsigned/all-smi").touch()
    sandbox.stub("rcodesign", f'test -s "$PEM_FILE" && exit {rcodesign_status}')
    sandbox.stub(
        "codesign",
        "echo 'Authority=Developer ID Application: Example'\n"
        "echo 'flags=0x10000(runtime)'\n"
        "echo Identifier=com.example.app",
    )
    result = sandbox.run(
        SIGN_MACOS, PEM_FILE=str(pem), ARTIFACT_NAME="all-smi", BUNDLE_ID="com.example.app"
    )
    assert result.returncode == rcodesign_status, result.stdout + result.stderr
    assert not pem.exists()


# --- release archives


@pytest.mark.parametrize("plugin", [True, False])
def test_linux_archive_does_not_record_the_builder(sandbox: Sandbox, plugin: bool) -> None:
    release = sandbox.work / "target/some-target/release"
    release.mkdir(parents=True)
    (sandbox.work / "docs/man").mkdir(parents=True)
    (sandbox.work / "docs/man/all-smi.1").touch()
    (release / "all-smi").touch(mode=0o755)
    (release / "liball_smi_amd.so").touch()
    # GNU tar takes defaults from here. They stand in for a builder's account,
    # so the test also means something when it runs as root.
    result = sandbox.run(
        PACKAGE_LINUX,
        TARGET="some-target",
        ARTIFACT_NAME="all-smi",
        ASSET_NAME="asset",
        AMD_PLUGIN_BUILT=str(plugin).lower(),
        TAR_OPTIONS="--owner=builder:1234 --group=builder:1234",
    )
    assert result.returncode == 0, result.stdout + result.stderr
    with tarfile.open(sandbox.work / "asset.tar.gz") as archive:
        members = archive.getmembers()
    expected = {".", "./all-smi", "./all-smi.1"} | ({"./liball_smi_amd.so"} if plugin else set())
    assert {m.name for m in members} == expected
    assert {(m.uid, m.gid, m.uname, m.gname) for m in members} == {(0, 0, "", "")}
    assert next(m for m in members if m.name == "./all-smi").mode == 0o755


# --- release downloads and uploads


@pytest.mark.parametrize("matches", [True, False])
def test_debian_build_checks_the_archive_before_unpacking(sandbox: Sandbox, matches: bool) -> None:
    archive = tar_gz("all-smi", b"binary")
    digest = hashlib.sha256(archive if matches else b"something else").hexdigest()
    (sandbox.home / "a.tar.gz").write_bytes(archive)
    (sandbox.home / "a.tar.gz.sha256").write_text(f"{digest}  a.tar.gz\n", encoding="utf-8")
    sandbox.stub("gh", 'cp "$HOME"/a.tar.gz* .')
    sandbox.stub("git", "exit 1")
    result = sandbox.run(DEBIAN, TAG="v1.2.3", ASSET="a.tar.gz")
    assert (result.returncode == 0) is matches, result.stdout + result.stderr
    assert (sandbox.work / "all-smi").exists() is matches


def test_publish_uploads_every_file(sandbox: Sandbox) -> None:
    sandbox.stub("gh", 'printf "%s\\n" "$@" > "$HOME/args"')
    (sandbox.work / "dist").mkdir()
    (sandbox.work / "sbom").mkdir()
    for name in ("dist/a.zip", "dist/a.zip.sha256", "sbom/b.cdx.json"):
        (sandbox.work / name).touch()
    assert sandbox.run(PUBLISH, TAG="v1.2.3").returncode == 0
    assert (sandbox.home / "args").read_text(encoding="utf-8").split() == [
        *("release", "upload", "v1.2.3"),
        *("dist/a.zip", "dist/a.zip.sha256", "sbom/b.cdx.json"),
        "--clobber",
    ]


def test_publish_does_not_need_the_sbom(sandbox: Sandbox) -> None:
    sandbox.stub("gh", 'printf "%s\\n" "$@" > "$HOME/args"')
    (sandbox.work / "dist").mkdir()
    (sandbox.work / "dist/a.zip").touch()
    assert sandbox.run(PUBLISH, TAG="v1.2.3").returncode == 0
    assert "sbom" not in (sandbox.home / "args").read_text(encoding="utf-8")


def test_publish_fails_without_an_archive(sandbox: Sandbox) -> None:
    sandbox.stub("gh", 'touch "$HOME/called"')
    (sandbox.work / "sbom").mkdir()
    (sandbox.work / "sbom/b.cdx.json").touch()
    assert sandbox.run(PUBLISH, TAG="v1.2.3").returncode == 1
    assert not (sandbox.home / "called").exists()
