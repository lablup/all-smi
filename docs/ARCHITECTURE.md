# All-SMI Architecture Documentation

## Executive Summary

All-SMI is a unified GPU/NPU monitoring tool that provides both terminal UI (TUI) and Prometheus metrics interface for monitoring local and remote accelerator resources. Built with a modular, event-driven architecture on async Rust patterns, it supports multiple platforms (NVIDIA GPU, AMD GPU, Apple Silicon, Jetson, Intel Arc/Iris Xe client GPU, Intel Gaudi, Google TPU, Tenstorrent, Rebellions, Furiosa, AWS Neuron) and enables distributed monitoring across multiple nodes.

## Table of Contents

1. [Overall Architecture](#overall-architecture)
2. [Core Design Principles](#core-design-principles)
3. [Module Organization](#module-organization)
4. [Data Flow Architecture](#data-flow-architecture)
5. [Core Abstractions and Traits](#core-abstractions-and-traits)
6. [Platform-Specific Implementations](#platform-specific-implementations)
7. [Networking and Remote Monitoring](#networking-and-remote-monitoring)
8. [Terminal UI Implementation](#terminal-ui-implementation)
9. [Performance and Concurrency](#performance-and-concurrency)
10. [Error Handling and Recovery](#error-handling-and-recovery)
11. [Security Architecture](#security-architecture)
12. [Configuration Management](#configuration-management)
13. [Build System and Features](#build-system-and-features)
14. [Strategy Pattern Implementation](#strategy-pattern-for-data-collection)
15. [Testing Strategy](#testing-strategy)
16. [Operational implementation notes](#operational-implementation-notes)

## Overall Architecture

### System Modes

All-SMI has three long-running modes:

1. **Local Mode**: Terminal UI monitoring local hardware directly
2. **API Mode**: Headless server exposing Prometheus metrics endpoints
3. **View Mode**: Distributed monitoring client aggregating remote instances over HTTP or SSH, or replaying a recording

The `snapshot`, `record`, and `doctor` commands reuse the same readers for one-shot output, recording, and diagnosis; `config` and `service` manage the configuration file and the background service.

### Key Design Patterns

The architecture extensively leverages proven design patterns:

- **Strategy Pattern**: Platform-specific device readers with unified interfaces
- **Factory Pattern**: Runtime device reader selection based on hardware detection
- **Producer-Consumer**: Async data collection tasks feed shared state consumed by UI/API
- **Command Pattern**: Structured TUI event handling and processing
- **Builder Pattern**: Configuration and client construction
- **Trait Object Pattern**: Dynamic dispatch for cross-platform hardware abstractions

## Core Design Principles

### 1. Platform Abstraction
- **Trait-based design**: All platform-specific implementations adhere to common traits
- **Runtime detection**: Automatic platform detection selects appropriate readers
- **Extensibility**: New platforms can be added by implementing the reader traits
- **Zero-cost abstractions**: Compile-time optimizations eliminate runtime overhead

### 2. Asynchronous Architecture
- **Tokio runtime**: Full-featured async runtime for complex operations
- **Task separation**: Data collection and UI rendering run independently
- **Non-blocking I/O**: All operations use async/await patterns
- **Shared state**: `Arc<Mutex<AppState>>` enables thread-safe communication

### 3. Modular Design
- **Clean boundaries**: Well-defined module interfaces and responsibilities
- **Dependency injection**: Components receive dependencies through constructors
- **Plugin architecture**: Easy extension through trait implementations
- **Single responsibility**: Each module handles one aspect of functionality

## Module Organization

### Directory Structure

```
src/
├── device/           # Hardware abstraction layer
│   ├── readers/      # Platform-specific GPU/NPU and chassis readers
│   ├── common/       # Shared device utilities
│   ├── hlsmi/        # Intel Gaudi hl-smi process manager
│   ├── macos_native/ # IOReport, SMC, and thermal bindings
│   └── windows_temp/ # Windows CPU temperature sources
├── metrics/          # Energy accounting and GPU reading helpers
├── view/             # TUI orchestration and lifecycle
│   └── data_collection/  # Local, remote, SSH, and replay collectors
├── ui/               # Rendering and widget system
├── api/              # Web server, HTTP handlers, and metric exporters
├── network/          # HTTP and SSH clients, metrics parser
├── parsing/          # Command output processing
├── snapshot/         # One-shot snapshot collection and output
├── record/           # Recording and replay files
├── doctor/           # Self-diagnosis checks
├── service_cmd/      # systemd, launchd, and Windows service management
├── config_cmd/       # `config` subcommands
├── storage/          # Disk information modeling
├── mock/             # Mock server
├── traits/           # Mock generator interface for the mock server
├── utils/            # System utilities and helpers
└── common/           # Shared application concerns
```

### Module Responsibilities

- **Device Layer**: Hardware abstraction through traits (`GpuReader`, `CpuReader`, `MemoryReader`)
- **Metrics Layer**: Energy accounting, its write-ahead log, and aggregations over GPU fields that can be absent
- **View Layer**: Application lifecycle management and async task coordination
- **UI Layer**: Terminal rendering with differential updates
- **Network Layer**: Robust HTTP client with retry logic and security validations
- **Parsing Layer**: Efficient text processing with macro-based DSL
- **Storage Layer**: Disk usage monitoring and reporting. `src/storage/disk_cache.rs` backs every storage path (view collector, API loop, `LocalStorageReader`): it enumerates the mount table on a background thread at most every 30 s and refreshes only capacities on each tick. The collection loops wait at most 2 s for the first list so a hung mount cannot stall their first tick; `LocalStorageReader` builds its first list on the calling thread and returns it complete, as it always has. On macOS the per-tick available space is the last enumeration's exact value moved by the `statfs` free-space change since then, because sysinfo's per-disk refresh returns cached values there and a fresh purgeable-aware read costs 6 to 15 ms per volume. The per-tick capacity refresh itself runs on one worker thread per cache (`src/storage/disk_cache/capacity.rs`) and a tick waits at most 50 ms for it, reporting the previous values when a volume stops answering, without starting a second refresh while one is running; on Linux each volume records its mount point's device at list time and keeps its previous values when that device changes, so a volume unmounted between list refreshes does not report its parent filesystem
- **Utils Layer**: Cross-cutting concerns and helper functions

## Data Flow Architecture

### Local Mode Flow
```
DataCollector (background) → Device Readers → Shared AppState → UI Loop (foreground)
```

### Remote Mode Flow
```
NetworkClient → Remote /metrics endpoints → MetricsParser → Shared AppState → UI Loop
```

### API Mode Flow
```
DataCollector → Device Readers → API State → HTTP Handlers → Prometheus Export
```

One collection task (`src/api/collection_loop.rs`) is the only producer. Each tick reads the six sections (GPU, CPU, memory, chassis, process, storage) concurrently through `snapshot::collect_once_gated`, each in its own `spawn_blocking` task with a timeout, so no reader runs on an async worker. A call that hangs delays one tick by the timeout and then costs its section and one thread; a reader that is merely slower than the timeout delays a tick each time it is called again. Ticks come from `tokio::time::interval`, so their spacing does not include the collection time. The async half of the tick integrates energy, renders the Prometheus exposition once into `AppState::metrics_body`, and publishes the frame on the `FrameBus`. `CollectionHealth` (`src/api/collection_health.rs`) records every completed tick. `/metrics` and `/-/ready` ask it for a verdict per request, because a stored body cannot know that nothing replaced it: when the last tick is too old, `/metrics` serves the exporter's status families without device series. A supervisor waits for the loop task and, if it ever ends, shuts the server down through a latch separate from the one for requested stops, so that the process exits with status 1 and the service manager restarts it. Otherwise the HTTP handlers do no per-request work on that data: `/metrics` clones the stored body, and `/events` and `/snapshot` share one JSON body per frame and `?include=` filter (`FrameBus::body_for`), which is serialized on the blocking pool, at most four bodies at a time so that requests cannot crowd out the readers there, lent to each response without a copy, and dropped when the next frame is published. The exposition is written through one `MetricBuilder` that groups samples by metric family, so each family has one `# HELP`, one `# TYPE`, and contiguous samples regardless of how many devices or exporters feed it.

`/snapshot` serves the published frame. When that frame is missing or older than two intervals it waits up to one interval for the next publish, and only then collects for itself through a collector built once per process (`src/api/snapshot_fallback.rs`). The loop and the fallback hold the same `ProcessPolicy` (`src/device/process_list/policy.rs`: enabled, scope, command), so both return the same process rows, and none when `processes` is off. With scope `all` on Linux the loop reads the whole process table on every fifth tick, or after 15 seconds, and samples the known processes in between (`src/device/process_list/table.rs`), so a new process without an accelerator can appear up to four ticks, or about 15 seconds, later. The loop, that fallback, and `all-smi record` each pass a long-lived `SectionGate` to `snapshot::collect_once_gated`: a reader that hangs keeps one blocking thread, and later collections report the section as `busy` instead of starting another call into it.

### Unix Domain Socket Support

API mode supports Unix Domain Sockets (UDS) as an alternative to TCP for local IPC scenarios:

#### Benefits
- **No port management**: Avoid port conflicts with other services
- **Better security**: File permission-based access control (0600)
- **Lower overhead**: Bypasses TCP/IP stack for local communication
- **Simplified discovery**: Fixed socket path instead of dynamic ports

#### Implementation Details
- **Listener options**: TCP only, UDS only, or both simultaneously
- **Default path** (`src/api/unix_socket.rs`): `$RUNTIME_DIRECTORY`, `/var/run` as root, `$XDG_RUNTIME_DIR`, or a private `all-smi-<uid>` directory in the temporary directory. Never directly in a directory that others can write to
- **Socket lifecycle**:
  - On startup, a socket that refuses connections is removed. A live socket or any other file stays, and the bind fails
  - On shutdown, the file is removed before the socket closes, if it is still the one that was created
- **Security**: The umask gives the socket mode `0600` at bind. The collectors start after the bind, because the umask belongs to the whole process
- **Platform availability**: Unix only (Linux, macOS)

#### Architecture
```
Client (curl/Python) → Unix Socket → Axum Server → Same handlers as TCP
```

### Listeners and Request Admission

- `src/api/listen.rs` binds TCP and the Unix socket independently and serves both. If neither can be bound, the fatal shutdown latch makes the process exit with status 1. Its accept loop replaces `axum::serve`, which offers no timeouts and no connection limit. A permit is taken before each accept, so clients over the limit wait in the kernel's listen queue. With two listeners the limit is split into two pools, so that TCP clients cannot lock out the Unix socket.
- `src/api/stall_timeout.rs` wraps each connection and fails a write that the client has not taken any of for 30 seconds.
- `src/api/server.rs` refuses to serve a non-loopback address without a token when a config file was found but could not be read (`Settings::unreadable_file`).
- `src/api/admission.rs` checks the `Host` allowlist and the bearer token for `/metrics`, `/snapshot`, and `/events`. The router for the Unix socket is built with `Admission::open()`, and `/-/ready` is outside the checked routes. The CORS layer is outermost, so that preflight requests need no token.
- Each `/events` stream holds a permit from a semaphore in `FrameBus` until it is dropped.

### State Management

The architecture uses `Arc<Mutex<AppState>>` for thread-safe state sharing:
- **Producers**: Background tasks collecting hardware metrics
- **Consumers**: UI renderer or HTTP handlers reading state
- **Synchronization**: Mutex ensures data consistency
- **Performance**: Minimal lock contention through quick updates

## Core Abstractions and Traits

### Primary Trait Definitions

The device readers in `src/device/traits.rs` are the core abstraction. Each platform backend implements them, and local collection in both the TUI and the API server goes through them.

```rust
// Device-specific readers
pub trait GpuReader: Send + Sync {
    fn get_gpu_info(&self) -> Vec<GpuInfo>;
    fn get_process_info(&self) -> Vec<ProcessInfo>;
}

pub trait CpuReader: Send + Sync {
    fn get_cpu_info(&self) -> Vec<CpuInfo>;
}

pub trait MemoryReader: Send + Sync {
    fn get_memory_info(&self) -> Vec<MemoryInfo>;
}

pub trait ChassisReader: Send + Sync {
    fn get_chassis_info(&self) -> Option<ChassisInfo>;
}
```

Local and remote collection share the `DataCollectionStrategy` trait in `src/view/data_collection/strategy.rs`, described under [Strategy Pattern for Data Collection](#strategy-pattern-for-data-collection).

### Trait Design Principles

- **Send + Sync Bounds**: Ensure thread safety for async environments
- **Strategy Composition**: Traits can be combined for complex behaviors

## Platform-Specific Implementations

### GPU Reader Implementations

#### Apple Silicon (`src/device/readers/apple_silicon_native.rs`)
- Uses the native IOReport API (`src/device/macos_native/ioreport.rs`) for energy counters and CPU/GPU residency. The subscription holds only the channels something reads (24 of 383 on an M5 Max, `src/device/macos_native/ioreport/channel_filter.rs`); the one `IOReportCreateSamples` call per sample is still the floor of its cost, because the providers work per sample rather than per channel, so the manager (`src/device/macos_native/manager.rs`, "Collection cadence") samples at most every 1.75 s whatever the poll interval and repeats the previous window in between: at `--interval 1` every second tick samples and each frequency and residency value is a 2 s mean shown twice, while power keeps its publication-timed readings
- Power per rail comes from exact-named `Energy Model` channels (`src/device/macos_native/energy.rs`), each timed by its own driver publication timestamp rather than the poll window, because the mJ counters are published in batches while something privileged samples them: about 2.1 s apart on an M5 Max, twice per ~2.1 s at uneven intervals on an M1 Ultra, whose rails are the per-die `DIE_<n>_CPU Energy`, `ANE0_<n>`, and `DRAM0_<n>` channels (inventories under `tests/fixtures/ioreport/`)
- The mJ counters (CPU, ANE, DRAM) are published only while a client with the private entitlement `com.apple.private.pmgr.nrg.reporting` samples them, which all-smi neither is nor starts. Without one they stand still with an old timestamp, and the rail has no reading rather than 0 W. CPU power then comes from the `PMP*` / `Energy` histograms (`src/device/macos_native/pmp.rs`, opened by `src/device/macos_native/ioreport/pmp_source.rs`): each channel counts the ticks a CPU cluster spent in each of 32 power buckets, and the estimate is the tick-weighted mean of the bucket midpoints. That subscription is opened only when the CPU counters are found quiet, because it adds 10 to 18 ms per sample; chips without the histograms report no CPU power. ANE and DRAM have no second source, while `GPU Energy` comes from another driver and is always published
- Absence is carried as `None` from the tracker to the exporters: averages skip it, `CpuInfo::power_consumption` is `None`, series are omitted, the package total needs both CPU and GPU (a missing ANE leaves CPU + GPU), and the energy totals do not count CPU or chassis time without a reading (`src/metrics/energy.rs`). The collectors fill an absent chassis total with GPU power only on platforms whose chassis reader does not measure the package (`metrics::gpu_readings::fill_chassis_power`)
- Reads temperature and system power from the SMC (`src/device/macos_native/smc.rs`) over one connection kept between collections (`SmcSampler`): key info is looked up once per key, keys the SMC lacks included, temperatures are read 2.5 s after the previous read or full read (at `--interval 1` on ticks 0, 3, 5, 8, 10, ..., two reads per 5 s, over the full sensor set), system power and fans every 5 s, both repeated in between, and a connection that fails is reopened on the next collection and read in full
- No sudo and no external `powermetrics` process
- Provides unified memory metrics

#### NVIDIA (`src/device/readers/nvidia.rs`)
- Primary: NVML library for direct GPU access
- Fallback: `nvidia-smi` command parsing
- Shared NVML handle (`nvml_handle.rs`): one `Arc<Nvml>` serves every reader and the doctor check for the life of the process, and `libnvidia-ml` is pinned with an extra never-closed `dlopen`, because each NVML init followed by a library unload leaks an `eventfd` (#488). After a failed init the handle is not retried until a back-off expires (30 s, doubling to 5 min, reset on success), so a host where NVML cannot start goes straight to `nvidia-smi` instead of re-running init on every poll (#489). A handle whose `device_count()` fails is replaced once immediately, and a freshly initialised handle that is already dead counts as a failed init and enters the same back-off. A failed library pin (driver installed after start) is retried at the next init attempt. On Windows the pin loads `nvml.dll` only from System32 or, failing that, by absolute path from `%ProgramFiles%\NVIDIA Corporation\NVSMI`, and because Windows resolves a later bare-name load to an already loaded module, that trusted copy is the one `nvml-wrapper` uses; when neither exists, init fails without a bare-name load, which could pick up a DLL from the application directory, the current directory, or `PATH`. Init runs outside the slot's state lock behind a separate init gate: a reader that finds another thread initialising gets an "in progress" error at once (not cached, no back-off, NVML status untouched) and uses `nvidia-smi` for that poll, while `doctor` calls a probe that waits for the gate and ignores the back-off, so it never reports a cached failure as current.
- Supports multi-GPU configurations
- Includes CUDA process tracking
- SoC handling (`nvidia_soc.rs`): GB10 and RTX Spark N1X GPUs are reported with unified memory and no PCIe stub metrics; the N1X NPU (NVML `DLA-*` handle) is folded into its GPU row as `dla_utilization` plus `dla_*` detail keys instead of getting a device row; its engine clock comes from D3DKMT node performance data (`nvidia_dla_clock.rs`) because NVML reports none
- WDDM per-process memory (`nvidia_wddm.rs`): when NVML reports `UsedGpuMemory::Unavailable`, rows are filled from `windows_gpu_perf` PDH samples, pairing NVML devices with DXGI adapters by PCI ids

#### NVIDIA Jetson (`src/device/readers/nvidia_jetson.rs`)
- Specialized for Tegra platforms
- DLA (Deep Learning Accelerator) support
- Integrated memory architecture handling

#### AMD Linux runtime plugin (`src/device/readers/amd.rs`, `crates/all-smi-amd-plugin/`)
- The main crate contains hardware detection and a `libloading` adapter only; it never links `libamdgpu_top`, `libdrm.so.2`, or `libdrm_amdgpu.so.1`
- The companion `liball_smi_amd.so` retains the existing `libamdgpu_top` reader and exposes an opaque reader handle plus JSON buffers through the versioned `AmdPluginApiV1` C function table
- The host validates the ABI version, function-table size, and wire-format identifier before creating a reader; mismatches fail closed and appear in `amd.libamdgpu_top.abi`
- Search order is an explicit absolute `ALL_SMI_AMD_PLUGIN` override, the executable directory, executable-relative `../lib/all-smi`, `/usr/local/lib/all-smi`, and `/usr/lib/all-smi`; no current-directory or bare-name lookup is allowed, and `utils::path_trust` rejects a candidate unless every path component belongs to root or the running user and has no write access for others or for a group other than gid 0 (for the two executable-relative locations, the owners of the executable and the groups that can replace it are accepted as well)
- Release builds of the companion use `panic = "unwind"` (`CARGO_PROFILE_RELEASE_PANIC=unwind`) although the host binary aborts on panic, so a panic in `libamdgpu_top` costs one card one reading, and one that escapes the per-card guard is caught at the C boundary; the crate does not compile in release mode with `panic = "abort"`
- Missing plugins, missing native dependencies, and sampling/serialization failures degrade to an absent AMD reader without affecting startup or other backends
- Release tarballs keep the companion beside the binary, Homebrew installs it to the formula's `lib/all-smi`, and Debian/PPA packages install it to `/usr/lib/all-smi`

#### Intel Arc / Iris Xe client GPU (Linux: `src/device/readers/intel_gpu_linux.rs`, Windows: `src/device/readers/intel_gpu_windows.rs`)
- Linux: sysfs discovery under `/sys/class/drm/card*`, vendor `0x8086`, driver `i915` or `xe`
- Windows: WMI `Win32_VideoController` query filtered to Intel graphics adapter names
- PCI device-ID to marketing-name table in `src/device/readers/intel_gpu_names.rs` covering Arc A/B-series, Iris Xe, Xe-LPG (Core Ultra / Meteor Lake), and Xe2 (Lunar Lake)
- Architecture classification (Alchemist, Battlemage, XeLpg, XeLpgPlus, IrisXe, OlderIntegrated) with SYCL/oneAPI capability flag
- Discrete VRAM tracking via i915 `mem_info_vram_total` or xe `tile0/vram0/total_bytes`; integrated GPUs report zero
- Engine-busy utilization via `src/device/readers/intel_gpu_engine.rs`: walks sysfs per-engine `busy`/`busy_ns` monotonic counters exposed by both i915 (flat and nested layouts) and xe (single-GT and multi-GT layouts), delta-computes per-engine percentages each refresh, and surfaces `max(render, compute)` as `GpuInfo.utilization`. The first refresh per card is a seeding call returning `0.0`; real values appear from the second refresh. When the kernel exposes no engine counters, `detail["Utilization"]` carries an explanatory note and `utilization` stays `0.0`. The PMU `perf_event_open(2)` fallback used by `intel_gpu_top` on older kernels is deferred to future work. On Xe, when the engine counters are unavailable, `src/device/readers/intel_gpu_gtidle.rs` falls back to GT active residency derived from `idle_residency_ms` deltas, taking the max over GTs. A zero delta counts as full activity only from a counter already seen advancing; a counter that never advanced is treated as frozen and excluded, and when every counter is frozen the utilization stays `0.0` with a "not advancing" note in `detail["Utilization"]` rather than a false 100%.
- Per-process GPU memory accounting via `src/device/readers/intel_gpu_fdinfo.rs`: walks `/proc/<pid>/fd/` to find file descriptors opened against an Intel DRM minor (`cardN` or `renderD<M>`), parses the matching `/proc/<pid>/fdinfo/<fd>` block for `drm-resident-{local0,system}` (i915) or `drm-resident-{vram0,gtt}` (xe), and dedupes shared fds by `drm-client-id` so processes that `dup(2)` a DRM fd are not double-counted. Every process is looked at once per 5 seconds; in between only those already found to hold a DRM fd are, so a process that is new to the GPU appears up to 5 seconds late. Permission errors degrade silently per-process. Per-process engine-time utilization (delta-tracked counters keyed on `drm-client-id`) is deferred to a follow-up.
- Level Zero Sysman backend via `src/device/readers/intel_gpu_level_zero.rs`, gated on the `all_smi_level_zero` cfg that `build.rs` emits for every Linux and Windows target. It adds no dependency and opens nothing on a machine with no Intel GPU, so it is unconditional rather than opt-in; the `level_zero` cargo feature survives as an accepted no-op. It dynamically loads `libze_loader.so.1` / `libze_loader.so` on Linux or `ze_loader.dll` on Windows via `libloading`, prefers `zesInit` when present, never mutates `ZES_ENABLE_SYSMAN` from lazy reader initialization, and enumerates Intel devices by PCI BDF. Sysman is the preferred Intel vendor source per metric family when values are fresh and sane: temperature, fresh energy-counter power deltas, dedicated/local memory state, fresh engine-activity deltas, and frequency can override the sysfs/WMI baseline. Seeded delta families (`power`, `engine util`) are tracked as seeded and do not overwrite fallbacks until a second sample produces a valid delta. Linux fan keeps hwmon priority and falls back to Sysman; Windows uses Sysman fan data when available. Missing loaders, missing optional symbols, unsupported domains, permission errors, and bad return codes degrade that metric family only. A card that Sysman does not list, or that returned nothing for 5 refreshes (a driver reload or a display-driver reset), makes the devices be enumerated again at most once per 60 seconds, and every card then binds to the new handles. A loader library that is missing is looked for again after 60 seconds, doubling to an hour. A failed `zeInit` is not repeated on Linux, because the loader keeps the first result until the process ends. `detail["Source: <field>"]` records mixed-source results, while `detail["Metrics Source"]` remains a coarse summary.

#### Intel Gaudi (`src/device/readers/gaudi.rs`, `src/device/hlsmi/`)
- Uses `hl-smi` command running as a background process
- Supports Gaudi 1, Gaudi 2, and Gaudi 3 generations
- Form factor support: PCIe, OAM, UBB, HLS
- Automatic device name mapping (e.g., HL-325L → Intel Gaudi 3 PCIe LP)
- Background process manager (`src/device/hlsmi/manager.rs`)
- CSV output parser (`src/device/hlsmi/parser.rs`)
- Row reader that groups the output into one snapshot per interval, with caps on line length and row count (`src/device/hlsmi/stream.rs`)
- Latest-snapshot store that reports data older than 15 seconds or three intervals, whichever is longer, as missing (`src/device/hlsmi/store.rs`)
- Supervisor thread that starts and replaces `hl-smi` (`src/device/hlsmi/process.rs`). A child that exits early, reports nothing, or cannot be started backs off from 5 seconds to 5 minutes, and fresh data resets that. A child that reports nothing for 5 minutes or 40 intervals (the collection interval, limited to 1 to 60 seconds), whichever is longer, is killed and replaced. The limit is that long because `hl-smi` may buffer what it writes to a pipe
- Background process manager pattern (an external CLI sampled on an interval, parsed into a store)

#### Google TPU (`src/device/readers/google_tpu.rs`, `src/device/readers/tpu_grpc.rs`)
- Multi-channel discovery: Sysfs, VFIO, and Environment Variables (for TPU VMs)
- Dual-mode metrics collection:
  - **Native gRPC**: Direct connection to libtpu metrics server (localhost:8431) when workload is running
  - **CLI Fallback**: Background polling of `tpu-info` utility when gRPC is unavailable. Each run has 10 seconds and replaces the previous values as a whole, and values older than 90 seconds are dropped. Utilization is unavailable, not 0, while neither source answers
- Supports HLO metrics: Queue size and detailed execution timing (percentiles)
- Integrated with standard NPU/GPU metrics for unified Prometheus export
- Memory and duty cycle monitoring across TPU generations (v2-v7/Ironwood)

#### Failing vendor CLIs
- `furiosa-smi` (per subcommand), `rbln-stat`, and `neuron-ls` run through `RetryGate::run_cli` (`src/device/readers/common_cache.rs`): a failed run blocks the command for 5 seconds after it ended, doubling to 5 minutes, and a success clears that. A tool that works but lists nothing counts as a success
- Diagnostics that recur on every collection go through `warn_throttled` (`src/device/common/log_throttle.rs`): each call site prints at most once per 5 minutes, followed by the number of messages left out

### CPU Reader Implementations

#### Linux
- `/proc` filesystem parsing
- `lscpu` integration for topology
- Per-core utilization tracking
- CPU tier detection runs once per reader construction, never per tick, from three sysfs sources in precedence order: Intel hybrid PMU cpumasks (`bus/event_source/devices/cpu_core/cpus` for P, `cpu_atom/cpus` for E), arm64 `MIDR_EL1` part numbers under `devices/system/cpu/cpuN/regs/identification/`, and the firmware `cpu_capacity` table grouped by distinct value. Container cpusets restrict which CPUs participate. Unreadable or ambiguous sources leave the affected cores untiered, and a single confirmed tier produces no tier list. A quota-only container sees every host tier but emits only the cores its quota allows, so the reader recounts the tiers from the cores it actually carries and drops empty ones.

#### macOS
- `system_profiler` for hardware info
- `sysctl` for runtime metrics
- S/P/E-core detection for Apple Silicon from `hw.perflevelN.name`

#### Windows (`src/device/cpu_windows.rs`, `src/device/windows_temp/`)
- WMI for processor information (MaxClockSpeed, cache sizes, socket count)
- One dedicated WMI worker thread (`src/device/windows_wmi_worker.rs`) owns the COM-initialised connections, keyed by namespace; readers submit closures with a 5 s timeout. Static probes (`Win32_Processor`, `Win32_VideoController`) are cached via `CachedProbe`, and the temperature chain applies per-source backoff after repeated failures (`src/device/windows_temp_chain.rs`)
- Temperature monitoring via fallback chain:
  1. **MSAcpi_ThermalZoneTemperature**: Standard ACPI thermal zones (root\WMI namespace)
  2. **AMD Ryzen Master SDK**: FFI integration with `AMDRyzenMasterMonitoringDLL.dll`
  3. **Intel WMI**: Intel-specific thermal zones (root\Intel namespace)
  4. **LibreHardwareMonitor**: Third-party WMI (root\LibreHardwareMonitor namespace)
- Graceful fallback: Returns `None` silently when all sources unavailable
- Availability caching: OnceCell/RwLock pattern to avoid repeated failed queries
- No error spam: WBEM_E_NOT_FOUND (0x8004100C) handled silently
- Windows on ARM tier detection reads the per-processor registry `Identifier` (`HKLM\HARDWARE\DESCRIPTION\System\CentralProcessor\N`) once at reader construction. The MIDR part number maps to `P` (Cortex-X), `M` (Cortex-A7xx), or `E` (Cortex-A5xx); a part with fewer than two tiers reports none, and Windows x86 stays homogeneous.

### Conditional Compilation

Readers are compiled per target in `src/device/readers/mod.rs`. The Google TPU, Tenstorrent, and AWS Neuron readers and the AMD plugin loader are Linux-only, the native Apple readers are macOS-only, and the ADL, WMI, and PDH code is Windows-only. Parsers that do no I/O are also compiled under `cfg(test)` on every platform, so the Linux test runner covers them:

```rust
#[cfg(any(target_os = "windows", test))]
pub mod cpu_windows_arm;
```

## Networking and Remote Monitoring

### Connection Management

#### Connection Pool Configuration
- **Pool Size**: 1 idle connection per host, because each refresh makes one request per host
- **Keep-Alive**: TCP keepalive for persistent connections
- **Timeouts**: 1-second connect timeout and 3-second request timeout per attempt, inside a 4-second budget for the whole scrape tick, so one attempt always ends before the tick deadline
- **Concurrency**: Limited to 128 simultaneous connections; each tick spawns one task per configured host, so concurrency follows hostfile reloads
- **Open files** (`utils/fd_limit.rs`): `view` with `--hosts`, `--hostfile`, or `--ssh` and `record --source remote` first raise the soft `RLIMIT_NOFILE` toward the hard limit, up to 65,536 (10,240 on macOS). The HTTP client never contacts more hosts at once than descriptors are free, with 64 kept in reserve. If an idle connection per host does not fit, it keeps none. With a watched hostfile that is decided for 1000 hosts, because the list can grow. A warning is printed before the TUI starts when the hosts known then do not fit. SSH mode, which holds one connection per target, exits with an error instead

#### Resilience Features

1. **Retry Logic**
   - Fast failures (connection refused, HTTP 5xx) retry up to 3 attempts with 50ms and 100ms pauses; a timeout is not retried
   - Hosts still pending at the tick deadline are reported `timeout` (not left at their previous status) and count as failures, except hosts that got no connection slot, or got one with less than the connect timeout left: they are reported as queued, do not back off, and the next tick starts with the first of them

2. **Per-host Backoff** (`network/host_backoff.rs`)
   - After the second consecutive failure a host is skipped for `min(2 s * 2^(failures - 2), 60 s)` and reported `backing-off`; one success clears it
   - The state lives in `NetworkClient`, so `record --source=remote` backs off the same way; hosts removed from the configuration drop their entry
   - A tick with a dead host in backoff ends when the live hosts answer instead of waiting out the budget

3. **Off-loop Parsing**
   - Each host task parses its own body (bodies over 64 KiB on the blocking pool), so the collector loop only merges results
   - Lines are split by `parsing::prometheus::split_prometheus_line` and labels borrow from the body (`network/prometheus_labels.rs`), so a typical line allocates nothing; label strings up to 32 KiB are accepted and dropped over-long lines are reported once per scrape through `tracing`

4. **Hostfile Reload** (`view/data_collection/hostfile.rs`)
   - The view re-checks the hostfile each tick with one async `metadata` call and re-reads it only when its modification time or length changed; a read failure keeps the previous host list and logs through `tracing`
   - Tabs, statuses, and the Users coverage count follow the reloaded host list; `--hosts` and hostfile hosts are merged and de-duplicated by `host:port`

5. **Connection Staggering**
   - The hosts' first requests in a tick are spread over 500 ms
   - Prevents overwhelming system listen queues
   - Respects `kern.ipc.somaxconn` limits

6. **Adaptive Behavior**
   - Update intervals: 3-6 seconds based on the number of hosts
   - Graceful degradation on failures

### Security Measures

1. **SSRF Prevention**
   - Only `http` and `https` endpoints are accepted
   - Localhost and private addresses are allowed, with a warning before the first scrape unless `SUPPRESS_LOCALHOST_WARNING` is set
   - The path is always `/metrics`; query and fragment are dropped
   - Redirects are not followed, so a monitored host cannot make the viewer send requests elsewhere

2. **Authentication**
   - Bearer token support via `ALL_SMI_AUTH_TOKEN`
   - With a token set, a non-loopback `http://` host is not contacted and reports `insecure-auth`, unless `ALL_SMI_ALLOW_INSECURE_AUTH` is set. The default is one constant in `network/client.rs`
   - A proxy that would read the token on its way to a loopback host is reported at startup. The check uses the same proxy matcher as the HTTP client

3. **Untrusted Endpoints**
   - Connection status, the rows on host tabs (devices, storage, vGPU, MIG, chassis, topology), and energy totals are keyed by the configured endpoint, never by the name or GPU UUID a host reports. Recorded rows without an endpoint fall back to the hostname
   - Utilization is clamped to 0-100% and power to 100 kW as they are parsed, also for SSH rows, and process CPU to 100% for each of 1024 cores. DLA, CPU tier, and PE readings out of range are dropped, and so is a line whose value is too large for a 64-bit float

## Terminal UI Implementation

### Rendering Architecture

#### Direct Terminal Manipulation
- Uses `crossterm` for low-level control
- No heavyweight TUI framework dependencies
- Custom widget system for flexibility

#### Rendering Strategy

1. **Differential Rendering**
   - Only updates changed screen areas
   - Reduces flicker and CPU usage
   - Maintains responsive interface

2. **Double Buffering**
   - Complete UI built in memory
   - Atomic terminal update
   - Eliminates visual artifacts

3. **Layout System**
   - Dynamic space allocation
   - Responsive to terminal resize
   - Content-aware sizing

### UI Components

#### Dashboard View
- Cluster-wide statistics
- Sparkline history graphs
- Real-time metric updates
- Color-coded health indicators

#### Process View
- Scrollable process table
- Sort by resource usage
- Highlighted GPU processes
- Memory usage breakdown

#### Storage View
- Disk usage visualization
- Mount point organization
- Filesystem type display
- Available space warnings

### Performance Optimizations

- **Adaptive Frame Rates**: Based on terminal size and node count
- **Content Calculations**: Account for UI chrome to prevent scrolling
- **Braille Characters**: Compact data visualization in limited space
- **Lazy Rendering**: Only visible content is processed

## Performance and Concurrency

### Async Architecture

#### Task Organization
- **Data Collection Tasks**: Run in background with tokio::spawn
- **UI Task**: Handles terminal events and rendering
- **Network Tasks**: Concurrent remote fetching
- **State Updates**: Quick mutex locks for minimal contention

#### Caching Strategies

1. **Hardware Info Caching**
   - Static system information cached
   - Refresh only on significant changes
   - Reduces system call overhead

2. **Connection Pooling**
   - HTTP connections reused

3. **Template Responses**
   - Mock server uses pre-allocated templates
   - 16KB response buffers
   - Minimal allocation during requests

### Concurrency Controls

1. **Semaphore Limiting**
   ```rust
   let semaphore = Arc::new(Semaphore::new(AppConfig::MAX_CONCURRENT_CONNECTIONS)); // 128
   ```
   - Prevents resource exhaustion
   - Fair scheduling of requests
   - Backpressure handling

2. **Adaptive Intervals**
   ```rust
   fn adaptive_interval(remote_nodes: usize) -> u64 {
       match remote_nodes {
           0 => if apple_silicon { 1 } else { 2 }, // local monitoring
           1..=10 => 3,
           11..=50 => 4,
           51..=100 => 5,
           _ => 6,
       }
   }
   ```

## Error Handling and Recovery

### Error Type Hierarchy

- `anyhow::Error` for general errors in the binary
- `thiserror` for typed errors, such as `CollectionError`

### Recovery Strategies

1. **Graceful Degradation**
   - Failed metrics don't crash app
   - Missing data shows as "N/A"
   - Partial results displayed

2. **Retry Mechanisms**
   - Network operations retry automatically
   - Per-host exponential backoff after repeated failures
   - Maximum retry limits

3. **Fallback Paths**
   - NVIDIA: NVML → nvidia-smi
   - Intel GPU: Level Zero → sysfs or WMI
   - SSH: `all-smi snapshot` → `nvidia-smi` / `rocm-smi`

### Resource Cleanup

The TUI restores the terminal on exit and from a panic hook (`src/view/terminal_manager.rs`). Background processes such as `hl-smi` run in their own process group and are stopped with their manager.

## Security Architecture

### Privilege Management

1. **Minimal Privileges**
   - No sudo on macOS: IOReport and SMC are readable by an unprivileged process
   - No root required on Linux with proper groups

2. **Process Isolation**
   - Child processes in separate groups
   - Clean termination on shutdown
   - No orphaned processes

### Input Validation

1. **Metric Parsing**
   - Bounds checking on all values
   - Response bodies are truncated at 10 MiB and label strings over 32 KiB are dropped
   - The interactive filter limits the compiled size of user-supplied regular expressions

2. **URL Validation**
   - Scheme restrictions (http/https only)
   - Port range validation
   - Path traversal prevention

3. **Command Safety**
   - No shell interpretation
   - Argument validation
   - Timeout protection

### Container Awareness

- Detects containerized environments. A cgroup v2 path below the root counts only when a CPU, memory, or cpuset limit applies to it, because every systemd service and login session has such a path. Marker files (`/.dockerenv`, `/run/.containerenv`, `/run/systemd/container`) and the cgroup names of the container runtimes count without a limit
- Adjusts behavior appropriately
- Respects resource limits
- Handles namespace isolation

## Configuration Management

### Static Configuration

```rust
pub const MAX_CONCURRENT_CONNECTIONS: usize = 128;
pub const CONNECTION_TIMEOUT_SECS: u64 = 3;     // per request attempt
pub const CONNECT_TIMEOUT_MS: u64 = 1000;       // per TCP connect
pub const REMOTE_SCRAPE_BUDGET_MS: u64 = 4000;  // per scrape tick
pub const HISTORY_MAX_ENTRIES: usize = 1024;
```

### Dynamic Configuration

1. **Config file and environment variables**
   - An optional TOML file and `ALL_SMI_<SECTION>_<KEY>` variables; see the [configuration reference](configuration.md)

2. **Runtime Adjustments**
   - User-configurable update intervals
   - Display option toggles
   - Sort order preferences

3. **Platform Detection**
   - Automatic hardware detection
   - OS-specific optimizations
   - Driver availability checks

## Build System and Features

### Feature Flags

```toml
[features]
default = ["cli", "amd"]
# CLI parsing, TUI, and the axum API server
cli = ["dep:clap", "dep:crossterm", "dep:axum", "dep:reqwest", "dep:russh", ...]
# Accepted no-op; glibc Linux always contains the runtime loader
amd = []
# Enables the mock server binary
mock = ["cli", "dep:rand", "dep:hyper", "dep:hyper-util"]
# Furiosa NPU backend
furiosa = ["furiosa-smi-rs"]
# Accepted no-op. The Intel Level Zero (Sysman) backend it used to gate
# is compiled into every Linux and Windows build through the
# `all_smi_level_zero` cfg that build.rs emits.
level_zero = []
```

`amd` remains in the default feature list only for downstream manifest compatibility and has no effect. Every glibc Linux build contains AMD PCI/sysfs detection and the runtime loader, while `libamdgpu_top` and libdrm live exclusively in the `all-smi-amd-plugin` workspace package. A `default-features = false` consumer therefore regains AMD monitoring whenever the matching companion is deployed, without inheriting native `NEEDED` entries. Musl omits the loader, and Windows AMD support remains independent through `amd_adl`/WMI.

### Binary Targets

1. **Main Application**
   ```toml
   [[bin]]
   name = "all-smi"
   path = "src/main.rs"
   ```

2. **Mock Server**
   ```toml
   [[bin]]
   name = "all-smi-mock-server"
   required-features = ["mock"]
   ```

Both binaries link the `all_smi` library instead of compiling their own copy of the module tree. `src/main.rs` declares only the `config_cmd` module and imports everything else with `use all_smi::...`; the modules only it drives (`view`, `record`, `common::cache_migration`) are compiled into the library behind the `cli` feature and hidden from the rendered docs with `#[doc(hidden)]`. `src/bin/all-smi-mock-server.rs` keeps its `mock` module local the same way.

### Platform Dependencies

```toml
[dependencies]
nvml-wrapper = "0.13.0"

[target.'cfg(target_os = "macos")'.dependencies]
core-foundation = "0.10"
```

### Build Optimizations

- **Release Profile**
  ```toml
  [profile.release]
  lto = true
  codegen-units = 1
  opt-level = "z"
  strip = true
  panic = "abort"
  ```

- **Static Linking**
  - Self-contained binaries
  - Cross-compilation support

## Strategy Pattern for Data Collection

### Implementation Details (PR #53)

The Strategy pattern refactoring introduced a clean separation between data collection strategies:

#### Problem Statement
Previously, data collection logic for local and remote sources was tightly coupled within the `DataCollector`, making it difficult to:
- Test individual collection strategies
- Add new data sources
- Handle different collection configurations
- Maintain separation of concerns

### Solution: Strategy Pattern Implementation

#### Core Components

##### 1. DataCollectionStrategy Trait
```rust
#[async_trait]
pub trait DataCollectionStrategy: Send + Sync {
    async fn collect(&self, config: &CollectionConfig) -> CollectionResult;
    async fn update_state(
        &self,
        app_state: Arc<Mutex<AppState>>,
        data: CollectionData,
        config: &CollectionConfig
    );
}
```

The trait defines a unified interface for all data collection strategies, enabling:
- Polymorphic behavior through dynamic dispatch
- Consistent error handling via `CollectionResult`
- Flexible state updates

##### 2. Concrete Strategy Implementations

###### LocalCollector
- Collects metrics directly from the host system
- Manages platform-specific readers (GPU, CPU, Memory)
- Handles reader initialization with timeout protection
- Implements lazy initialization pattern
- Features:
  - Direct hardware access via platform APIs
  - Process information collection (on macOS, per-tick CPU percent, memory, state and run time come from a native `proc_pidinfo` sampler in `src/device/process_list/sampler_macos.rs`, and sysinfo refreshes processes only on every fifth tick, where it discovers new processes and supplies their static metadata; priority and nice come from `proc_pidinfo` and `getpriority` in-process; nothing is spawned per PID)
  - Storage metrics gathering through the shared disk cache
  - System information aggregation

###### RemoteCollector
- Fetches metrics from remote All-SMI instances via HTTP
- Parses Prometheus format metrics
- Implements connection pooling and limits concurrent connections
- Features:
  - Concurrent connection management (semaphore-based)
  - Line parsing without regular expressions or per-line allocation
  - Connection staggering for high-scale deployments
  - Deduplication of storage information

###### SSH and replay collectors
- `ssh_strategy.rs` runs `all-smi snapshot` or a vendor tool on each host over SSH. A tick publishes the latest sample of every host after at most 4 seconds. A slower host task is not aborted, and its result appears on a later tick
- `ssh_host.rs` holds the state shared with the host tasks (session, latest sample, back-off), and `ssh_collect.rs` is the task that connects, probes, and collects
- `replay_collector.rs` feeds recorded frames into the same state update path. The replayer (`src/record/replay.rs`) keeps at most 1024 decoded frames and 256 MiB of them; stepping back past those reads the file again

##### 3. DataAggregator
- Centralized aggregation logic
- Maintains utilization history
- Calculates moving averages
- Updates trend indicators
- Responsibilities:
  - CPU utilization history tracking
  - GPU metrics aggregation
  - Memory usage trends
  - Cross-node statistics

##### 4. CollectionConfig
```rust
pub struct CollectionConfig {
    pub interval: u64,
    pub first_iteration: bool,
    pub hosts: Vec<String>,
}
```

Centralized configuration management:
- Adaptive interval calculation based on node count
- First iteration special handling
- Host list management for remote monitoring

##### 5. CollectionError
```rust
pub enum CollectionError {
    IoError(#[from] std::io::Error),
    Other(String),
}
```

Unified error handling across all strategies with automatic conversion from `std::io::Error`.

### Benefits of the Strategy Pattern

1. **Separation of Concerns**: Each strategy encapsulates its specific collection logic
2. **Open/Closed Principle**: New collection strategies can be added without modifying existing code
3. **Testability**: Each strategy can be unit tested independently
4. **Flexibility**: Strategies can be swapped at runtime based on configuration
5. **Code Reusability**: Common logic is extracted to the aggregator
6. **Maintainability**: Clearer code organization with defined responsibilities

### Usage Pattern

```rust
// Local mode
let collector = LocalCollector::new();
let data = collector.collect(&config).await?;
collector.update_state(app_state, data, &config).await;

// Remote mode
let collector = RemoteCollectorBuilder::new()
    .with_hosts(hosts)
    .build();
let data = collector.collect(&config).await?;
collector.update_state(app_state, data, &config).await;
```

## Security Enhancements (PR #53)

### 1. Endpoint and Input Validation

See [Security Measures](#security-measures) and [Input Validation](#input-validation).

### 2. Command Injection Prevention
- **External command validation** (`src/device/common/validation.rs`):
  - Command names, arguments, and executable paths are checked before any CLI-backed reader spawns a process
- **Tool resolution** (`src/device/common/tool_path.rs`):
  - `nvidia-smi`, `hl-smi`, `furiosa-smi`, `rbln-stat`, `tt-smi`, and `tpu-info` are resolved to an absolute path, fixed install directories first (on Windows the system directory before them) and absolute `PATH` entries second. Readers, platform detection, and the matching `doctor` checks run that path. It is looked up again when the file is gone, and a lookup that found nothing is repeated after 60 seconds at the earliest. A path containing `..` or a character `validate_command` rejects is skipped

### 3. Memory Exhaustion Prevention
- **HashMap Limits**: Maximum 256 devices per type
- **Input Truncation**: 10MB maximum with automatic truncation
- **Pre-allocated Capacity**: Efficient memory usage

### 4. Resource Leak Prevention
- **Panic Hooks**: Cleanup subprocesses on panic
- **Catch Unwind**: Reader threads wrapped for safety
- **Process Group Management**: Ensures proper parent-child cleanup
- **Bounded commands** (`src/utils/command_timeout.rs`): stdout and stderr are drained while the child runs, capped at 16 MiB each, so large output cannot stall it. A timeout kills the child's whole process group on Unix and the child alone on Windows, a killed child gets 250 ms to be reaped, and a process that keeps the output pipe open delays the caller by at most another 250 ms. Runs that have not ended by then are tracked: once 8 of one command are outstanding, it is not started again and callers get a timeout error until some of them end

## Performance Optimizations (PR #53)

### 1. Parsing Optimizations
- **Label Parsing**:
  - Removed intermediate vector allocations
  - Direct string slicing
  - Single-pass validation
  - O(n) complexity instead of O(n²)

### 2. Concurrency Control
- **Mutex Timeouts**:
  - 5-second timeout on initialization locks
  - 2-second timeout on reader/writer locks
  - Graceful degradation with warnings

### 3. Memory Efficiency
- **Arc Usage**: Explicit `Arc::clone` for clarity
- **String Operations**: Pre-allocated capacity (8KB)
- **std::mem::take**: Avoid unnecessary clones

### 4. Input Validation
- **Hostfile Limits**:
  - Path traversal prevention
  - 10MB file size limit
  - 1000 host maximum
  - ASCII validation

## Module Map

### `/src/view/data_collection/`
```
mod.rs              # Module exports and re-exports
strategy.rs         # Trait definition and common types
local_collector.rs  # Local data collection
remote_collector.rs # Remote collection over HTTP
ssh_strategy.rs     # Remote collection over SSH
ssh_host.rs         # Per-host state of the SSH collection
ssh_collect.rs      # Connect, probe, and collect from one SSH host
replay_collector.rs # Playback of recorded frames
hostfile.rs         # Hostfile parsing and reload
aggregator.rs       # Data aggregation logic
```

### Integration Points

1. **DataCollector** (`/src/view/data_collector.rs`)
   - Orchestrates strategy usage
   - Manages collection loops
   - Handles mode selection (local/remote)

2. **AppState** (`/src/app_state.rs`)
   - Shared state container
   - Mutex-protected for concurrent access
   - Updated by strategies

3. **NetworkClient** (`/src/network/client.rs`)
   - HTTP client with security validations
   - Connection pooling
   - Rate limiting implementation

4. **MetricsParser** (`/src/network/metrics_parser.rs`)
   - Prometheus format parsing
   - Size-limited processing

## Testing Strategy

- **Unit tests** live beside the code. Parsers run against fixtures, so they need no hardware.
- **Integration tests** in `tests/` cover the config file, snapshot, record and replay, SSE, SSH transport, and the library API. Fixtures in `tests/fixtures/prometheus/` pin the exposition of each mock platform.
- **The mock server** simulates clusters with failing nodes for remote and high-scale tests.
- **Shell scripts** in `tests/` run all-smi inside containers.

See the [testing guide](../TESTING.md) for commands.

## Dependencies Overview

### Core Runtime
- **tokio**: Async runtime with full features
- **clap**: Modern CLI parsing with derives
- **anyhow**: Flexible error handling

### Networking
- **axum**: Lightweight async web framework
- **reqwest**: Feature-rich HTTP client
- **russh**: SSH transport
- **tonic/prost**: gRPC client for Google TPU metrics
- **hyper**: HTTP server of the mock server

### Hardware Interface
- **nvml-wrapper**: NVIDIA GPU management
- **sysinfo**: Cross-platform system info
- **core-foundation**: macOS IOReport bindings
- **luwen**: Tenstorrent telemetry (Linux)
- **libloading**: Runtime loading of the AMD companion and Level Zero
- **windows/wmi**: Windows APIs and WMI queries

### Data Processing
- **serde**: High-performance serialization
- **regex**: Compiled pattern matching
- **jiff**: Date and time handling (timestamps, local time formatting)

### UI/Terminal
- **crossterm**: Cross-platform terminal control

## Code Quality Patterns

### Macro System

The parsing macro DSL reduces boilerplate:

```rust
macro_rules! parse_metric {
    ($line:expr, $pattern:expr, $unit:expr) => {
        // Sophisticated parsing implementation
    };
}
```

### Memory Management

1. **RAII Patterns**
   - Automatic cleanup via Drop
   - Scoped guards for resources
   - No manual memory management

2. **Smart Pointers**
   - `Arc<Mutex<T>>` for shared state
   - `Box<dyn Trait>` for polymorphism
   - `Rc` avoided due to async requirements

## Operational implementation notes

### Service isolation

See the [service guide](services.md) for installation and operating procedures. The renderers embed the canonical [systemd unit](../packaging/systemd/all-smi.service) and [launchd plist](../packaging/launchd/com.lablup.all-smi.plist).

- The systemd unit restricts filesystem and privilege access, but deliberately does not enable `PrivateDevices`, `ProtectProc`, or `ProcSubset`: hardware readers need device nodes and process enumeration.
- The unit also leaves out `ProtectClock`, which brings in a device allow-list, and `MemoryDenyWriteExecute`, which has not been tested with the vendor libraries. `CapabilityBoundingSet=` is dropped from a unit that runs as root, because it is not known whether every vendor reader works for root without capabilities. Such a unit also allows `perf_event_open`, for the Intel GPU engine counters.
- `service install` registers an executable for the system scope only when `src/service_cmd/exe_trust.rs` finds that nobody but root or an administrator can replace it. The check runs after the elevation check and on the path that gets registered.
- User-scope units omit account/group directives and namespace-dependent hardening that an unprivileged service manager cannot set up. `ProtectHome` is also omitted so a user's own config remains readable.
- LaunchAgents omit `UserName`, `GroupName`, and `InitGroups`; those belong to system-scope jobs. A custom macOS service account uses its primary group rather than assuming an eponymous group exists.
- The systemd unit provides `/run/all-smi` for a reachable Unix socket because `PrivateTmp` isolates `/tmp` in system scope.
- The Windows service trusts only files and directories that are not reparse points, are owned by LocalSystem, Administrators, or TrustedInstaller, and that no other account can change (`src/service_cmd/win_acl.rs`). `service install` creates or repairs the data directory before it registers the service, and the service host applies the check to its config file, log directory, and `energy.wal_path`. The service's own account may additionally write to the logs and the WAL.

### TUI input and export safeguards

- External strings are sanitized once, where they enter all-smi, by `src/parsing/sanitize.rs`: local process and storage rows in `LocalCollector::update_state`, SSH device rows in `exec_and_parse`, replay frames and header hosts in `Replayer::classify_line`, connection errors in `ConnectionStatus::mark_failure`, and Prometheus labels in the label parser. The differential renderer passes escape sequences through for the renderers' own colors, so a new ingest path must call the sanitizer itself.
- Webhook clients do not follow redirects. This prevents redirect-based pivots, not direct requests to a configured internal address; the operator still controls the destination.
- The interactive filter buffer is capped at 512 characters and the lexer at 16 KiB. These bounds limit parse work on pasted or programmatically supplied input.
- Users-tab exports reject symlinks at the cache-directory and output-file paths. Unix files are owner-only (`0600`); Windows uses exclusive sharing.
- CSV exports quote fields and prefix formula-like strings with an apostrophe to prevent spreadsheet formula interpretation of untrusted usernames and commands.
- Remote process labels have per-field size limits; the general parser also bounds label sizes and counts to limit memory consumption from untrusted hosts.
