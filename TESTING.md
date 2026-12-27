# Testing Guide for all-smi

## Running Tests

### Basic Tests
```bash
cargo test
```

No test in the default run needs sudo, on any platform. Tests marked `#[ignore]` are skipped; they are hardware diagnostics, benchmarks, and stress tests that you run by hand.

`cargo test` at the workspace root covers the `all-smi` package only. Add `--workspace` to include the AMD companion plugin, which needs the libdrm development files on Linux.

### Library-Only Configuration
```bash
cargo test --no-default-features --lib --tests
```

CI runs this configuration too, because library consumers can build without the `cli` feature.

### Ignored Tests
Run an ignored test by name, with its output visible:

```bash
# Which source Apple Silicon CPU power comes from
cargo test --lib ioreport_cpu_source_diagnostics -- --ignored --nocapture

# Benchmark of the per-tick stages
cargo test --release --test perf_tick_stages -- --ignored --nocapture
```

Do not run every ignored test at once with `--include-ignored`: the benchmarks need a release build to mean anything, and the two `ensure_sudo_permissions` tests on macOS can prompt for a password.

### Test Categories

#### Unit Tests
```bash
cargo test --lib
```

#### Integration Tests
```bash
cargo test --test '*'
```

#### Specific Module Tests
```bash
# Test specific module
cargo test device::
cargo test ui::
cargo test utils::
```

### Continuous Integration
See [CI/CD Process](DEVELOPERS.md#cicd-process) for what runs on each platform.

### Writing Tests

- Tests must pass on a machine without the hardware they cover. Detect missing hardware and return early, or test the parser against a fixture under `tests/fixtures/`.
- Mark tests that need real hardware, a long run, or a release build with `#[ignore = "reason"]`, and say in the reason how to run them.
- `skip_in_ci!()` and `skip_without_sudo!()` in `src/utils/test_helpers.rs` return early from a test in CI or without sudo.

### Shell Script Tests

The `tests/` directory contains shell scripts that test all-smi in containers, mainly CPU and memory limit detection. They need Docker and build all-smi inside a `rust` container.

### Quick Start
```bash
# Show all available test targets
cd tests && make help

# Run the CPU frequency tests (the `all` target covers only these)
make all

# Run specific test
make container-cpu-frequency
```

For detailed information about shell script tests, see: [test scripts](tests/)

### Key Test Categories
- **Container Tests**: Test all-smi behavior inside Docker containers with resource limits
- **CPU Frequency Detection**: Validate frequency detection in various environments (x86, ARM, containers)
- **Memory Limit Detection**: Test cgroups v1/v2 memory limit detection

Targets marked `TODO` in `make help` are placeholders.

### Homebrew Formula Workflow Tests

`.github/workflows/update_homebrew_formula.yml` pushes to `lablup/homebrew-tap`, a production Homebrew tap, so it cannot be exercised by running it. `tests/homebrew-formula-workflow/` runs its step bodies instead, read out of the committed YAML by step name so the thing under test is the file that ships.

```bash
# All case groups
./tests/homebrew-formula-workflow/run-workflow-steps.sh

# One group: formula | download | token
./tests/homebrew-formula-workflow/run-workflow-steps.sh formula

# Point it at a deliberately broken copy, to check a case would really fail
ALL_SMI_WORKFLOW=/tmp/mutant.yml ./tests/homebrew-formula-workflow/run-workflow-steps.sh token
```

Requires macOS, matching the workflow's `runs-on: macos-latest`: the step bodies call `gsed`, `brew style` and BSD `awk`. Also needs `python3` with PyYAML.

- **formula**: the four release-asset / formula-stanza states, a malformed tap with duplicate stanzas, the url/sha256 pairing guard, and a stanza left behind at an older release.
- **download**: artifacts landing outside the tap clone, and the release asset list being read from the paginated assets collection. `gh` and `curl` are stubbed, so the group is offline and cannot be turned red by the state of a real release.
- **token**: the push step run for real against a local authenticating Git smart-HTTP server, asserting the tap credential reaches the wire and appears in no file, no execution trace, and no credential store.

Nothing here pushes to the tap or contacts GitHub.

## Troubleshooting

#### Tests hanging
Run the tests one at a time with their output visible:
```bash
cargo test -- --test-threads=1 --nocapture
```
The last test name printed is the one that hangs.
