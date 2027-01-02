# all-smi

[![Crates.io version](https://img.shields.io/crates/v/all-smi.svg?style=flat-square)](https://crates.io/crates/all-smi)
[![Crates.io downloads](https://img.shields.io/crates/d/all-smi.svg?style=flat-square&label=crates.io%20downloads)](https://crates.io/crates/all-smi)
![GitHub Downloads](https://img.shields.io/github/downloads/lablup/all-smi/total?style=flat-square&label=GitHub%20downloads)
![CI](https://github.com/lablup/all-smi/workflows/CI/badge.svg)
[![dependency status](https://deps.rs/repo/github/lablup/all-smi/status.svg)](https://deps.rs/repo/github/lablup/all-smi)


`all-smi` monitors GPUs, NPUs, CPUs, and memory from one terminal — on your workstation or across a cluster. It also exports Prometheus metrics and machine-readable snapshots for monitoring systems and scripts.

- **Local and cluster views:** live utilization, memory, temperature, and power, with interactive sorting and filtering.
- **Multi-vendor monitoring:** NVIDIA, AMD, Intel, Apple Silicon, and accelerator-specific backends.
- **Remote access:** HTTP exporters or SSH, plus cluster-wide user and topology views.
- **Automation:** Prometheus, JSON/CSV snapshots, recording/replay, and a Rust library API.

![screenshot](screenshots/all-smi-macos.png)

<p align="center">Local-node view (on macOS)</p>

![screenshot](screenshots/all-smi-all-tab.png)

<p align="center">All-node view (remote mode)</p>

![screenshot](screenshots/all-smi-node-tab.png)

<p align="center">Node view (remote mode)</p>

## Supported hardware

| Platform | Hardware / coverage |
|---|---|
| Linux | NVIDIA, AMD Radeon/Instinct, Intel Arc/Iris Xe/Xe, NVIDIA Jetson |
| Linux accelerators | Intel Gaudi, Google Cloud TPU, Tenstorrent Wormhole/Blackhole, Rebellions ATOM/REBEL, Furiosa RNGD, AWS Trainium/Inferentia |
| macOS (Apple Silicon) | GPU, CPU, memory, and thermal metrics; CPU and ANE power where the chip and macOS provide a reading; no sudo required |
| macOS (Intel) | CPU, memory, and chassis metrics; no GPU monitoring |
| Windows | NVIDIA, AMD, and Intel GPU backends, CPU and memory; sensor coverage depends on drivers and permissions |
| Windows on ARM64 | NVIDIA RTX Spark N1X: Blackwell GPU with its NPU shown as a DLA gauge, heterogeneous Cortex-X925 / A725 CPU cores; building from source needs LLVM (clang) |

Not every device exposes every metric. See [hardware requirements](docs/installation.md#platform-specific-requirements) for drivers, permissions, and limitations.

## Installation

### Homebrew (macOS / Linux)

```bash
brew install all-smi
```

### Ubuntu PPA

```bash
sudo add-apt-repository ppa:lablup/backend-ai
sudo apt update
sudo apt install all-smi
```

### Other installation methods

- [Pre-built binaries and Debian packages](docs/installation.md) are available from [GitHub Releases](https://github.com/lablup/all-smi/releases).
- **Cargo:** `cargo install all-smi` — see [build prerequisites](docs/installation.md#option-5-install-from-cargo). Cargo does **not** install the Linux AMD companion library; use a release archive, package, or source build for Linux AMD monitoring.
- [Build from source](DEVELOPERS.md#building-from-source).

On glibc Linux, keep `liball_smi_amd.so` with the downloaded binary for AMD monitoring. The main binary can run without it. No container image is published.

Release archives after v0.31.3 carry a build provenance attestation, which shows that this repository's release workflow produced them. Check a download with the [GitHub CLI](https://cli.github.com/):

```bash
gh attestation verify all-smi-linux-x86_64.tar.gz --repo lablup/all-smi
```

## Quick start

### Monitor this machine

```bash
all-smi
```

With default settings this opens the local TUI. `all-smi local` selects it explicitly. Press `h` for help or `q` to quit. macOS does not require sudo; other platforms may need device permissions for particular readers.

### Monitor remote nodes

Start an exporter on each node:

```bash
all-smi api --port 9090
```

Connect from your workstation:

```bash
all-smi view --hosts http://node1:9090 http://node2:9090
```

Metrics are available at `http://node1:9090/metrics`. The exporter answers everyone who can reach the port. Use `--bind` to choose the address it listens on, and require a bearer token where the network is not trusted; see [Restricting access](API.md#restricting-access). For machines without an exporter, see [SSH monitoring](docs/usage.md#agentless-ssh-mode).

### Export or capture metrics

```bash
# One-shot JSON (with default configuration)
all-smi snapshot

# Capture 30 seconds, then replay in the TUI
all-smi record --output trace.ndjson.zst --duration 30s
all-smi view --replay trace.ndjson.zst
```

See [snapshots and recording](docs/recording-and-scripting.md) for CSV, scripting, configuration caveats, and capture limitations.

### Check your environment

```bash
all-smi doctor
all-smi config path
all-smi --help
```

Configuration is optional. To keep an exporter running across reboots, follow the [service guide](docs/services.md) for your platform and installation method.

## Recent Updates

- **v0.32.0-rc.1 (2027/01/02):** Added optional API authentication, restricted default process exports to processes using accelerators, and stopped serving stale metrics when collection stalled.

- **v0.31.3 (2026/12/27):** Added the Home and End keys to the TUI, stopped the process list from scrolling past the last row while a filter is on, and corrected the metrics reference and man page.
- **v0.31.2 (2026/12/24):** Kept saving energy totals after the WAL file was briefly unavailable, let the API server exit while an `/events` client is connected, and updated all dependencies, including security fixes in `russh`.
- **v0.31.1 (2026/12/24):** Updated `serde_json` for three security advisories and replaced yanked dependencies.
- **v0.31.0 (2026/12/24):** Fixed Apple Silicon CPU power reading 0 W without sudo, stopped reporting Ryzen APU package power as GPU power on Windows, and omitted power values that cannot be read instead of showing 0 W.

## Documentation

| I want to… | Read |
|---|---|
| Install or check hardware requirements | [Installation](docs/installation.md) |
| Use local/remote views, SSH, filters, alerts, or keyboard controls | [Monitoring guide](docs/usage.md) |
| Set persistent options or environment variables | [Configuration reference](docs/configuration.md) |
| Run an exporter at boot and find its logs | [Service guide](docs/services.md) |
| Script exports or record/replay an incident | [Snapshots and recording](docs/recording-and-scripting.md) |
| Diagnose missing metrics or create a support bundle | [Troubleshooting](docs/troubleshooting.md) |
| Integrate Prometheus, JSON, or SSE | [API reference](API.md) |
| Embed all-smi in a Rust program | [Library API](docs/LIB_mode.md) |
| Build, contribute, or run tests | [Developer guide](DEVELOPERS.md) · [Testing](TESTING.md) |
| Understand the internals | [Architecture](docs/ARCHITECTURE.md) |
| Find changes in a release | [Changelog](CHANGELOG.md) |

These documents track `main`. For a released version, browse the documentation at its Git tag and consult the [release history](CHANGELOG.md).

## Contributing

Bug reports, hardware compatibility reports, and pull requests are welcome. Start with the [contribution guidelines](DEVELOPERS.md#contributing-guidelines). For missing devices or metrics, see how to collect a [diagnostic report](docs/troubleshooting.md).

## Acknowledgments

The project's development background and tooling are described in the [development story](docs/AI_DEVELOPMENT_STORY.md).

## License

[Apache License 2.0](LICENSE).
