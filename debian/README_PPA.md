# Ubuntu PPA Setup Guide

This guide explains how to set up the Debian packaging and Ubuntu PPA upload for all-smi.

## Prerequisites

1. **Launchpad Account**: Create an account at https://launchpad.net
2. **PPA Created**: Create a PPA at https://launchpad.net/~YOUR_USERNAME/+archive/ubuntu/+new
3. **GPG Key**: Generate and upload a GPG key to Launchpad

## Setting up GitHub Secrets

The upload job runs in the `packaging` environment, so configure these secrets under Settings → Environments → packaging → Environment secrets:

### Required Secrets

1. **GPG_PRIVATE_KEY**
   ```bash
   # Export your GPG private key
   gpg --armor --export-secret-keys YOUR_KEY_ID > private.key
   
   # Copy the contents of private.key to this secret
   ```

2. **GPG_PASSPHRASE** (Optional)
   ```bash
   # If your GPG key has a passphrase, add it as a secret
   # This is the passphrase you use to unlock your GPG key
   ```

The workflow reads the key fingerprint from the imported key, so no key ID secret is needed. Export only the key registered with Launchpad: the first secret key found is the one used for signing.

## Workflow Usage

PPA uploads are manual. A GitHub release does not upload to the PPA by itself.

1. Go to Actions → "Upload to Launchpad PPA"
2. Click "Run workflow"
3. Enter the release tag (e.g., "v0.31.2"), or leave it empty for the latest release
4. Choose the target distributions (default: `jammy,noble,resolute`)

Or from the command line:

```bash
gh workflow run launchpad_ppa.yml -f release_tag=v0.31.2
```

The workflow checks out the release tag, overlays the current `debian/` directory, vendors the Rust dependencies, then signs the source package with `debsign` and uploads it. Launchpad compiles the binary packages afterwards, so a successful workflow run does not mean the packages are available yet. Check the build state on the [PPA packages page](https://launchpad.net/~lablup/+archive/ubuntu/backend-ai/+packages).

The separate "Build Debian Packages" workflow (`debian_build.yml`) runs automatically after a successful release. It wraps the prebuilt release binaries in `.deb` files and attaches them to the GitHub release; it does not touch the PPA.

## PPA Configuration

The workflow is configured to upload to: `ppa:lablup/backend-ai`

To change this:
1. Edit `.github/workflows/launchpad_ppa.yml`
2. Update the `incoming` field in the dput configuration:
   ```
   incoming = ~YOUR_LAUNCHPAD_USERNAME/ubuntu/YOUR_PPA_NAME/
   ```
3. Update the `-p lablup/backend-ai` argument of `update-changelog.sh` in the same file, which looks up existing versions in the PPA

## Installing from PPA

Once packages are uploaded and built by Launchpad:

```bash
# Add the PPA
sudo add-apt-repository ppa:lablup/backend-ai
sudo apt update

# Install all-smi
sudo apt install all-smi
```

all-smi does not install, require, or replace an NVIDIA driver. The driver is a `Suggests` relation, which apt does not install by default, so an existing driver from any repository is left untouched and a host with no driver still installs cleanly. Install your driver first, from whichever repository you prefer (the Ubuntu archive or NVIDIA's CUDA repository), then install all-smi.

Do not run `apt install --install-suggests all-smi` on a host whose NVIDIA driver comes from the CUDA repository. `--install-suggests` turns the `Suggests` hint into an installed set, and apt may resolve `nvidia-utils`/`nvidia-driver` to the Ubuntu archive's `*-server` packages, which is the destructive transaction issue #475 describes: the CUDA-repo driver is replaced, its DKMS kernel module is removed, and the install aborts on a firmware file conflict. Plain `apt install all-smi` is the supported path.

## Updating Changelog

The workflow regenerates `debian/changelog` from the GitHub release. To do the same locally, run the script from the repository root (it needs `gh`, `jq`, and GNU `date`):

```bash
./debian/update-changelog.sh -d noble v0.31.2
```

This overwrites `debian/changelog`. Without a tag, the script processes the latest 100 releases.

## Package Structure

- **Source Package**: Only sources and vendored crates are uploaded; Launchpad compiles all-smi for each distribution and architecture
- **Multi-Architecture**: Built for amd64 and arm64
- **Multi-Distribution**: Ubuntu 22.04 (jammy), 24.04 (noble), and 26.04 (resolute)

## Rust Toolchain

The build uses the versioned `rustc-X.Y` and `cargo-X.Y` packages named in `debian/control`. They must be at least the minimum Rust version in `Cargo.toml`, and may be newer. The Ubuntu archives do not carry a new enough version for the supported distributions, so the packages come from the `~lablup/+archive/ubuntu/rustc-release` PPA, which the target PPA must list as a dependency. See "Rust Version Requirements" in [README.packaging](README.packaging) for the current version and the state of each distribution.

`debian/rules` prefers the versioned toolchain, falls back to the unversioned `rustc` and `cargo`, and stops the build if the selected version is too old.

### Raising the Rust Version

1. Confirm that the new `rustc-X.Y` and `cargo-X.Y` packages are published in the `rustc-release` PPA for every target distribution and architecture
2. Update `Build-Depends` in `debian/control` and `debian/control.source`, and the version checks in `debian/rules` and `debian/rules.source` (CI requires each pair to stay byte-identical)
3. Update `vendor_rust` and `toolchain_source` in `.github/workflows/launchpad_ppa.yml`
4. Update the versions in `debian/README.packaging`

To raise the minimum Rust version for building from source as well, also update `rust-version` in both `Cargo.toml` files, the `rust:X.Y` container images in `Makefile` and `tests/*.sh`, and `DEVELOPERS.md`.

### Why Not rustup?

Launchpad builders have no network access, so rustup cannot download a toolchain and cargo cannot download crates during the build. The toolchain has to come from a PPA package, and the crates have to be vendored into the source package.

### Preparing a Source Package Locally

The workflow vendors dependencies itself. To reproduce that step locally, run from the repository root:

```bash
./debian/prepare-source-package.sh
```

This script:
- Copies `control.source` and `rules.source` over `control` and `rules`
- Replaces `vendor/` and `.cargo/` with the output of `cargo vendor --locked`, including the vendored source configuration in `.cargo/config.toml`
- Runs `sanitize-vendor.py` to remove checksum entries that break Launchpad source tarballs

Launchpad then builds with `cargo build --release --frozen`, which uses only the vendored crates and the exact versions in `Cargo.lock`.

## Troubleshooting

### GPG Key Issues
- Ensure your GPG key is uploaded to Ubuntu keyserver: `gpg --keyserver keyserver.ubuntu.com --send-keys YOUR_KEY_ID`
- The key must match your Launchpad account email

### PPA Upload Failures
- Check that the version number is unique (can't upload same version twice)
- Verify the GPG signature matches your Launchpad key
- Ensure the distribution name is valid (jammy, noble, resolute)

### Build Failures
- Check Launchpad build logs at https://launchpad.net/~YOUR_USERNAME/+archive/ubuntu/YOUR_PPA/+packages
- Common issues: missing dependencies, a Rust version that is too old, architecture mismatches
- If a build fails without a log, it may be a builder problem on Launchpad: use "Retry this build" on the build page before changing the package
