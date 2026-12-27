# all-smi Library API Manual

This document provides comprehensive documentation for using `all-smi` as a Rust library in your projects.

## Table of Contents

- [Overview](#overview)
- [Installation](#installation)
- [Quick Start](#quick-start)
- [Core API](#core-api)
  - [AllSmi Client](#allsmi-client)
  - [Configuration](#configuration)
  - [Error Handling](#error-handling)
- [Data Types](#data-types)
  - [GpuInfo](#gpuinfo)
  - [ProcessInfo](#processinfo)
  - [CpuInfo](#cpuinfo)
  - [MemoryInfo](#memoryinfo)
  - [StorageInfo](#storageinfo)
  - [ChassisInfo](#chassisinfo)
- [Platform Support](#platform-support)
- [Advanced Usage](#advanced-usage)
  - [Using the Prelude](#using-the-prelude)
  - [Custom Configuration](#custom-configuration)
  - [Thread Safety](#thread-safety)
  - [CPU Temperature Sensor (Linux)](#cpu-temperature-sensor-linux)
  - [Low-Level Access](#low-level-access)
- [Complete Examples](#complete-examples)
- [Best Practices](#best-practices)

---

## Overview

The `all-smi` library provides a unified, cross-platform API for monitoring hardware accelerators (GPUs, NPUs, TPUs), CPUs, and system memory. It abstracts away platform-specific details, allowing you to write hardware monitoring code that works across:

- **NVIDIA GPUs** (via NVML)
- **AMD GPUs** (via the Linux AMD companion or Windows ADL)
- **Apple Silicon** (via IOReport/SMC)
- **Intel Gaudi NPUs** (via hl-smi)
- **Furiosa NPUs** (via furiosa-smi)
- **Rebellions NPUs** (via rbln-stat)
- **Tenstorrent NPUs** (via luwen)
- **Google TPUs** (via libtpu)

## Installation

Add `all-smi` to your `Cargo.toml`. The package is `all-smi`; the library is imported as `all_smi`.

```toml
[dependencies]
all-smi = "0.31"
```

Or using cargo:

```bash
cargo add all-smi
```

### Cargo features

| Feature | Default | Effect on a library consumer |
|---------|---------|------------------------------|
| `cli` | on | CLI parsing, TUI, the `axum` API server, and the dependencies only the binary uses: the remote-view HTTP client (`reqwest`), the SSH transport (`russh`), `record`/`view --replay` compression (`zstd`, `flate2`), the `doctor --bundle` archive (`tar`), log setup (`tracing-subscriber`), and the Windows service and its rolling log (`windows-service`, `tracing-appender`). A library-only consumer usually does not need it, and turning it off roughly halves the dependency graph. |
| `amd` | on, accepted no-op | Retained for manifest compatibility. Every glibc Linux build contains the runtime AMD loader; this feature adds no dependency or link requirement. |
| `mock` | off | Builds the mock server binary. |
| `furiosa` | off | Furiosa NPU backend. |
| `level_zero` | accepted no-op | The Intel Level Zero (Sysman) backend it used to gate is compiled into every Linux and Windows build. It adds no dependency (the loader is `dlopen`ed) and opens nothing on a machine with no Intel GPU, so there is nothing to opt out of; `build.rs` emits the `all_smi_level_zero` cfg for those targets and the readers gate on that. |

Linux AMD support is runtime-loaded. The `all-smi` crate detects AMD hardware and looks for the separately built `liball_smi_amd.so`; only that companion links `libdrm.so.2` and `libdrm_amdgpu.so.1`. Your binary has no libdrm `NEEDED` entry in either feature configuration and starts normally when the companion or AMD userspace libraries are absent.

A library-only consumer can therefore disable default features without losing AMD detection:

```toml
[dependencies]
all-smi = { version = "0.31", default-features = false }
```

`default-features = false` turns off `cli` as well, so ask for it back if you need it:

```toml
[dependencies]
all-smi = { version = "0.31", default-features = false, features = ["cli"] }
```

To activate AMD monitoring, deploy a companion from the same all-smi version in one of these locations, in order: the absolute path named by `ALL_SMI_AMD_PLUGIN`, beside the current executable, `../lib/all-smi` relative to the executable, `/usr/local/lib/all-smi`, or `/usr/lib/all-smi`. The override must be absolute. The loader canonicalizes candidates and refuses a plugin when the file or a directory above it belongs to anyone but root or the running user, or is writable by other users or by a group other than gid 0, except that a copy installed with the program may be controlled by whoever can already replace the program ([details](installation.md#amd-companion-library-location)); it never searches the current working directory or passes an unqualified name to `dlopen`. A missing native dependency, missing entry point, ABI mismatch, or wire-format mismatch yields an empty AMD reader and a precise `all-smi doctor --only amd` message.

The repository workspace builds both artifacts with:

```bash
cargo build --release -p all-smi
CARGO_PROFILE_RELEASE_PANIC=unwind cargo build --release -p all-smi-amd-plugin
```

The two builds are separate because the companion has to unwind on a panic. The release profile sets `panic = "abort"`, which disables the `catch_unwind` guards that keep a panic in the AMD driver library from ending the process, and Cargo has no per-package panic setting. A release build of the companion without `CARGO_PROFILE_RELEASE_PANIC=unwind` therefore stops with an error, and so does `cargo build --release --workspace`.

Copy `target/release/liball_smi_amd.so` beside the embedding executable or into one of the fixed library directories above. Release archives, Homebrew, and Debian/PPA packages already do this. `cargo install all-smi` cannot install a `cdylib`, so it intentionally degrades without Linux AMD support unless you install the companion separately.

Confirm the isolation with `objdump -p <your-binary> | grep NEEDED`; neither `libdrm.so.2` nor `libdrm_amdgpu.so.1` should be listed. `objdump -p liball_smi_amd.so | grep NEEDED` should show the native DRM dependencies instead. AMD support on Windows continues through ADL/WMI, and musl builds continue to report the Linux AMD plugin as unavailable.

## Quick Start

The simplest way to get started is with the `AllSmi` client:

```rust
use all_smi::{AllSmi, Result};

fn main() -> Result<()> {
    // Initialize the client with auto-detection
    let smi = AllSmi::new()?;

    // Query GPU information
    for gpu in smi.get_gpu_info() {
        println!("{}: {}% utilization, {:.1}W power",
            gpu.name, gpu.utilization, gpu.power_consumption);
    }

    // Query CPU information
    for cpu in smi.get_cpu_info() {
        println!("{}: {:.1}% utilization", cpu.cpu_model, cpu.utilization);
    }

    // Query memory information
    for mem in smi.get_memory_info() {
        let used_gb = mem.used_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        let total_gb = mem.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        println!("Memory: {:.1} GB / {:.1} GB ({:.1}%)",
            used_gb, total_gb, mem.utilization);
    }

    // Query storage information
    for storage in smi.get_storage_info() {
        let total_gb = storage.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        let available_gb = storage.available_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        let used_gb = total_gb - available_gb;
        let util = if storage.total_bytes > 0 {
            ((storage.total_bytes - storage.available_bytes) as f64 / storage.total_bytes as f64) * 100.0
        } else {
            0.0
        };
        println!("{}: {:.1} GB / {:.1} GB ({:.1}%)",
            storage.mount_point, used_gb, total_gb, util);
    }

    Ok(())
}
```

---

## Core API

### AllSmi Client

The `AllSmi` struct is the main entry point for the library. It provides a high-level, ergonomic API for querying hardware information.

#### Creating an Instance

```rust
use all_smi::{AllSmi, Result};

fn main() -> Result<()> {
    // Default initialization
    let smi = AllSmi::new()?;

    // With custom configuration
    let smi = AllSmi::with_config(
        AllSmiConfig::new()
            .sample_interval(500)  // 500ms sampling
            .verbose(true)         // Enable verbose logging
    )?;

    Ok(())
}
```

#### Available Methods

| Method | Return Type | Description |
|--------|-------------|-------------|
| `new()` | `Result<AllSmi>` | Create instance with default config |
| `with_config(config)` | `Result<AllSmi>` | Create instance with custom config |
| `get_gpu_info()` | `Vec<GpuInfo>` | Get all GPU/NPU information |
| `get_process_info()` | `Vec<ProcessInfo>` | Get process information, one row per (PID, device); a PID without a GPU row appears once |
| `get_vgpu_info()` | `Vec<VgpuHostInfo>` | NVIDIA vGPU host/instance metrics; empty when unavailable |
| `get_mig_info()` | `Vec<MigGpuInfo>` | NVIDIA MIG mode/instance metrics; empty when unavailable |
| `get_cpu_info()` | `Vec<CpuInfo>` | Get CPU information |
| `get_memory_info()` | `Vec<MemoryInfo>` | Get system memory information |
| `get_storage_info()` | `Vec<StorageInfo>` | Get disk/storage information (the first call returns the complete list however long enumeration takes; after that the mount table is re-enumerated in the background at most every 30 s and capacities are refreshed on every call) |
| `get_chassis_info()` | `Option<ChassisInfo>` | Get chassis-level information |
| `has_gpus()` | `bool` | Check if any GPUs are detected |
| `has_cpu_monitoring()` | `bool` | Check if CPU monitoring is available |
| `has_memory_monitoring()` | `bool` | Check if memory monitoring is available |
| `has_storage_monitoring()` | `bool` | Check if storage monitoring is available |
| `gpu_reader_count()` | `usize` | Get number of GPU reader types |

### Configuration

Use `AllSmiConfig` to customize the client behavior:

```rust
use all_smi::{AllSmi, AllSmiConfig, Result};

fn main() -> Result<()> {
    let config = AllSmiConfig::new()
        .sample_interval(1000)  // Sample interval in milliseconds
        .verbose(true);         // Print warnings during init

    let smi = AllSmi::with_config(config)?;
    Ok(())
}
```

#### Configuration Options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `sample_interval_ms` | `u64` | `1000` | Sampling interval for platform managers |
| `verbose` | `bool` | `false` | Enable verbose warning output |

### Error Handling

The library uses a unified `Error` type with the following variants:

```rust
use all_smi::{AllSmi, Error, Result};

fn main() {
    match AllSmi::new() {
        Ok(smi) => {
            println!("Initialized successfully");
        }
        Err(Error::PlatformInit(msg)) => {
            eprintln!("Platform init failed: {}", msg);
        }
        Err(Error::NoDevicesFound) => {
            eprintln!("No devices found");
        }
        Err(Error::DeviceAccess(msg)) => {
            eprintln!("Device access error: {}", msg);
        }
        Err(Error::PermissionDenied(msg)) => {
            eprintln!("Permission denied: {}", msg);
        }
        Err(Error::NotSupported(msg)) => {
            eprintln!("Not supported: {}", msg);
        }
        Err(Error::Io(e)) => {
            eprintln!("I/O error: {}", e);
        }
    }
}
```

#### Error Variants

| Variant | Description |
|---------|-------------|
| `PlatformInit(String)` | Platform initialization failed (e.g., NVML not found) |
| `NoDevicesFound` | No supported devices detected |
| `DeviceAccess(String)` | Cannot access or query a detected device |
| `PermissionDenied(String)` | Insufficient permissions (e.g., AMD GPU without sudo) |
| `NotSupported(String)` | Feature not available on this platform |
| `Io(std::io::Error)` | Standard I/O error |

---

## Data Types

### GpuInfo

Contains information about a GPU or NPU device.

```rust
use all_smi::{AllSmi, Result};

fn print_gpu_details() -> Result<()> {
    let smi = AllSmi::new()?;

    for gpu in smi.get_gpu_info() {
        // Basic identification
        println!("Name: {}", gpu.name);
        println!("UUID: {}", gpu.uuid);
        println!("Type: {}", gpu.device_type);  // "GPU", "NPU", etc.

        // Utilization metrics
        println!("Utilization: {:.1}%", gpu.utilization);
        println!("ANE Utilization: {:.1}%", gpu.ane_utilization);

        // Optional utilizations
        if let Some(dla) = gpu.dla_utilization {
            println!("DLA Utilization: {:.1}%", dla);
        }
        if let Some(tc) = gpu.tensorcore_utilization {
            println!("TensorCore Utilization: {:.1}%", tc);
        }

        // Memory
        let used_mb = gpu.used_memory / 1024 / 1024;
        let total_mb = gpu.total_memory / 1024 / 1024;
        let mem_pct = if gpu.total_memory > 0 {
            (gpu.used_memory as f64 / gpu.total_memory as f64) * 100.0
        } else {
            0.0
        };
        println!("Memory: {} MB / {} MB ({:.1}%)", used_mb, total_mb, mem_pct);

        // Thermal & Power
        println!("Temperature: {}°C", gpu.temperature);
        println!("Power: {:.1}W", gpu.power_consumption);
        println!("Frequency: {} MHz", gpu.frequency);

        // Optional core count
        if let Some(cores) = gpu.gpu_core_count {
            println!("GPU Cores: {}", cores);
        }

        // Access extended details
        for (key, value) in &gpu.detail {
            println!("  {}: {}", key, value);
        }
    }

    Ok(())
}
```

#### GpuInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `uuid` | `String` | Unique device identifier |
| `name` | `String` | Device name (e.g., "NVIDIA GeForce RTX 4090") |
| `device_type` | `String` | Device category ("GPU", "NPU", etc.) |
| `utilization` | `f64` | GPU utilization percentage (0-100) |
| `ane_utilization` | `f64` | ANE power in milliwatts (Apple Silicon), `-1.0` when there is no reading; `ane_utilization_reading()` returns it as an `Option` |
| `dla_utilization` | `Option<f64>` | DLA utilization (NVIDIA Jetson, RTX Spark N1X NPU) |
| `tensorcore_utilization` | `Option<f64>` | TensorCore utilization (TPU) |
| `temperature` | `u32` | Temperature in Celsius |
| `used_memory` | `u64` | Used memory in bytes |
| `total_memory` | `u64` | Total memory in bytes |
| `frequency` | `u32` | Current frequency in MHz |
| `power_consumption` | `f64` | Power consumption in Watts, `-1.0` when there is no reading (for example an AMD APU on Windows); `power_consumption_reading()` returns it as an `Option` |
| `gpu_core_count` | `Option<u32>` | Number of GPU cores |
| `fan_speed_rpm` | `Option<u32>` | Fan speed in RPM; `None` when the device has no fan tachometer |
| `detail` | `HashMap<String, String>` | Platform-specific details |

### ProcessInfo

Contains information about processes using GPU resources.

```rust
use all_smi::{AllSmi, Result};

fn list_gpu_processes() -> Result<()> {
    let smi = AllSmi::new()?;

    for proc in smi.get_process_info() {
        // Basic process info
        println!("PID: {}", proc.pid);
        println!("Name: {}", proc.process_name);
        println!("Command: {}", proc.command);
        println!("User: {}", proc.user);

        // GPU resources
        println!("GPU Memory: {} MB", proc.used_memory / 1024 / 1024);
        println!("GPU Utilization: {:.1}%", proc.gpu_utilization);
        println!("Device UUID: {}", proc.device_uuid);

        // System resources
        println!("CPU: {:.1}%", proc.cpu_percent);
        println!("System Memory: {:.1}%", proc.memory_percent);
        println!("RSS: {} MB", proc.memory_rss / 1024 / 1024);
        println!("VMS: {} MB", proc.memory_vms / 1024 / 1024);

        // Process details
        println!("State: {}", proc.state);
        println!("Threads: {}", proc.threads);
        println!("Priority: {}", proc.priority);
        println!("Nice: {}", proc.nice_value);
        println!("CPU Time: {}s", proc.cpu_time);
        println!("Started: {}", proc.start_time);
        println!("Parent PID: {}", proc.ppid);
    }

    Ok(())
}
```

#### ProcessInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `device_id` | `usize` | GPU index (internal) |
| `device_uuid` | `String` | GPU UUID |
| `pid` | `u32` | Process ID |
| `process_name` | `String` | Process name |
| `used_memory` | `u64` | GPU memory usage in bytes |
| `cpu_percent` | `f64` | CPU usage percentage |
| `memory_percent` | `f64` | System memory usage percentage |
| `memory_rss` | `u64` | Resident Set Size in bytes |
| `memory_vms` | `u64` | Virtual Memory Size in bytes |
| `user` | `String` | User name |
| `state` | `String` | Process state (R, S, D, etc.) |
| `start_time` | `String` | Process start time |
| `cpu_time` | `u64` | Total CPU time in seconds |
| `command` | `String` | Full command line |
| `ppid` | `u32` | Parent process ID |
| `threads` | `u32` | Number of threads |
| `uses_gpu` | `bool` | Whether process uses GPU |
| `priority` | `i32` | Process priority (on macOS the task's base priority; 20 when it cannot be read) |
| `nice_value` | `i32` | Nice value (on macOS from `getpriority`; 0 when it cannot be read) |
| `gpu_utilization` | `f64` | GPU utilization percentage |

### CpuInfo

Contains CPU information including architecture-specific details.

```rust
use all_smi::{AllSmi, Result, CpuPlatformType, CoreType};

fn print_cpu_info() -> Result<()> {
    let smi = AllSmi::new()?;

    for cpu in smi.get_cpu_info() {
        // Basic info
        println!("Model: {}", cpu.cpu_model);
        println!("Architecture: {}", cpu.architecture);

        // Platform type
        match cpu.platform_type {
            CpuPlatformType::Intel => println!("Platform: Intel"),
            CpuPlatformType::Amd => println!("Platform: AMD"),
            CpuPlatformType::AppleSilicon => println!("Platform: Apple Silicon"),
            CpuPlatformType::Arm => println!("Platform: ARM"),
            CpuPlatformType::Other => println!("Platform: Other"),
        }

        // Topology
        println!("Sockets: {}", cpu.socket_count);
        println!("Cores: {}", cpu.total_cores);
        println!("Threads: {}", cpu.total_threads);
        println!("Cache: {} MB", cpu.cache_size_mb);

        // Performance
        println!("Utilization: {:.1}%", cpu.utilization);
        println!("Base Frequency: {} MHz", cpu.base_frequency_mhz);
        println!("Max Frequency: {} MHz", cpu.max_frequency_mhz);

        // Optional metrics
        if let Some(temp) = cpu.temperature {
            println!("Temperature: {}°C", temp);
        }
        if let Some(power) = cpu.power_consumption {
            println!("Power: {:.1}W", power);
        }

        // Per-core utilization
        for core in &cpu.per_core_utilization {
            println!("  Core {} ({}): {:.1}%",
                core.core_id, core.core_type.short_label(), core.utilization);
        }

        // Apple Silicon specific
        if let Some(ref apple) = cpu.apple_silicon_info {
            println!("\nApple Silicon Details:");
            if apple.s_core_count > 0 {
                println!("  S-cores: {} ({:.1}% util)",
                    apple.s_core_count, apple.s_core_utilization);
            }
            println!("  P-cores: {} ({:.1}% util)",
                apple.p_core_count, apple.p_core_utilization);
            println!("  E-cores: {} ({:.1}% util)",
                apple.e_core_count, apple.e_core_utilization);
            println!("  GPU Cores: {}", apple.gpu_core_count);

            if let Some(freq) = apple.s_cluster_frequency_mhz {
                println!("  S-cluster Frequency: {} MHz", freq);
            }
            if let Some(freq) = apple.p_cluster_frequency_mhz {
                println!("  P-cluster Frequency: {} MHz", freq);
            }
            if let Some(freq) = apple.e_cluster_frequency_mhz {
                println!("  E-cluster Frequency: {} MHz", freq);
            }
        }
    }

    Ok(())
}
```

#### CpuInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `cpu_model` | `String` | CPU model name |
| `architecture` | `String` | Architecture ("x86_64", "arm64") |
| `platform_type` | `CpuPlatformType` | Platform type enum |
| `socket_count` | `u32` | Number of CPU sockets |
| `total_cores` | `u32` | Total logical cores |
| `total_threads` | `u32` | Total threads |
| `base_frequency_mhz` | `u32` | Base CPU frequency |
| `max_frequency_mhz` | `u32` | Maximum CPU frequency |
| `cache_size_mb` | `u32` | Total cache size in MB |
| `utilization` | `f64` | Overall CPU utilization |
| `temperature` | `Option<u32>` | CPU temperature (if available) |
| `power_consumption` | `Option<f64>` | Power consumption in Watts; `None` when there is no reading, which on Apple Silicon depends on the chip and on what else is running (see [API.md](../API.md#apple-silicon-power-availability)) |
| `per_socket_info` | `Vec<CpuSocketInfo>` | Per-socket information |
| `apple_silicon_info` | `Option<AppleSiliconCpuInfo>` | Apple Silicon details |
| `per_core_utilization` | `Vec<CoreUtilization>` | Per-core utilization |

### MemoryInfo

Contains system memory information.

```rust
use all_smi::{AllSmi, Result};

fn print_memory_info() -> Result<()> {
    let smi = AllSmi::new()?;

    for mem in smi.get_memory_info() {
        // Convert to human-readable units
        let to_gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
        let to_mb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0;

        // Main memory
        println!("Total: {:.1} GB", to_gb(mem.total_bytes));
        println!("Used: {:.1} GB ({:.1}%)", to_gb(mem.used_bytes), mem.utilization);
        println!("Available: {:.1} GB", to_gb(mem.available_bytes));
        println!("Free: {:.1} GB", to_gb(mem.free_bytes));

        // Linux-specific (buffers/cache)
        if mem.buffers_bytes > 0 || mem.cached_bytes > 0 {
            println!("Buffers: {:.1} MB", to_mb(mem.buffers_bytes));
            println!("Cached: {:.1} MB", to_mb(mem.cached_bytes));
        }

        // Swap
        if mem.swap_total_bytes > 0 {
            println!("Swap Total: {:.1} GB", to_gb(mem.swap_total_bytes));
            println!("Swap Used: {:.1} GB", to_gb(mem.swap_used_bytes));
            println!("Swap Free: {:.1} GB", to_gb(mem.swap_free_bytes));
        }
    }

    Ok(())
}
```

#### MemoryInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `total_bytes` | `u64` | Total system memory |
| `used_bytes` | `u64` | Used memory |
| `available_bytes` | `u64` | Available memory |
| `free_bytes` | `u64` | Free memory |
| `buffers_bytes` | `u64` | Buffer memory (Linux) |
| `cached_bytes` | `u64` | Cached memory (Linux) |
| `swap_total_bytes` | `u64` | Total swap space |
| `swap_used_bytes` | `u64` | Used swap space |
| `swap_free_bytes` | `u64` | Free swap space |
| `utilization` | `f64` | Memory utilization percentage |

### StorageInfo

Contains disk/storage information for mounted filesystems.

```rust
use all_smi::{AllSmi, Result};

fn print_storage_info() -> Result<()> {
    let smi = AllSmi::new()?;

    for storage in smi.get_storage_info() {
        // Convert to human-readable units
        let to_gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;

        // Mount point identification
        println!("Mount Point: {}", storage.mount_point);
        println!("Index: {}", storage.index);

        // Space metrics
        let total_gb = to_gb(storage.total_bytes);
        let available_gb = to_gb(storage.available_bytes);
        let used_gb = total_gb - available_gb;
        let utilization = if storage.total_bytes > 0 {
            ((storage.total_bytes - storage.available_bytes) as f64
                / storage.total_bytes as f64) * 100.0
        } else {
            0.0
        };

        println!("Total: {:.1} GB", total_gb);
        println!("Used: {:.1} GB ({:.1}%)", used_gb, utilization);
        println!("Available: {:.1} GB", available_gb);

        // Host identification (for remote monitoring)
        println!("Host ID: {}", storage.host_id);
        println!("Hostname: {}", storage.hostname);
    }

    Ok(())
}
```

#### StorageInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `mount_point` | `String` | The filesystem mount point (e.g., "/", "/home") |
| `total_bytes` | `u64` | Total disk space in bytes |
| `available_bytes` | `u64` | Available disk space in bytes |
| `host_id` | `String` | Host identifier for remote monitoring |
| `hostname` | `String` | DNS hostname of the server |
| `index` | `u32` | Index for ordering multiple disks |

### ChassisInfo

Contains system-wide chassis and node-level information.

```rust
use all_smi::{AllSmi, Result};

fn print_chassis_info() -> Result<()> {
    let smi = AllSmi::new()?;

    if let Some(chassis) = smi.get_chassis_info() {
        // Power
        if let Some(power) = chassis.total_power_watts {
            println!("Total System Power: {:.1}W", power);
        }

        // Thermal
        if let Some(temp) = chassis.inlet_temperature {
            println!("Inlet Temperature: {:.1}°C", temp);
        }
        if let Some(temp) = chassis.outlet_temperature {
            println!("Outlet Temperature: {:.1}°C", temp);
        }
        if let Some(ref pressure) = chassis.thermal_pressure {
            println!("Thermal Pressure: {}", pressure);
        }

        // Fan speeds
        if !chassis.fan_speeds.is_empty() {
            println!("\nFans:");
            for fan in &chassis.fan_speeds {
                let pct = if fan.max_rpm > 0 {
                    (fan.speed_rpm as f64 / fan.max_rpm as f64) * 100.0
                } else {
                    0.0
                };
                println!("  {} (ID {}): {} RPM / {} RPM ({:.0}%)",
                    fan.name, fan.id, fan.speed_rpm, fan.max_rpm, pct);
            }
        }

        // PSU status
        if !chassis.psu_status.is_empty() {
            println!("\nPSUs:");
            for psu in &chassis.psu_status {
                let status_str = match psu.status {
                    all_smi::prelude::PsuStatus::Ok => "OK",
                    all_smi::prelude::PsuStatus::Warning => "Warning",
                    all_smi::prelude::PsuStatus::Critical => "Critical",
                    all_smi::prelude::PsuStatus::Unknown => "Unknown",
                };
                print!("  {} (ID {}): {}", psu.name, psu.id, status_str);
                if let Some(power) = psu.power_watts {
                    print!(" ({:.1}W)", power);
                }
                println!();
            }
        }

        // Platform-specific details
        for (key, value) in &chassis.detail {
            println!("  {}: {}", key, value);
        }
    } else {
        println!("Chassis information not available");
    }

    Ok(())
}
```

#### ChassisInfo Fields

| Field | Type | Description |
|-------|------|-------------|
| `total_power_watts` | `Option<f64>` | Combined power (CPU+GPU+ANE); on Apple Silicon `None` when CPU power is unknown, CPU+GPU when only ANE power is |
| `inlet_temperature` | `Option<f64>` | Inlet temperature |
| `outlet_temperature` | `Option<f64>` | Outlet temperature |
| `thermal_pressure` | `Option<String>` | Thermal pressure level |
| `fan_speeds` | `Vec<FanInfo>` | Fan speed information |
| `psu_status` | `Vec<PsuInfo>` | PSU status information |
| `detail` | `HashMap<String, String>` | Platform-specific details |

---

## Platform Support

### Device Support Matrix

| Platform | Device Types | Requirements |
|----------|--------------|--------------|
| Linux | NVIDIA GPU, AMD GPU, Intel Gaudi, Furiosa, Rebellions, Tenstorrent, TPU | Vendor SDKs. AMD needs a glibc target and the runtime-loaded companion library (see [Cargo features](#cargo-features)) |
| macOS | Apple Silicon GPU/ANE | macOS 12+ |
| Windows | NVIDIA GPU | NVML |

### Platform-Specific Features

#### Apple Silicon (macOS)
- GPU/ANE utilization via IOReport
- Per-core utilization with S, P, and E core tiers
- Thermal pressure monitoring
- Unified memory metrics

#### NVIDIA (Linux/Windows)
- Full NVML support
- CUDA compute capability
- NVLink topology
- ECC error counts

#### Intel Gaudi (Linux)
- hl-smi integration
- HBM memory monitoring
- Multi-chip module support

---

## Advanced Usage

### Using the Prelude

For convenience, import everything with the prelude:

```rust
use all_smi::prelude::*;

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    // All types are available: GpuInfo, CpuInfo, MemoryInfo, StorageInfo, etc.
    let gpus: Vec<GpuInfo> = smi.get_gpu_info();
    let cpus: Vec<CpuInfo> = smi.get_cpu_info();
    let memory: Vec<MemoryInfo> = smi.get_memory_info();
    let storage: Vec<StorageInfo> = smi.get_storage_info();
    let chassis: Option<ChassisInfo> = smi.get_chassis_info();

    Ok(())
}
```

### Custom Configuration

Fine-tune the client behavior:

```rust
use all_smi::{AllSmi, AllSmiConfig, Result};

fn main() -> Result<()> {
    // Fast sampling for real-time monitoring
    let fast_config = AllSmiConfig::new()
        .sample_interval(100)  // 100ms
        .verbose(false);

    // Slower sampling for background monitoring
    let slow_config = AllSmiConfig::new()
        .sample_interval(5000)  // 5 seconds
        .verbose(false);

    let smi = AllSmi::with_config(fast_config)?;
    Ok(())
}
```

### Thread Safety

`AllSmi` is `Send + Sync` and can be safely shared across threads:

```rust
use all_smi::{AllSmi, Result};
use std::sync::Arc;
use std::thread;

fn main() -> Result<()> {
    let smi = Arc::new(AllSmi::new()?);

    let handles: Vec<_> = (0..4).map(|i| {
        let smi = Arc::clone(&smi);
        thread::spawn(move || {
            let gpus = smi.get_gpu_info();
            println!("Thread {}: Found {} GPUs", i, gpus.len());
        })
    }).collect();

    for handle in handles {
        handle.join().unwrap();
    }

    Ok(())
}
```

#### With Tokio (Async)

```rust
use all_smi::{AllSmi, Result};
use std::sync::Arc;
use tokio::task;

#[tokio::main]
async fn main() -> Result<()> {
    let smi = Arc::new(AllSmi::new()?);

    let smi_clone = Arc::clone(&smi);
    let gpu_task = task::spawn_blocking(move || {
        smi_clone.get_gpu_info()
    });

    let smi_clone = Arc::clone(&smi);
    let cpu_task = task::spawn_blocking(move || {
        smi_clone.get_cpu_info()
    });

    let (gpus, cpus) = tokio::try_join!(gpu_task, cpu_task)?;

    println!("GPUs: {}, CPUs: {}", gpus.len(), cpus.len());
    Ok(())
}
```

### NVML Lifecycle

On hosts with an NVIDIA driver, the NVML handle is process-wide. Every `AllSmi` instance shares one handle, and `libnvidia-ml` stays loaded until the process exits. Constructing and dropping `AllSmi` repeatedly is cheap and does not leak file descriptors; dropping an instance never shuts NVML down for the others.

If NVML cannot initialise (for example the device nodes are hidden), `get_gpu_info()` falls back to `nvidia-smi` and does not retry NVML until a back-off expires: 30 seconds, doubling to 5 minutes on repeated failures, and reset after a successful init.

### CPU Temperature Sensor (Linux)

On Linux, `CpuInfo::temperature` comes from one sysfs file chosen once per process, at the first CPU read: a CPU driver (`coretemp`, `k10temp`, ...), then a CPU thermal zone (the original four types, then ARM SoC types, then `bigcore0-thermal`; zone index order within each), then a motherboard sensor chip input labelled for the CPU (`CPU Package`, `PECI Agent 0`, `TSI0_TEMP`, `CPUTIN`, ...) on any chip except `asus_wmi_sensors`, then an input whose `temp*_type` reports Intel PECI or AMD SB-TSI (for unlabelled chips such as `it87`), then a CPU label on an `asus_wmi_sensors` input (last, because polling it can upset some BIOSes), then legacy fixed paths. Set `ALL_SMI_CPU_TEMP_SENSOR` before the first read to choose the sensor yourself, as `<driver>:temp<N>`, `<driver>:<label>`, or an absolute `/sys` path. An invalid value is ignored and automatic selection continues. See [Wrong or missing CPU temperature on Linux](troubleshooting.md#wrong-or-missing-cpu-temperature-on-linux).

### Low-Level Access

For advanced use cases, you can access the underlying reader traits:

```rust
use all_smi::prelude::*;

fn main() -> Result<()> {
    // Get raw readers for custom handling
    let gpu_readers: Vec<Box<dyn GpuReader>> = get_gpu_readers();
    let cpu_readers: Vec<Box<dyn CpuReader>> = get_cpu_readers();
    let memory_readers: Vec<Box<dyn MemoryReader>> = get_memory_readers();
    let storage_reader: Box<dyn StorageReader> = create_storage_reader();
    let chassis_reader: Box<dyn ChassisReader> = create_chassis_reader();

    // Use readers directly
    for reader in &gpu_readers {
        for gpu in reader.get_gpu_info() {
            println!("{}: {}%", gpu.name, gpu.utilization);
        }
    }

    // Use storage reader directly
    for storage in storage_reader.get_storage_info() {
        println!("{}: {} bytes available", storage.mount_point, storage.available_bytes);
    }

    Ok(())
}
```

---

## Complete Examples

### Monitoring Dashboard

A complete example for building a monitoring dashboard:

```rust
use all_smi::prelude::*;
use std::time::{Duration, Instant};
use std::thread;

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    println!("Hardware Monitoring Dashboard");
    println!("============================\n");

    loop {
        let start = Instant::now();

        // Clear screen (Unix)
        print!("\x1B[2J\x1B[1;1H");

        println!("=== GPU/NPU Status ===");
        for gpu in smi.get_gpu_info() {
            let mem_pct = if gpu.total_memory > 0 {
                (gpu.used_memory as f64 / gpu.total_memory as f64) * 100.0
            } else {
                0.0
            };

            println!("[{}] {} | Util: {:5.1}% | Mem: {:5.1}% | Temp: {:3}°C | Power: {:6.1}W",
                gpu.device_type, gpu.name,
                gpu.utilization, mem_pct,
                gpu.temperature, gpu.power_consumption);
        }

        println!("\n=== CPU Status ===");
        for cpu in smi.get_cpu_info() {
            print!("{} | Util: {:5.1}%", cpu.cpu_model, cpu.utilization);
            if let Some(temp) = cpu.temperature {
                print!(" | Temp: {}°C", temp);
            }
            if let Some(power) = cpu.power_consumption {
                print!(" | Power: {:.1}W", power);
            }
            println!();
        }

        println!("\n=== Memory Status ===");
        for mem in smi.get_memory_info() {
            let used_gb = mem.used_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            let total_gb = mem.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            println!("RAM: {:6.2} GB / {:6.2} GB ({:5.1}%)",
                used_gb, total_gb, mem.utilization);
        }

        println!("\n=== Storage Status ===");
        for storage in smi.get_storage_info() {
            let total_gb = storage.total_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            let available_gb = storage.available_bytes as f64 / 1024.0 / 1024.0 / 1024.0;
            let used_gb = total_gb - available_gb;
            let util = if storage.total_bytes > 0 {
                ((storage.total_bytes - storage.available_bytes) as f64
                    / storage.total_bytes as f64) * 100.0
            } else {
                0.0
            };
            println!("{}: {:6.2} GB / {:6.2} GB ({:5.1}%)",
                storage.mount_point, used_gb, total_gb, util);
        }

        println!("\n=== System Power ===");
        if let Some(chassis) = smi.get_chassis_info() {
            if let Some(power) = chassis.total_power_watts {
                println!("Total System Power: {:.1}W", power);
            }
        }

        let elapsed = start.elapsed();
        println!("\n[Updated in {:?}]", elapsed);

        thread::sleep(Duration::from_secs(1));
    }
}
```

### GPU Process Monitor

Monitor processes using GPU resources:

```rust
use all_smi::prelude::*;

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    println!("{:>8} {:>8} {:>10} {:>6} {:>8}  {}",
        "PID", "GPU_MEM", "GPU_UTIL", "CPU%", "MEM%", "COMMAND");
    println!("{}", "-".repeat(70));

    let mut processes = smi.get_process_info();

    // Sort by GPU memory usage (descending)
    processes.sort_by(|a, b| b.used_memory.cmp(&a.used_memory));

    for proc in processes.iter().take(20) {
        let mem_mb = proc.used_memory / 1024 / 1024;
        let cmd = if proc.command.len() > 30 {
            format!("{}...", &proc.command[..27])
        } else {
            proc.command.clone()
        };

        println!("{:>8} {:>7}M {:>9.1}% {:>5.1}% {:>7.1}%  {}",
            proc.pid, mem_mb, proc.gpu_utilization,
            proc.cpu_percent, proc.memory_percent, cmd);
    }

    Ok(())
}
```

### JSON Export

Export hardware information as JSON:

```rust
use all_smi::prelude::*;
use serde_json::json;

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    let gpus = smi.get_gpu_info();
    let cpus = smi.get_cpu_info();
    let memory = smi.get_memory_info();
    let storage = smi.get_storage_info();
    let chassis = smi.get_chassis_info();

    let report = json!({
        "timestamp": jiff::Timestamp::now().to_string(),
        "gpus": gpus,
        "cpus": cpus,
        "memory": memory,
        "storage": storage,
        "chassis": chassis,
    });

    println!("{}", serde_json::to_string_pretty(&report)?);

    Ok(())
}
```

### Resource Threshold Alerting

Implement threshold-based alerting:

```rust
use all_smi::prelude::*;

struct Thresholds {
    gpu_util: f64,
    gpu_temp: u32,
    gpu_mem_pct: f64,
    cpu_util: f64,
    mem_util: f64,
    storage_util: f64,
}

fn check_thresholds(smi: &AllSmi, thresholds: &Thresholds) -> Vec<String> {
    let mut alerts = Vec::new();

    // Check GPU thresholds
    for gpu in smi.get_gpu_info() {
        if gpu.utilization > thresholds.gpu_util {
            alerts.push(format!("ALERT: {} utilization {:.1}% > {:.1}%",
                gpu.name, gpu.utilization, thresholds.gpu_util));
        }

        if gpu.temperature > thresholds.gpu_temp {
            alerts.push(format!("ALERT: {} temperature {}°C > {}°C",
                gpu.name, gpu.temperature, thresholds.gpu_temp));
        }

        if gpu.total_memory > 0 {
            let mem_pct = (gpu.used_memory as f64 / gpu.total_memory as f64) * 100.0;
            if mem_pct > thresholds.gpu_mem_pct {
                alerts.push(format!("ALERT: {} memory {:.1}% > {:.1}%",
                    gpu.name, mem_pct, thresholds.gpu_mem_pct));
            }
        }
    }

    // Check CPU thresholds
    for cpu in smi.get_cpu_info() {
        if cpu.utilization > thresholds.cpu_util {
            alerts.push(format!("ALERT: CPU utilization {:.1}% > {:.1}%",
                cpu.utilization, thresholds.cpu_util));
        }
    }

    // Check memory thresholds
    for mem in smi.get_memory_info() {
        if mem.utilization > thresholds.mem_util {
            alerts.push(format!("ALERT: Memory utilization {:.1}% > {:.1}%",
                mem.utilization, thresholds.mem_util));
        }
    }

    // Check storage thresholds
    for storage in smi.get_storage_info() {
        if storage.total_bytes > 0 {
            let util = ((storage.total_bytes - storage.available_bytes) as f64
                / storage.total_bytes as f64) * 100.0;
            if util > thresholds.storage_util {
                alerts.push(format!("ALERT: Storage {} utilization {:.1}% > {:.1}%",
                    storage.mount_point, util, thresholds.storage_util));
            }
        }
    }

    alerts
}

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    let thresholds = Thresholds {
        gpu_util: 90.0,
        gpu_temp: 80,
        gpu_mem_pct: 90.0,
        cpu_util: 95.0,
        mem_util: 90.0,
        storage_util: 85.0,
    };

    let alerts = check_thresholds(&smi, &thresholds);

    if alerts.is_empty() {
        println!("All systems nominal");
    } else {
        for alert in alerts {
            eprintln!("{}", alert);
        }
    }

    Ok(())
}
```

---

## Best Practices

### 1. Handle Missing Hardware Gracefully

```rust
use all_smi::{AllSmi, Result};

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    // Don't assume hardware exists
    let gpus = smi.get_gpu_info();
    if gpus.is_empty() {
        println!("No GPUs detected - running in CPU-only mode");
    } else {
        for gpu in gpus {
            // Process GPU info
        }
    }

    Ok(())
}
```

### 2. Use Appropriate Sampling Intervals

```rust
use all_smi::{AllSmi, AllSmiConfig, Result};

fn main() -> Result<()> {
    // For real-time dashboards: 100-500ms
    let realtime_config = AllSmiConfig::new().sample_interval(200);

    // For background monitoring: 1000-5000ms
    let background_config = AllSmiConfig::new().sample_interval(2000);

    // For one-shot queries: use default (1000ms)
    let oneshot = AllSmi::new()?;

    Ok(())
}
```

### 3. Reuse AllSmi Instances

```rust
use all_smi::{AllSmi, Result};
use std::sync::Arc;

// GOOD: Reuse single instance
fn main() -> Result<()> {
    let smi = Arc::new(AllSmi::new()?);

    // Share across your application
    let gpu_monitor = smi.clone();
    let cpu_monitor = smi.clone();

    Ok(())
}

// BAD: Creating new instances frequently
fn bad_example() -> Result<()> {
    loop {
        let smi = AllSmi::new()?;  // Don't do this!
        let _ = smi.get_gpu_info();
    }
}
```

Construction is not free, and on macOS it is the most expensive of the supported platforms: it opens an IOReport subscription, discovers the machine's SMC temperature sensors, and takes a first sample so the initial query returns real data instead of nothing. On an Apple M5 Max that is roughly 280 ms for the first instance in a process and roughly 135 ms for later ones, which reuse the sensor and channel discovery the first one paid for. Keep one instance for the life of the monitoring loop rather than building one per query.

Several instances may be alive at once, and dropping one does not disturb the others. The platform state they share is reference counted, so it is released when the last instance holding it goes away.

### 4. Handle Platform Differences

```rust
use all_smi::{AllSmi, Result};

fn main() -> Result<()> {
    let smi = AllSmi::new()?;

    for cpu in smi.get_cpu_info() {
        // Apple Silicon has special info: S+P, P+E, or S+E depending on the chip
        if let Some(ref apple) = cpu.apple_silicon_info {
            println!("S-cores: {}, P-cores: {}, E-cores: {}",
                apple.s_core_count, apple.p_core_count, apple.e_core_count);
        }

        // Generic info works everywhere
        println!("Model: {}", cpu.cpu_model);
        println!("Utilization: {:.1}%", cpu.utilization);
    }

    Ok(())
}
```

### 5. Log Initialization Errors

```rust
use all_smi::{AllSmi, AllSmiConfig, Result};

fn main() -> Result<()> {
    // Enable verbose mode in development/debugging
    let config = AllSmiConfig::new()
        .verbose(cfg!(debug_assertions));

    let smi = AllSmi::with_config(config)?;

    Ok(())
}
```

---

## See Also

- [CLI Documentation](../README.md) - Command-line interface usage
- [Architecture Overview](ARCHITECTURE.md) - Internal architecture details
- [API Example](../examples/library_usage.rs) - Full working example

---

## License

Copyright 2025 Lablup Inc. and Jeongkyu Shin

Licensed under the Apache License, Version 2.0.
