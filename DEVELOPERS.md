# Developer Documentation

This guide provides comprehensive information for developers and contributors working on all-smi.

## Table of Contents

- [Development Environment Setup](#development-environment-setup)
- [Building from Source](#building-from-source)
- [Development Workflow](#development-workflow)
- [Testing](#testing)
- [Code Style and Standards](#code-style-and-standards)
- [Mock Server Development](#mock-server-development)
- [Docker Development](#docker-development)
- [CI/CD Process](#cicd-process)
- [Platform-Specific Development](#platform-specific-development)
- [Contributing Guidelines](#contributing-guidelines)
- [Debugging Tips](#debugging-tips)

## Development Environment Setup

### Prerequisites

#### Required Tools
- **Rust**: 1.101 or later (the minimum is declared in `Cargo.toml`), installed via [rustup](https://rustup.rs/), which downloads the exact version in `rust-toolchain.toml` on the first `cargo` command. To use another installed version, set `RUSTUP_TOOLCHAIN` (for example `RUSTUP_TOOLCHAIN=1.101.0`)
- **Cargo**: Comes with Rust installation
- **Git**: For version control
- **protoc**: Protocol buffer compiler (only required for Linux builds, which compile the Google TPU gRPC client)

#### Platform-Specific Requirements

**Linux:**
```bash
# Ubuntu/Debian
sudo apt-get install pkg-config libssl-dev protobuf-compiler

# Fedora/RHEL
sudo dnf install pkg-config openssl-devel protobuf-compiler protobuf-devel

# Arch Linux
sudo pacman -S pkg-config openssl protobuf
```

Building the AMD companion library (`cargo build -p all-smi-amd-plugin`, or any `--workspace` build, test, or clippy run) also needs the libdrm development files, because the plugin links `-ldrm` and `-ldrm_amdgpu`:

```bash
sudo apt-get install libdrm-dev   # Ubuntu/Debian
sudo dnf install libdrm-devel     # Fedora/RHEL
sudo pacman -S libdrm             # Arch Linux
```

The main `all-smi` package does not link libdrm, so `cargo build` and `cargo build --bin all-smi` succeed without these packages. See [The AMD companion library](#the-amd-companion-library) for what the plugin adds.

**macOS:**
```bash
# Install Homebrew if not present
/bin/bash -c "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"

# No additional dependencies required for macOS
# Note: protobuf is NOT needed on macOS; only Linux builds compile the Google TPU gRPC client
```

**Windows:**
- Supported natively on x86_64 and ARM64 with the MSVC toolchain (Visual Studio Build Tools with the C++ workload)
- On Windows on ARM64 (`aarch64-pc-windows-msvc`), install LLVM and put `clang` on `PATH` (for example `winget install LLVM.LLVM`, then add `C:\Program Files\LLVM\bin` to `PATH`). The `ring` and `aws-lc-sys` crates need clang on that target; MSVC alone cannot build them

### Setting Up the Repository

```bash
# Clone the repository
git clone https://github.com/lablup/all-smi.git
cd all-smi

# Install Rust (if not already installed)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Verify installation
cargo --version
rustc --version
```

## Building from Source

### Standard Build

```bash
# Debug build (faster compilation, slower runtime)
cargo build

# Release build (optimized for production)
cargo build --release

# Build specific binary
cargo build --release --bin all-smi

# Build with mock server feature
cargo build --release --bin all-smi-mock-server --features="mock"
```

### Optional Build Features

The default build (`default = ["cli", "amd"]`) includes the full CLI, TUI, and API server. On glibc Linux every build also contains the AMD runtime loader, whatever the feature set. Cargo features:

| Feature | Default | Purpose |
|---------|---------|---------|
| `cli` | on | CLI parsing, TUI (`crossterm`), and the `axum` API server. Disable for a lean library-only build. |
| `amd` | on, accepted no-op | Kept for downstream manifest compatibility. Linux AMD support is runtime-loaded from the `all-smi-amd-plugin` companion, so this feature adds no dependency and disabling it removes nothing. |
| `mock` | off | Builds the `all-smi-mock-server` binary that simulates GPU/NPU clusters. |
| `furiosa` | off | Furiosa NPU backend via the `furiosa-smi-rs` crate (Linux targets). |
| `level_zero` | accepted no-op | The Intel oneAPI Level Zero (Sysman) backend it used to gate is now compiled into **every Linux and Windows build**. It dynamically loads `libze_loader.so.1` / `ze_loader.dll` at runtime and degrades silently to the sysfs/WMI baseline when the runtime is absent. Because the flag no longer decides anything, `features:` in a support bundle cannot tell you whether the backend is present; read `level_zero:` in `version.txt` instead. |

##### Why the Level Zero flag no longer decides anything

`build.rs` emits an `all_smi_level_zero` cfg, and every consumer gates on
that rather than on the cargo feature. It is on for every Linux and Windows
target and off for everything else, macOS included.

Four reasons the backend is unconditional:

1. **It adds no dependency.** The loader is `dlopen`ed through
   `libloading`, already an unconditional dependency on both targets, so
   compiling the backend in adds no `NEEDED` entry and no import.
2. **It costs nothing without the hardware.** `reader_factory` builds the
   Intel reader only when an Intel GPU is present, so on any other machine
   the loader is never opened. With a GPU but no runtime, the failed load
   is cached process-wide and the sysfs/WMI baseline stands.
3. **We ship one artifact per target.** An opt-in backend would mean
   publishing an Intel and a non-Intel package for the same platform, and
   an Intel Arc owner would have to build from source to get anything the
   vendor backend adds.
4. **On Windows nothing else can supply the fields.** GPU temperature,
   power, and frequency have no WMI, DXGI, or PDH source. Linux has a
   sysfs baseline, so there the backend is an upgrade rather than the
   difference between data and empty columns.

Cargo cannot express a per-target feature default, which is why this is a
cfg rather than a manifest entry. The feature itself is kept so that
`--features level_zero`, and any downstream manifest listing it, keeps
building:

```bash
# Still accepted, still builds, changes nothing
cargo build --release --features level_zero
```

#### The AMD companion library

Linux AMD support is runtime-loaded. The main `all-smi` package contains AMD PCI/sysfs detection and a `libloading` adapter only; `libamdgpu_top` and its libdrm linkage live in the `all-smi-amd-plugin` workspace package, which builds `liball_smi_amd.so`. The main binary therefore has no libdrm `NEEDED` entry in any feature configuration and starts normally on a host without AMD's userspace DRM libraries, and `--no-default-features` no longer removes AMD detection (it only drops `cli`).

```bash
# Main binary plus the AMD companion (the plugin needs libdrm-dev, see Prerequisites)
cargo build --release -p all-smi
CARGO_PROFILE_RELEASE_PANIC=unwind cargo build --release -p all-smi-amd-plugin
```

The two builds are separate because the companion has to unwind on a panic. The release profile sets `panic = "abort"`, which disables the `catch_unwind` guards that keep a panic in the AMD driver library from ending the process, and Cargo has no per-package panic setting. A release build of the companion without `CARGO_PROFILE_RELEASE_PANIC=unwind` therefore stops with an error, and so does `cargo build --release --workspace`.

Cargo places `target/release/liball_smi_amd.so` beside `target/release/all-smi`, which is one of the loader's search locations, so a local build finds its companion without further steps. The full search order, the `ALL_SMI_AMD_PLUGIN` override, and the loader's safety checks are documented in [docs/LIB_mode.md](docs/LIB_mode.md#cargo-features).

Verify the split with `objdump -p target/release/all-smi | grep NEEDED`, which should list neither `libdrm.so.2` nor `libdrm_amdgpu.so.1`, and `objdump -p target/release/liball_smi_amd.so | grep NEEDED`, which should. CI enforces both in the `build-check` job.

The musl release artifacts (`all-smi-linux-x86_64-musl`, `all-smi-linux-aarch64-musl`) omit the loader and have never included Linux AMD support. `all-smi doctor --only amd` reports which case applies: `amd.build.target_env` distinguishes a musl build from a glibc build with the loader, and `amd.libamdgpu_top.abi` reports whether a companion was found and loaded, naming the missing file, native dependency, or ABI mismatch when it was not. Windows AMD support goes through ADL/WMI and does not use the companion.

### Platform-Specific Builds

#### Linux with musl (for static linking)
```bash
# Install musl target
rustup target add x86_64-unknown-linux-musl

# Build static binary
cargo build --release --target x86_64-unknown-linux-musl
```

#### Cross-compilation for ARM64
```bash
# Install ARM64 target
rustup target add aarch64-unknown-linux-gnu

# Build for ARM64
cargo build --release --target aarch64-unknown-linux-gnu
```

### Build Troubleshooting

If you encounter build errors:

1. **OpenSSL Issues (musl/aarch64)**: The project automatically uses vendored OpenSSL for these targets
2. **Protobuf Errors**: Ensure protoc is installed and in PATH (Linux only, required for the Google TPU gRPC client)
3. **Dependency Resolution**: Run `cargo clean` and rebuild

## Development Workflow

### Quick Start Commands

The project includes a Makefile for common development tasks:

```bash
# Run local monitoring
make local

# Run remote view mode
make remote

# Start API server
make api

# Run mock server
make mock

# Run tests
make test

# Build release version
make release

# Clean build artifacts
make clean
```

### Development Cycle

1. **Make Changes**: Edit source files in `src/`
2. **Check Format**: `cargo fmt`
3. **Run Linting**: `cargo clippy`
4. **Run Tests**: `cargo test`
5. **Build & Test**: `cargo run -- local` (or other commands)
6. **Commit Changes**: Follow conventional commit format

### Running During Development

```bash
# Run in local mode
cargo run --bin all-smi -- local

# Run in API mode
cargo run --bin all-smi -- api --port 9090

# Run in view mode with mock servers
SUPPRESS_LOCALHOST_WARNING=1 cargo run --bin all-smi -- view --hostfile ./hosts.csv

# Run mock server
cargo run --features mock --bin all-smi-mock-server -- --port-range 10001-10010
```

## Testing

### Running Tests

```bash
# Run all tests that need no special hardware
cargo test

# Run tests with output
cargo test -- --nocapture

# Run specific test
cargo test test_name

# Run tests in single thread (useful for debugging)
cargo test -- --test-threads=1
```

### Test Categories

- **Unit Tests**: Testing individual functions and modules
- **Integration Tests**: Testing component interactions
- **Mock Server Tests**: Testing with simulated GPU environments

For comprehensive testing documentation, see [TESTING.md](TESTING.md).

### Benchmarking Local-Mode Collection Cost

`scripts/bench-local-interval.sh` measures how much CPU `all-smi local` uses at different collection intervals. Use it when changing the collection cadence, the sampling strategy, or anything a device reader does on every poll.

```bash
cargo build --release --bin all-smi
scripts/bench-local-interval.sh                    # default: 60s window, intervals 1/2/3
scripts/bench-local-interval.sh -d 120 -i "2 5"    # longer window, custom intervals
scripts/bench-local-interval.sh -c 5-9,15-19 -r 3  # pin to one core cluster, average 3 windows
scripts/bench-local-interval.sh -b ~/bin/all-smi   # measure a binary built elsewhere
scripts/bench-local-interval.sh -h                 # full usage and flag list
```

It requires `tmux` (macOS and Linux only) so the TUI runs detached at a fixed 200x50 size; terminal size affects render cost, so fixing it is what makes results from different machines comparable. CPU is computed from the process CPU-time delta rather than `ps -o %cpu`, because that column is a decaying recent average on macOS and a lifetime average on Linux. Results are percent of one core.

On a Linux host with an AMD GPU, also build the companion (`CARGO_PROFILE_RELEASE_PANIC=unwind cargo build --release -p all-smi-amd-plugin`) so `liball_smi_amd.so` sits beside the binary being measured. Without it the AMD reader is empty and the run under-measures collection cost. The companion build needs the libdrm development files listed under [Platform-Specific Requirements](#platform-specific-requirements); the main binary does not.

The script prints an environment block (all-smi version, OS, CPU model and core topology, affinity, GPU, process count, terminal size, window length) above the numbers. Include it whenever you report results: collection cost depends heavily on which device readers are active, so numbers without that context cannot be compared.

#### Comparing Results Across Machines

"Percent of one core" is not a single quantity on a heterogeneous CPU. ARM big.LITTLE parts, Intel P/E hybrids, and Apple Silicon all mix core types, and identical work costs a different amount of CPU time on each type. On an NVIDIA GB10 (Cortex-X925 at 3.9 GHz plus Cortex-A725 at 2.8 GHz), pinning the same run to one cluster or the other moves the result by about 1.5x, which is larger than the interval effect the script is usually being used to measure. Unpinned runs land somewhere between the two depending on where the scheduler put the threads, which is also why they vary more between repeats.

So the durable number is the **ratio between two intervals measured on one host**, not the absolute percentage. Compare absolute percentages across machines only when both reports state their core placement. The `topology` and `affinity` lines in the environment block carry that context automatically.

On a heterogeneous host, prefer `-c` to pin one cluster and say which one you pinned; it also cuts run-to-run variance substantially. Use `-r` to average several windows when the effect you are chasing is close to the spread between repeats. Two limits on `-c`: it is Linux only, since macOS offers no way to select a specific CPU set (only E-core confinement is reachable at all, via `taskpolicy -b`, which also changes scheduling priority); and it should be run on bare metal, because inside a container without a cpuset `all-smi` sizes its own CPU view from `sched_getaffinity`, so pinning would shrink the set of cores it parses and renders rather than only relocating the same work. Background and measurements are in issue #290.

Coverage is currently thin outside Apple Silicon. See issue #288 if you have Linux or Windows hardware and can contribute measurements.

## Code Style and Standards

### Formatting

The project uses rustfmt for consistent code formatting:

```bash
# Format all code
cargo fmt

# Check formatting without changes
cargo fmt --check
```

### Linting

Clippy is used for catching common mistakes and improving code quality:

```bash
# Run clippy with warnings as errors
cargo clippy --all-targets -- -D warnings

# Run clippy with all features
cargo clippy --all-targets --all-features -- -D warnings
```

### Code Style Guidelines

1. **Error Handling**: Use `Result<T, E>` and `anyhow` for error propagation
2. **Async Code**: Use `tokio` for async runtime, follow async best practices
3. **Documentation**: Document public APIs and complex logic
4. **Testing**: Write unit tests for new functionality
5. **Performance**: Profile before optimizing, avoid premature optimization

### Configured Lints

The project enforces these Clippy lints (see `Cargo.toml`):
- `uninlined_format_args`: Warn on format string inefficiencies
- `needless_return`: Avoid unnecessary return statements
- `redundant_closure`: Simplify closure usage
- `manual_range_contains`: Use idiomatic range checks
- `module_inception`: Avoid module naming confusion
- `bool_comparison`: Use idiomatic boolean checks

### Finding Dead Code

The `all-smi` binary (`src/main.rs`) is a thin entry point over the `all_smi` library: it declares only its own `config_cmd` module and reaches everything else through `use all_smi::...`, the same way `src/bin/all-smi-mock-server.rs` does. Every module is compiled once, its unit tests run once (in the library test target), and an item used only by the binary no longer needs an `allow(dead_code)` to silence the library build. Modules that only the binary drives (`view`, `record`, `common::cache_migration`) live in the library behind `#[cfg(feature = "cli")]` and `#[doc(hidden)]`.

The cost is a lost signal: rustc treats every `pub` item reachable from the crate root as used, so deleting the last caller of a `pub` function produces no warning. `cargo clippy` still reports dead `pub(crate)` and private items, so prefer the narrowest visibility that compiles. Before each minor release, run this check by hand:

```bash
# Unused dependencies (needs a nightly toolchain and `cargo install cargo-udeps`)
cargo +nightly udeps --all-targets

# Review the public API surface against the previous release
# (needs `cargo install cargo-public-api` and an installed nightly toolchain)
cargo public-api diff latest
```

For a module you suspect has unused items, temporarily narrow its `pub` items (or the `pub mod` declaration) to `pub(crate)` and run `cargo check --all-targets`. A `dead_code` warning from the library target means no non-test code in the library uses the item; a privacy error means `src/main.rs` or an integration test under `tests/` does, and the item has to stay `pub`. Check the library test target's warnings too, since an item only unit tests call belongs behind `cfg(test)`. Do not add a new `allow(dead_code)` to make such a warning go away: scope it to the targets that need it (`cfg_attr(not(target_os = "linux"), allow(dead_code))`) or move the item behind `cfg(test)` when only tests use it.

## Configuration Architecture

Issue #192 introduced TOML config file support. The runtime configuration flows through three layers:

1. **Compiled defaults** — constants in `src/common/config.rs` and the `Default` impls on each `Settings` sub-struct in `src/common/config_file.rs`.
2. **TOML file + env overrides** — merged by `config_file::load(path)` into a `Settings` struct. Env vars follow `ALL_SMI_<SECTION>_<KEY>` canonical naming; legacy aliases (`ALL_SMI_ENERGY_PRICE`, `ALL_SMI_ALERT_TEMP`, etc.) remain supported for backward compatibility.
3. **CLI overrides** — applied in `src/main.rs` after the runtime starts. Every existing CLI field is now `Option<T>`; `None` means "fall through to `Settings`". This preserves the pre-existing flag surface while letting config operators omit them.

Key files:

| File | Purpose |
|------|---------|
| `src/common/config_file.rs` | Schema + loader. Produces `Settings` from file + env. |
| `src/common/config_file_tests.rs` | Unit tests (in a sibling file so the implementation stays under the 500-line soft cap). |
| `src/common/paths.rs` | Platform-aware config directory resolution and `~` expansion. |
| `src/common/secure_write.rs` | Shared `O_NOFOLLOW` + `0o600` writer, reused by `config init`, snapshot, and record. |
| `src/config_cmd/` | Runtime glue for the `config init/print/validate` subcommands. |
| `tests/config_file_integration_test.rs` | Full precedence / backward-compat integration tests. |

When adding a new subcommand option that should be config-file-driven:

1. Add the field to the appropriate section in `src/common/config_file.rs` (both the `*Section` deserializer and the merged `*Settings` runtime struct).
2. Add the default in `impl Default for Settings`.
3. Plumb the env-var override in `apply_env` (canonical name `ALL_SMI_<SECTION>_<KEY>`).
4. Update `src/config_cmd/render.rs` to include the field in `print` output.
5. Update `src/config_cmd/example.rs` (the commented example written by `config init`).
6. In `src/main.rs` apply the fallback: `args.field.or(settings.section.field)`.

## Mock Server Development

The mock server simulates GPU environments for testing:

### Running Mock Server

```bash
# Basic usage
cargo run --features mock --bin all-smi-mock-server

# With specific options
cargo run --features mock --bin all-smi-mock-server -- \
  --port-range 10001-10010 \
  --gpu-name "NVIDIA H200 141GB HBM3" \
  -o hosts.csv
```

### Mock Server Options

- `--port-range`: Port range for multiple nodes, such as `10001-10010`
- `--platform`: `nvidia` (default), `apple`, `jetson`, `intel`, `amd`, `amdgpu`, `tenstorrent`, `rebellions`, `furiosa`, `gaudi`, or `neuron`
- `--gpu-name`: Device name to simulate
- `--failure-nodes`: Number of nodes that randomly fail and recover (default: 0)
- `--start-index`: First index for node names, such as `51` for `node-0051` (default: 1)
- `-o, --o`: Output hosts file for view mode (default: `hosts.csv`)

### Testing with Mock Server

```bash
# Start mock servers
./target/release/all-smi-mock-server --port-range 10001-10128 -o hosts.csv &

# Monitor mock servers
SUPPRESS_LOCALHOST_WARNING=1 ./target/release/all-smi view --hostfile hosts.csv --interval 1
```

## Docker Development

### Development Container

```bash
# Run interactive development container
make docker-dev

# Inside container:
cargo build --release
cargo test
./target/release/all-smi local
```

### Testing in Docker

```bash
# Test API mode in container
make docker-test-container-api

# Test view mode in container
make docker-test-container-view
```

> **Note:** These targets run all-smi inside a stock `rust:1.101` container with the source bind-mounted, to exercise its container-awareness code paths. The project does not build or publish a container image of its own. See [Installation](README.md#installation) for the supported ways to install all-smi.

### Docker Development Tips

1. **Cache Management**: The Makefile creates `.cargo-cache` for faster rebuilds
2. **Resource Limits**: Containers are limited to 2-4GB RAM and 1.5-2.5 CPUs
3. **Volume Mounts**: Source code is mounted for live development
4. **Base Image**: Uses `rust:1.101`; `rustup` in the container then installs the version in `rust-toolchain.toml` for builds of the mounted source

## CI/CD Process

### Continuous Integration

The project uses GitHub Actions for CI:

CI (`ci.yml`) runs on every pull request to `main` and on pushes to `main` and `develop`:

1. **Test Suite** (Linux): unit and integration tests, the mock server tests, Level Zero loader checks, `cargo fmt --check`, and `cargo clippy --all-targets`
2. **Build Check** (Linux): release build, the AMD companion plugin, and the library-only configuration
3. **macOS Unit Tests**: clippy, plus the unit tests of the macOS-only modules the Linux suite cannot compile. The runner is a VM without IOReport or a reachable SMC, so tests that need real hardware detect that and skip
4. **Windows ARM64**: clippy, library tests, and a release build
5. **Packaging Sync Check**: the duplicated files under `debian/` and `packaging/` match
6. **systemd and launchd Service Smoke Tests**: install, start, and stop the service
7. **Workflow Hardening**: `scripts/check-workflow-hardening.py` checks the structure of every workflow, and `scripts/tests/` runs the shell bodies of the release steps that validate tags and downloads. Run both locally after editing a workflow: install `scripts/requirements-ci.txt`, then run the script and `python3 -m pytest scripts/tests/test_workflow_*.py scripts/tests/test_resolve_release_tag.py`

`windows-selfhosted.yml` runs fmt, clippy, library tests, and a service smoke test on a Windows x86_64 machine. `docs.yml` checks documentation links.

`supply-chain.yml` runs `cargo deny check advisories sources` weekly and on every change to the dependencies. An advisory that cannot be fixed by an upgrade goes into the `ignore` list in `deny.toml`, with a `reason` that says why the affected code is not reached and which upstream change removes the entry.

CI and release builds use the exact Rust version in `rust-toolchain.toml`. The PPA build uses the minimum version declared in `Cargo.toml`.

#### Updating the Rust toolchain

Dependabot proposes new stable versions, or do it by hand:

1. Set `channel` in `rust-toolchain.toml` to the new exact version, never below `rust-version` in `Cargo.toml`
2. Run `cargo fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test`, and fix new lints in the same pull request
3. Leave `rust-version` and the PPA toolchain alone; they are the minimum supported version and are raised separately (see the [PPA guide](debian/README_PPA.md))

### Release Process

Releases are automated via GitHub Actions:

1. Publish a GitHub pre-release with a `vX.Y.Z` tag. Pushing a tag alone does not start a build
2. `release.yml` builds, signs, and uploads the binaries in separate jobs, attests their provenance, then promotes the pre-release to a full release
3. After it succeeds, `debian_build.yml` attaches the Debian packages to the release and `update_homebrew_formula.yml` updates the Homebrew tap
4. Run the "Upload to Launchpad PPA" workflow by hand; see the [PPA guide](debian/README_PPA.md)

To test a change to the release pipeline, dispatch `release.yml` from the branch with an empty `release_tag`. Everything is built and signed, and nothing is published. The Debian and Homebrew workflows still start afterwards; the first finds no tag and stops, the second finds the formula already current.

To rebuild an existing release, dispatch it with that release's tag. Signing and publishing wait for every build leg, so if one runner is unavailable, cancel the run and dispatch the tag with `targets` set to the families that can be built (for example `linux,macos`), then dispatch the rest later. The release is promoted once every archive is present. A run that uses a `release.yml` from v0.31.3 or earlier, such as a re-run of an old release, records no tag for `debian_build.yml`, which then fails; dispatch that workflow with the tag instead.

### Platform Builds

Release binaries are built for:
- Linux x86_64 and aarch64 (glibc and musl)
- macOS aarch64 (Apple Silicon)
- Windows x86_64 and aarch64

Intel Macs are supported at runtime but have no release binary; install with Cargo or build from source.

## Platform-Specific Development

### NVIDIA GPU Support

- Uses `nvml-wrapper` for direct NVML access
- Falls back to `nvidia-smi` parsing when NVML unavailable
- Located in `src/device/readers/nvidia.rs`

### Apple Silicon Support

- Uses the native IOReport and SMC APIs for hardware metrics (no sudo, no external process)
- Located in `src/device/readers/apple_silicon_native.rs`

### AMD GPU Support

- Linux: `src/device/readers/amd.rs` loads the `all-smi-amd-plugin` companion at runtime
- Windows: ADL with a WMI fallback, in `src/device/readers/amd_windows.rs` and `src/device/readers/amd_adl.rs`

### Intel GPU Support

- Linux sysfs reader in `src/device/readers/intel_gpu_linux.rs`, Windows reader in `src/device/readers/intel_gpu_windows.rs`
- Level Zero backend for both in `src/device/readers/intel_gpu_level_zero.rs`

### NPU Support

**Intel Gaudi NPUs (Linux only):**
- Uses `hl-smi` command running as a background process, restarted with a back-off when it exits, hangs, or is missing
- Supports Gaudi 1, Gaudi 2, and Gaudi 3 generations
- Supports PCIe, OAM, UBB, and HLS form factors
- Located in `src/device/hlsmi/` (manager, parser, config, store, process, stream)
- Reader implementation in `src/device/readers/gaudi.rs`
- Automatic device name mapping (e.g., HL-325L → Intel Gaudi 3 PCIe LP)
- Follows the same singleton manager pattern as the macOS native metrics manager

**Tenstorrent NPUs (Linux only):**
- Uses `luwen` library for telemetry
- Supports Wormhole and Blackhole. Grayskull is detected and skipped, because luwen no longer supports it
- Located in `src/device/readers/tenstorrent.rs`

**Rebellions NPUs:**
- Uses the `rbln-stat` command, with `rbln-smi` as the fallback
- Supports ATOM, ATOM+, ATOM Max, and REBEL100
- Located in `src/device/readers/rebellions.rs`

**Furiosa NPUs:**
- Uses the `furiosa-smi` command, or the `furiosa-smi-rs` crate when built with the `furiosa` feature
- Supports RNGD architecture
- Located in `src/device/readers/furiosa.rs`

**Google TPUs (Linux only):**
- Uses sysfs, the libtpu gRPC metrics server, and the `tpu-info` command
- Located in `src/device/readers/google_tpu.rs` and `src/device/readers/tpu_grpc.rs`

**AWS Neuron (Linux only):**
- Uses `neuron-ls`, the Neuron driver's sysfs tree, and `neuron-monitor` for utilization
- Located in `src/device/readers/neuron.rs`

### NVIDIA Jetson Support

- Special handling for Tegra-based systems
- DLA (Deep Learning Accelerator) monitoring
- Located in `src/device/readers/nvidia_jetson.rs`

## Contributing Guidelines

### Before Contributing

1. **Check Issues**: Look for existing issues or create a new one
2. **Discussion**: For major changes, discuss first in an issue
3. **Fork & Branch**: Work in a feature branch

### Making Changes

1. **Follow Style**: Use `cargo fmt` and `cargo clippy`
2. **Write Tests**: Add tests for new functionality
3. **Update Docs**: Keep documentation current
4. **Test Thoroughly**: Run full test suite

### Optional mock telemetry

Set these environment variables to `1` when running the mock server to exercise views without the corresponding hardware:

| Variable | Adds |
|---|---|
| `ALL_SMI_MOCK_PROCESSES` | Synthetic users/processes for the cluster Users tab |
| `ALL_SMI_MOCK_TOPOLOGY` | DGX-like NVIDIA topology for the Topology tab |
| `ALL_SMI_MOCK_VGPU` | NVIDIA vGPU host and instance data |
| `ALL_SMI_MOCK_MIG` | NVIDIA MIG data |
| `ALL_SMI_MOCK_HARDWARE_DETAILS` | Extended NVIDIA NUMA, GSP, NvLink, GPM, and thermal details |

### Documentation ownership

Keep `README.md` as the product entry point: overview, screenshots, hardware summary, installation, quick start, and documentation links. Aim for roughly 150–220 lines; do not add a detailed section for each new feature. Preserve the local and remote screenshots.

- Put operational instructions in the linked installation, usage, configuration, service, recording, or troubleshooting guide under `docs/`.
- Keep HTTP endpoints and metric definitions in `API.md`, Rust library examples in `docs/LIB_mode.md`, and build/test instructions here or in `TESTING.md`.
- Keep release history in `CHANGELOG.md`, not the README. Record current behavior in guides and implementation rationale in `docs/ARCHITECTURE.md` or source comments.
- Maintain a single authoritative description of defaults and limitations. Link to it instead of copying tables; use `<command> --help` for exhaustive CLI flags and `examples/` for longer executable examples.
- Verify commands, defaults, and permissions against current code. Distinguish source-verified behavior from hardware-tested behavior; do not imply all backends provide all metrics.
- When moving sections, update relative links and repository references. Install the checker dependencies with `python3 -m pip install -r scripts/requirements-docs.txt`, then run `python3 scripts/check-doc-links.py` and `python3 -m pytest scripts/tests/test_doc_links.py` before submitting. The checker validates local links, images, and heading anchors in the user guides; it does not fetch external URLs.

### Submitting Pull Requests

1. **Clear Title**: Use conventional commit format
   - `feat:` New feature
   - `fix:` Bug fix
   - `refactor:` Code restructuring
   - `docs:` Documentation changes
   - `test:` Test additions/changes

2. **Description**: Explain what and why
3. **Link Issues**: Reference related issues
4. **Pass CI**: Ensure all checks pass

### Code Review Process

- PRs require at least one review
- Address feedback constructively
- Keep PRs focused and manageable
- Squash commits before merge when appropriate

## Debugging Tips

### Common Issues and Solutions

#### CPU or ANE power missing on Apple Silicon
```bash
# Shows which source CPU power comes from, how old the energy counters are,
# and what each source reads (about 25 s, up to four busy threads, no sudo)
cargo test --lib ioreport_cpu_source_diagnostics -- --ignored --nocapture
```

#### NVIDIA GPU Detection
```bash
# Check NVIDIA driver
nvidia-smi

# Check how all-smi sees the driver and NVML
all-smi doctor --only nvidia
```

#### Connection Issues in Remote Mode
```bash
# Test API endpoint
curl http://localhost:9090/metrics

# Check system limits (macOS)
sysctl kern.ipc.somaxconn

# Suppress localhost warning
export SUPPRESS_LOCALHOST_WARNING=1
```

### Debug Logging

API mode and the Windows service log through `tracing` and honor `RUST_LOG`. The default is `all_smi=info,tower_http=warn`; `tower_http=debug` adds two lines per request:

```bash
RUST_LOG=debug cargo run --bin all-smi -- api --port 9090

# One module only
RUST_LOG=all_smi::network=trace cargo run --bin all-smi -- api --port 9090
```

### Performance Profiling

```bash
# Release build with debug symbols (the release profile strips them)
CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_DEBUG=true cargo build --release

# Profile with instruments (macOS)
xcrun xctrace record --template 'Time Profiler' --launch -- target/release/all-smi

# Profile with perf (Linux)
perf record -g target/release/all-smi
perf report
```

### Memory Leak Detection

```bash
# Using valgrind (Linux)
valgrind --leak-check=full target/release/all-smi

# Using leaks (macOS)
leaks --atExit -- target/release/all-smi
```

## Additional Resources

- [README.md](README.md) - User documentation and feature overview
- [TESTING.md](TESTING.md) - Comprehensive testing guide
- [API.md](API.md) - Prometheus metrics API documentation
- [Rust Book](https://doc.rust-lang.org/book/) - Rust language documentation
- [Tokio Docs](https://tokio.rs/) - Async runtime documentation

## Getting Help

- **Issues**: [GitHub Issues](https://github.com/lablup/all-smi/issues)
- **Discussions**: Use GitHub Discussions for questions
- **Documentation**: Check docs/ directory for additional guides

## License

This project is licensed under the Apache License 2.0. See [LICENSE](LICENSE) for details.
