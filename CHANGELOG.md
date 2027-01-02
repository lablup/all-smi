# Changelog

[Home](README.md) · [Release downloads](https://github.com/lablup/all-smi/releases)

## v0.32.0-rc.1 (2027/01/02)

- **Breaking:** `all-smi api --processes` now exports only processes that use an accelerator. On NVIDIA, Jetson, and Tenstorrent hosts and on Windows hosts with AMD or Intel GPUs it used to export every process on the host. Set `--process-scope all`, `[api] process_scope = "all"`, or `ALL_SMI_API_PROCESS_SCOPE=all` to restore that. all-smi cannot attribute processes to Tenstorrent devices, so a Tenstorrent host needs `all` to export any (#566).
- Added `--process-command full|argv0|omit` (`process_command`, `ALL_SMI_API_PROCESS_COMMAND`) to limit the command lines in `/metrics`, `/snapshot`, and `/events`. An unknown value for this or for the scope stops all-smi with an error (#566).
- Fixed `/snapshot?include=process` returning processes from a server started without `--processes` when no recent frame existed (#566).
- Fixed container, pod, namespace, and hypervisor names with a quote, backslash, or line break making `/metrics` unparseable (#566).
- `all-smi doctor` now removes the alert webhook URL and credentials in URLs from its reports and bundles, also with `--include-identifiers`, and the invoking user's name under `sudo`. `--bundle` always writes a new file with mode 0600, replaces a symlink instead of failing on it, and refuses a directory, device, or pipe (#566).
- Remote recordings store `host:port` in their header instead of the full target URL, which could contain credentials (#566).
- Library: `api::FrameBus::new` and `run_collection_loop` take a `ProcessPolicy`, `ConfigError` has a new `Env` variant, `RedactOptions` has a new `extra_usernames` field, and `GpuReader` has a new method with a default (#566).
- Fixed vendor tools being killed at the timeout, with their output lost, when they print more than a pipe buffer (64 KiB on Linux). This left readers such as `rbln-stat`, `furiosa-smi`, `nvidia-smi`, and `lspci` empty on hosts with many devices (#560).
- Fixed background processes of a timed-out tool being left running on Linux and macOS (#560).
- Vendor tools now run from an absolute path, with the usual install directories searched before `PATH`. A copy elsewhere on `PATH` is used only when those directories have none, and a `PATH` entry that is relative, contains `..`, or contains shell characters such as parentheses is ignored (#560).
- `all-smi doctor` now checks the same `nvidia-smi`, `hl-smi`, and `rbln-stat` binaries that the readers run (#560).
- A vendor tool that hangs in the driver no longer blocks collection. After 8 runs of a command that have not ended, it is not started again until some of them do (#560).
- Fixed Intel Gaudi devices never appearing, with memory growing for as long as all-smi ran, when the first device index `hl-smi` prints is not 0 (#562).
- Intel Gaudi and Google TPU values are no longer exported forever after `hl-smi` or `tpu-info` stopped answering. Gaudi devices disappear after 15 seconds (or three collection intervals, if longer) without new data, and `tpu-info` values after 90 seconds. Both return without a restart (#562).
- Google TPU utilization is no longer reported as 0 when neither the gRPC server nor `tpu-info` answers. The TUI shows no value and the utilization series are left out (#562).
- One Gaudi card with an unreadable field no longer hides all cards. Only its own row is left out, with a warning (#562).
- `hl-smi` is now started again when an earlier start failed, when it is installed after all-smi started, and when it runs without reporting devices. Repeated failures are retried after 5 seconds, doubling to 5 minutes (#562).
- A failing `furiosa-smi`, `rbln-stat`, or `neuron-ls` is now retried after 5 seconds, doubling to 5 minutes, instead of costing a timeout on every collection (#562).
- Fixed Furiosa RNGD devices staying hidden until restart after the first `furiosa-smi` call failed (#562).
- A hanging `tpu-info` no longer delays every collection for 10 seconds about once a minute (#562).
- Repeated reader warnings are printed at most once per 5 minutes each, with a count of the ones left out (#562).
- Exiting no longer hangs on an `hl-smi` that is stuck in the driver (#562).
- Processes that an exited `hl-smi` leaves behind are now stopped before it is started again (#562).
- One hanging subcommand of a vendor tool no longer stops the other subcommands of that tool from running (#562).
- Removed the HTTP request to the cloud metadata address at startup. EC2 is now recognised from the DMI vendor strings, and `AWS_METADATA_CHECK_ENABLED` has no effect (#560).
- EC2 and Google Cloud instances on which `systemd-detect-virt` answers `amazon` or `google` are now labelled `AWS EC2` and `Google Cloud`. This also changes the labels of the `all_smi_virtualization_info` metric (#560).
- Fixed `view --ssh` ignoring hashed `known_hosts` entries. `--ssh-strict-host-key accept-new` now rejects a changed key for a host known through a hashed entry, and the default `yes` accepts the key saved there (#561).
- `view --ssh` now rejects keys on `@revoked` lines in `known_hosts`, under `yes` and `accept-new` (#561).
- `accept-new` no longer adds a host while `known_hosts` has entries that might cover it but cannot be evaluated (#561).
- Fixed `known_hosts` entries that carry a key comment never matching the key a server presents, and new entries being appended to the last line of a file without a final line break (#561).
- `known_hosts` host names now match without regard to case, `--ssh-known-hosts` expands a leading `~`, and a dangling symlink at that path is refused on every platform (#561).
- Fixed `all-smi record --max-files 1` exiting with "File exists" at the first rollover. The active file is now removed and started again (#569).
- `record` now flushes its output about every 5 seconds, so a killed recorder loses seconds of frames instead of everything still in its buffers (#569).
- `view --replay` now plays a `.zst` or `.gz` recording that was cut off by a crash up to its last complete frame and then says that it is cut off, instead of ending with a read error. A file without any frame or header is refused with an error, also when it is not compressed (#569).
- Terminal control characters, bidirectional overrides, and invisible format characters are now removed from process command lines, mount points, SSH device rows, replayed recordings, and scraped labels before the TUI shows them. Command lines are cut at 4096 bytes and other strings at 1024 (#564).
- `view --ssh` keeps at most 256 devices per host and reads non-finite and negative numbers from `nvidia-smi` and `rocm-smi` as missing (#564).
- `view --ssh` rejects a target whose user part contains whitespace or control characters (#564).
- Fixed the TUI exiting when the process list was scrolled sideways with the CPU% or VRAM sort active or with multibyte text in a user name or command line, and when the help popup was opened at some terminal widths (#570).
- Horizontal scrolling of the process list now stops at the end of the longest command, and rows with double-width characters such as CJK and emoji stay aligned (#570).
- The process list shows percentages of 1000 or more without decimals and priorities of -100 or lower as `rt`, and the sort arrow no longer shifts the header, so the columns stay aligned (#570).
- Host and device names, the Users tab, vGPU and MIG rows, and the connection-lost box also stay aligned with double-width characters, and the help popup keeps its right border at every width (#570).
- The whole TIME+ header is now clickable, and an invalid regex in the filter bar shows a one-line reason instead of shifting the screen (#570).
- TUI totals no longer overflow for extreme values from a remote host or a recording (#570).
- Fixed devices getting no energy accounting for the rest of the run once 10,000 had been seen. Devices idle for an hour are now dropped when 5,000 or more are tracked, API mode keeps their totals in the WAL, and reaching the limit is reported (#568).
- Fixed a recorded energy total being lost on restart when the device limit was reached before its device appeared (#568).
- Pinned the hash that identifies devices in the energy WAL, so a future Rust release cannot orphan the recorded totals. Existing files stay valid in both directions (#568).
- On Unix, a second `all-smi api` on the same energy WAL no longer writes to it. It waits up to 6 seconds for the first one to shut down, then logs a warning and starts from the recorded totals (#568).
- Moving the energy WAL from `~/.cache` to a newly configured cache directory is skipped while a running all-smi on Unix uses the file (#568).
- Fixed `all-smi api` serving frozen readings with `all_smi_up 1` when a driver call or vendor tool hangs. Each section now has a timeout, 30 seconds by default. The collection cycle that meets the hang waits for it, then the section is left out of `/metrics`, `/snapshot`, and `/events` until the call returns and the others are current again. A reader that is slower than the timeout but returns causes that wait repeatedly; `ALL_SMI_API_SECTION_TIMEOUT_SECS` shortens it (#572).
- `all_smi_up` is `0` and `/-/ready` answers 503 when no collection cycle completes any more, not only before the first one. `/metrics` then carries no device series (#572).
- Added `all_smi_last_collection_timestamp_seconds`, `all_smi_collection_duration_seconds`, and `all_smi_collection_section_errors_total` to `/metrics` (#572).
- `all-smi api` exits with status 1 when its collection loop ends, so that the service manager restarts it (#572).
- Fixed `/snapshot` requests waiting without limit, and each starting another probe of the devices, when a driver hangs before the first collection cycle. They now get 503 after about 5 seconds plus one interval (#572).
- Fixed `all-smi api` not exiting after a shutdown signal while a driver call hangs (#572).
- Energy used while a section gives no answer for longer than `gap_interpolate_seconds` is no longer charged at the last power reading in API mode (#572).
- The interval of `api`, `local`, and `view` must be 1 to 3600 seconds. `--interval` rejects other values. In the config file and the environment they are moved to the nearest limit with a warning, which includes the `0` that `config init` described as adaptive: omit the key for that (#572).
- Library: `run_collection_loop`, `ApiState::new`, `ExporterStatusMetricExporter::new`, and `metrics_handler` take the collection health, `MetricsRenderInputs` has a new `collection` field, and `api::build_router` returns the server's router (#572).
- On Linux and macOS, root now skips a discovered config file, with a warning, when another user could have written it. This affects `sudo all-smi` with a preserved `HOME`; use `sudo -H`, `--config`, or the machine-wide file instead. `all-smi config path` shows what was skipped and why, and `sudo all-smi config init` no longer writes into another user's home (#575).
- `all-smi config validate` without a path now checks the file that all-smi would load, not always the per-user one (#575).
- On Linux, the AMD companion library and `librocm-core` under `ROCM_PATH` are refused when a part of the path belongs to another user or is writable by a non-root group. A companion installed with the program is accepted when the same owner or group controls the program, so Homebrew, an unpacked archive, and a build tree keep working. A copy in `/usr/local/lib/all-smi` is refused where `/usr/local/lib` is group-writable and all-smi itself is installed outside `/usr/local` (#575).
- The energy WAL, the Intel energy cache, and users-CSV exports no longer use a cache directory that is a symlink. As root they also refuse one that another user controls, and the WAL counters then stay in memory (#575).
- On Windows, the Level Zero loader is loaded only from System32, and NVML only from System32 or the NVSMI directory. A copy found only through `PATH` is no longer used (#575).
- On Windows, `service install` now protects the service data directory: standard users can no longer read the service logs, and a directory that another account controls is refused. The service ignores a `config.toml` or `energy.wal_path` that another account can change (#567).
- After an upgrade on Windows, run `all-smi service install` once for a service that uses `--service-user`. Until then it runs without its config and log files (#567).
- `view --ssh` no longer waits for the slowest host before it updates. Each update takes at most 4 seconds and shows the latest result of every host, and a slow host keeps connecting in the background (#565).
- `--ssh-timeout-secs` now also covers SSH authentication. A server that stalled there held the attempt for 60 seconds or longer. An abandoned attempt also closes its socket at once (#565).
- `view --ssh` now backs off from failing hosts, from 2 seconds up to 60 seconds. After a rejected login, a rejected host key, or a missing private key it waits at least 5 minutes, instead of sending a login attempt on every update (#565).
- An SSH target given more than once in `--ssh` or `--ssh-hostfile` now gets one tab and one connection (#565).
- The tab bar now scrolls far enough to keep the selected tab visible when labels are longer than the host names (#565).
- `view --ssh` probes hosts without a usable tool, or whose probe timed out, again every 60 seconds, and notices when their connection is gone. A host whose probes all time out is no longer shown as connected (#565).
- The tab of an SSH host that is not connected now shows its state, such as `auth-failed` or `backing-off`, and the error, including why a host key was rejected (#565).
- `--ssh-hostfile` is never read past its 10 MiB limit (#565).
- A panic in the AMD driver library no longer ends all-smi. The shipped `liball_smi_amd.so` is now built so that its panic guards work, and one card is missing from one reading instead (#571).
- An AMD GPU whose render node cannot be opened is now skipped with a warning and no longer hides the other AMD GPUs (#571).
- Building the AMD companion in release mode now needs `CARGO_PROFILE_RELEASE_PANIC=unwind` and stops with an error without it. `cargo build --release --workspace` is affected as well (#571).
- Fixed Intel GPU readings from Level Zero staying empty until restart after a driver reload or a display-driver reset, or when the Level Zero loader library was installed after all-smi started (#571).
- On Windows, `all-smi api` now finds an NVIDIA GPU whose driver became ready after it started. It looks again after 1 minute, doubling to 15 minutes (#571).
- Fixed Mac temperatures staying absent until restart when the first search for SMC sensors failed or missed some. On Intel Macs, an SMC that could not be opened is tried again every minute (#571).
- Fixed Linux hosts being treated as containers when all-smi runs in a systemd service or login session, which reported one CPU socket on multi-socket machines. A cgroup without a CPU, memory, or cpuset limit no longer counts as a container unless something else marks it as one (#571).
- Podman containers are now recognised also when they have a cgroup namespace of their own, so `podman run --memory` and `--cpus` limits are reported (#571).
- Fixed used memory wrapping to a huge value when `/proc/meminfo` reports more available than total memory, and a malformed cpuset range using gigabytes of memory (#571).
- Library: removed `NativeMetricsManager::start` on macOS, which never delivered data and made `shutdown` hang. Use `collect_once` (#571).
- **Breaking:** with `ALL_SMI_AUTH_TOKEN` set, `view` and `record --source remote` no longer contact `http://` or bare `host:port` hosts other than loopback, because the shared token would cross the network in cleartext. Their tabs show `insecure-auth`, and `record` stops with an error when no other host is left. Use `https://`, or set `ALL_SMI_ALLOW_INSECURE_AUTH=1` to restore the old behavior (#576).
- **Breaking:** `view` and `record --source remote` no longer follow HTTP redirects. A host that answers with one is shown as disconnected with a message to configure the final URL (#576).
- **Breaking:** more than 1000 entries in `--hosts` are now an error, and `--hosts` and a hostfile together are cut at 1000 with a warning (#576).
- A remote host can no longer change the connection state on another host's tab, or put chassis, topology, vGPU, or MIG rows there, by reporting that host's name or GPU UUIDs. Disks of hosts that report the same hostname no longer hide each other. GPU and CPU energy of remote hosts is now counted per configured endpoint. The view keeps these totals only in memory, so no recorded total changes (#576).
- Utilization and power readings from remote hosts, over HTTP and SSH, are limited to 100% and 100 kW, so a broken exporter can no longer fill the TUI with digits (#576).
- Remote modes now raise the limit of open files as far as the hard limit allows. With more HTTP hosts than fit, or a hostfile that could grow past the limit, connections are closed after use and fewer hosts are contacted at once. A warning is printed before the TUI starts when the hosts known then do not fit. `view --ssh` exits with an error that names the limit (#576).
- Hosts that were still waiting for a connection slot at the end of a refresh are no longer counted as failing and backed off, and the next refresh starts with them (#576).
- `view` and `record --source remote` warn at startup when a configured proxy would read the token on its way to a loopback host (#576).
- Errors about invalid remote hosts no longer print credentials in the URL, and the warning about loopback and private addresses is printed before the TUI starts instead of into it (#576).
- The tab of an HTTP host that is not connected now shows the reason, also while all-smi backs off from it. Hostfile errors and warnings are printed before the TUI starts, and an unreadable `--hostfile` exits with an error (#576).
- **Breaking:** `sudo all-smi service install` now refuses an executable that an account other than root (Administrators on Windows) can replace, such as one in a home directory, a build tree, or a Homebrew prefix. Install from a root-owned copy, for example in `/usr/local/bin`, or pass the new `--allow-untrusted-path`. `--user` installs are not affected, except for root. Installed services keep running from the old path, so install them again from a protected copy (#578).
- `all-smi api` no longer logs every request by default. The default filter is now `all_smi=info,tower_http=warn`; set `RUST_LOG=all_smi=debug,tower_http=debug` for the previous one (#578).
- The macOS service now logs to `all-smi.<date>.log`, with daily rotation and 14 files kept, instead of an ever-growing `all-smi.log`, which keeps only startup messages, reader warnings, and panics. With `--service-user`, the files go to a directory of that account below `/var/log/all-smi`. Run `service install --now` again to switch an existing service. The new variable `ALL_SMI_LOG_DIR` does the same for any `all-smi api` (#578).
- The systemd unit now also restricts system calls, socket types, namespaces, and access to kernel settings, and limits the service to 1 GiB of memory, 1024 tasks, and 4096 open files. The packaged unit runs without capabilities. See [Sandbox and limits](docs/services.md#linux-systemd) if a vendor tool stops working (#578).
- `service install --service-user` on Linux now refuses account names with characters other than ASCII letters, digits, `_`, `-`, and `.` (#578).
- `all-smi api` without a terminal no longer runs `sudo -n -v` at startup, rejected `/events` subscriptions are logged at most once a minute, and `503` answers are no longer logged as errors. An empty `ALL_SMI_API_MAX_SSE_SUBSCRIBERS` means the default (#578).
- Added `--bind` (`[api] bind`, `ALL_SMI_API_BIND`) to choose the address `all-smi api` listens on, IPv6 included. The default is still `0.0.0.0`, now with a warning at startup when no token is set. An invalid address stops all-smi with an error (#563).
- Added an optional bearer token for `/metrics`, `/snapshot`, and `/events` on TCP: `ALL_SMI_API_AUTH_TOKEN_FILE` (`[api] auth_token_file`) or `ALL_SMI_API_AUTH_TOKEN`. `/-/ready` and the Unix socket need none, and an unusable token source stops the server (#563).
- Added `ALL_SMI_API_ALLOWED_HOSTS`, which limits the `Host` values that `all-smi api` answers (#563).
- `all-smi api` now closes connections that send no request headers for 30 seconds, which includes idle keep-alive connections, and connections whose client takes no data for 30 seconds. It keeps at most 512 connections open, of which 16 are reserved for the Unix socket when both listeners are used. `ALL_SMI_API_MAX_CONNECTIONS` changes the limit (#563).
- **Breaking:** `all-smi api` now exits with status 1 when a config file exists but cannot be read, for example because it is a symlink, and it would serve the network without a token. It used to start with the defaults. Fix the file, use `--bind 127.0.0.1`, or set a token through the environment (#563).
- `auth_token` and `allowed_hosts` in the `[api]` section are now errors that name the right setting, and a config file that cannot be looked for because of directory permissions is reported (#563).
- `?heartbeat=` of `/events` is now at most 60 seconds (#563).
- `all-smi api` raises its soft limit on open files and warns when the connection limit does not fit in it (#563).
- The default path of `--socket` changed for users other than root on Linux and for everyone on macOS, where it was `/tmp/all-smi.sock`. It is now in `$RUNTIME_DIRECTORY` under systemd, `/var/run` as root, `$XDG_RUNTIME_DIR`, or a private directory below the temporary directory. The log names it. Pass `--socket /tmp/all-smi.sock` for the old path (#563).
- `all-smi api` no longer deletes a file at the socket path that is not a socket, nor the socket of a running server. When the Unix socket cannot be opened, the TCP listener now serves anyway, and the other way round (#563).
- `all-smi api` now exits with status 1 when it cannot listen anywhere, for example because the port is in use, so that the service manager restarts it (#563).
- The `/events` subscriber cap is now exact, and waiting `/snapshot` requests no longer count towards it (#563).
- Library: `api::build_router` takes an `api::admission::Admission`, `build_sse_stream` takes the stream's slot, and `ApiArgs`, `ApiSettings`, and `ApiSection` have new fields, and `Settings` has `unreadable_file` (#563).
- `snapshot --format csv` no longer prints control characters from device, process, or mount names: a tab or line break becomes a space and others are removed, so every row is one line. JSON output escapes the ones that a terminal may act on. The host list that `view` finds in a Backend.AI cluster is cleaned as well (#564).
- Sorting by utilization, power, CPU%, MEM%, or GPU% now puts rows without a valid reading at the low end instead of leaving the order undefined (#570).
- Terabyte and petabyte values and process IDs with more than 7 digits no longer shift the columns after them, and a memory bar without a known total is empty instead of full (#570).
- Alerts now track devices per host, so GPUs with the same UUID on two hosts no longer share one alert state or flash together (#576).
- The TUI now shows a notification when `tpu-info` cannot be started or times out and the gRPC server does not answer (#562).
- `all-smi doctor` now looks for `furiosa-smi` where the reader does, and runs `sw_vers` by absolute path (#560).
- `all-smi record` without an output path now refuses a default directory that is a symlink or, as root, one that another user controls. Name the file with `--output` to record there (#575).
- On Windows, an elevated all-smi now skips the machine-wide config file, with a warning, when an account other than SYSTEM, Administrators, or TrustedInstaller owns or can change it or its directory (#575).
- On Windows, the Ryzen Master library is now found, also by `all-smi doctor`, when Program Files is not on drive C (#575).
- The Users tab no longer blames the filter when no host reports any process (#566).
- With a collection interval longer than 60 seconds, `hl-smi` now runs every 60 seconds instead of every 3. Library clients that sample more often than once a second now get it every second (#572).
- Library: `RecorderOptions` has a new `default_output_dir` field, `Alerter::flash_visible` takes the `GpuInfo`, and `doctor::exec::which` is gone (#560, #575, #576).
- The TUI no longer copies all collected data on each key press, only when new data, an alert, or an energy reset arrives, and sorting GPUs no longer parses their index on every comparison (#577).
- `view --replay` now limits its cache of decoded frames to 256 MiB as well as 1024 frames, so a recording with very large frames no longer fills the memory. Stepping back past the cached frames reads the file again. A line over the 16 MiB limit is now skipped without being read into memory, and a step back no longer stops early at a long run of damaged lines (#577).
- `all-smi api --processes --process-scope all` on Linux now reads the whole process table on every fifth collection, or after 15 seconds, and samples the known processes in between. A new process without an accelerator can appear up to four collections, or about 15 seconds, later than before (#577).
- On Linux with Intel GPUs, all-smi looks for new GPU processes every 5 seconds instead of on every collection. A new one, and its share of the memory use on `xe` kernels that do not report it, appears up to 5 seconds late. The API server no longer keeps exited Intel GPU processes in memory (#577).
- The AMD reader reads only GPU processes instead of all of them, and their full command line is now shown instead of the process name in brackets. `all-smi api --processes` exports it as well; `--process-command argv0` or `omit` limits it (#577).
- `/snapshot` and `/events` serialize their bodies outside the async workers, at most four at a time, and `/snapshot` no longer copies the body for each request. The bodies of a frame are freed when the next one is published, and frames hold at most 4 KiB of each command line, of which 256 bytes are exported, so the count in the truncation marker covers at most those 4 KiB (#577).
- Library: `FrameBus::body_for` is async and returns `BodyError`, `AppState` has a new `heavy_version` field, `ReplayFrame` has a private field, and `process_list::ProcessTable` and `refresh_rows_for_pids` are new (#577).
- Corrected the Windows service instructions to reset permissions on the energy WAL directory before granting access (#599).
- Pinned the Rust toolchain used by CI and release builds (#583).
- Added automated checks for dependency advisories and untrusted sources (#583).
- Separated compilation, signing and release uploads into jobs with distinct permissions (#586).
- Required successful build attestations before promoting a release (#586).
- Added a CycloneDX dependency list to the release workflow (#586).
- Changed Debian packaging to use the tag recorded by the triggering release run (#586).
- Restricted Homebrew updates to a GitHub App token scoped to the tap repository (#602).
- Raised the minimum Rust version for source builds and the AMD plugin to 1.101 (#603).
- Updated the Launchpad build toolchain to Rust 1.101 (#600, #603).
- Updated `zbus` and `zvariant` to address security advisories (#603).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.31.3...v0.32.0-rc.1)

## v0.31.3 (2026/12/27)

- Added the Home and End keys to the GPU list, the process list, and the Users tab. The TUI help listed them, but nothing handled them (#559).
- Fixed Down and Page Down moving past the last visible process while the GPU process filter or a filter query hides rows, which could leave the list blank (#559).
- Corrected the energy counter name in the CLI help to `all_smi_energy_consumed_joules_total` (#559).
- Added the `snapshot`, `record`, and `doctor` commands, the SSH, replay, alert, and config options, and the current key bindings to the man page (#559).
- Corrected `API.md`: device labels are `gpu`, `instance`, `gpu_uuid`, and `gpu_index`, series that all-smi does not export are gone, and the AWS Neuron, process, and missing CPU and chassis series are listed (#559).
- Updated the developer, testing, architecture, and PPA guides to match the current code (#559).
- Fixed source package signing for the Launchpad PPA on Ubuntu 26.04 runners (#558).
- Moved the container tests to Rust 1.97, the minimum version all-smi builds with (#558).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.31.2...v0.31.3)

## v0.31.2 (2026/12/24)

- Fixed energy totals no longer being saved for the rest of the process when the WAL file could not be opened once, which happened on Windows while another process briefly held it. all-smi now waits up to a second on Windows, keeps the energy pending, and tries again on every flush and at shutdown (#555).
- Fixed WAL compaction deleting energy records that were not read at startup or that another process added while the file was not available (#555).
- Fixed energy records written after a crash in the middle of a write being misread on the next start (#555).
- Fixed the API server not exiting, and not saving the last energy readings, while an `/events` client was connected. Open requests now get 3 seconds to finish after a shutdown signal (#555).
- Energy WAL files with more than 1,000,000 records are now read completely instead of being cut off (#555).
- Updated `russh` to 0.67.1 for the SSH transport. It closes the connection when a server changes its host key during a session, rejects channels the server opens (GHSA-m769-ww2m-fh88), and no longer offers the `diffie-hellman-group15` to `group18` key exchanges by default (#556).
- Updated `windows` to 0.101.0 for the Windows GPU, CPU, and memory readers (#556).
- Refreshed all other dependencies, including `tokio` 1.55.0, `rustls` 0.23.49, `openssl` 0.10.83, `aws-lc-rs` 1.20.0, `ml-kem` 0.3.8, and `tar` 0.4.47 (#556).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.31.1...v0.31.2)

## v0.31.1 (2026/12/24)

- Updated `serde_json` to 1.0.157 for RUSTSEC-2026-0649, RUSTSEC-2026-0650 (stack overflow when parsing untrusted input), and RUSTSEC-2026-0659 (#554).
- Replaced the yanked `ecdsa` 0.17.0, `p521` 0.14.0, and `serde` 1.0.229 (with `serde_core` and `serde_derive`) with `ecdsa` 0.17.1, `p521` 0.14.1, and `serde` 1.0.230 (#554).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.31.0...v0.31.1)

## v0.31.0 (2026/12/24)

- Fixed the integrated Radeon of a Ryzen APU reporting package power as GPU power on Windows (114 to 261 W at 0% utilization on a Ryzen 9 9950X3D) and being labelled `Variant = Discrete` when the BIOS reserves 1 GiB or more for it. AMD adapters are now classified by the driver (`ADL2_Adapter_ASICFamilyType_Get`) instead of by dedicated-memory size, and discrete Radeon cards keep their power reading. Behavior change: AMD APUs on Windows have no GPU power series, so `all_smi_gpu_power_consumption_watts` is omitted for them, and snapshots carry the existing `-1.0` marker with `Source: Power` set to `unavailable`. Where the APU is the only GPU, the series derived from GPU power go with it: `all_smi_chassis_power_watts`, unless the chassis has a reading of its own, and `all_smi_energy_consumed_joules_total` for the GPU and that chassis. The TUI shows `N/A` instead of 0 W for package power when no local GPU has a power reading. Memory figures are unchanged. `all-smi doctor` shows the driver's classification in `amd.adl.sensors` and `amd.adl.per_adapter` (#550).
- Fixed Apple Silicon CPU power reading 0 W on Macs where macOS does not publish the `Energy Model` counters. Those counters advance only while a process with a private Apple entitlement samples them, so without one they stay frozen, and on M6 there is no CPU counter at all. all-smi now detects this and estimates CPU power from the `PMP` energy histograms where the chip has them (measured on M4, M5 Max, and M6; M5 Ultra has them too). No sudo and no external process is involved. Hosts whose counters are live keep the reading they had, and never open the second source (#549).
- Behavior change: a power rail without a reading is now absent instead of 0 W. On Macs that publish no counters and have no `PMP` energy histograms (M1 Ultra, M2 Max, and M3 Ultra among those checked) that covers CPU power; ANE power has no second source, so it is absent wherever the counters are not published. `all_smi_cpu_power_consumption_watts`, `all_smi_chassis_cpu_power_watts`, `all_smi_ane_utilization`, `all_smi_ane_power_watts`, and `all_smi_chassis_ane_power_watts` are omitted, the TUI hides the value or shows `N/A`, and snapshots carry `null` for CPU power and the existing `-1.0` marker for `ane_utilization`. `all_smi_combined_power_watts` and `all_smi_chassis_power_watts` are omitted when CPU power is unknown, instead of reporting GPU power as the total, and are CPU + GPU when only the ANE is unknown. The first ~2 s after start, before a live counter has published twice, are absent for the same reason. `all_smi_energy_consumed_joules_total` leaves out CPU and chassis time without a power reading once it exceeds `gap_interpolate_seconds`, instead of charging the last reading for it (#549).
- Fixed CPU, ANE, and DRAM power reporting an average over many minutes as the current value when a counter that had not been published for a while was published once (#549).
- Fixed the macOS native collection keeping its IOReport subscription after a client was dropped, which leaked a mach port and about 16 KB per client (#549).
- Fixed energy WAL compaction discarding the replayed total of a device that has had no power reading since the restart, so its `all_smi_energy_consumed_joules_total` started again from zero (#549).
- Fixed `Total Power` of a cluster with Macs collected over SSH showing the package power of the first Mac alone instead of the sum over all hosts (#549).
- Breaking (library API): on macOS, `cpu_power_mw`, `gpu_power_mw`, `ane_power_mw`, and `combined_power_mw` of the collection that `device::macos_native::manager::NativeMetricsManager` returns are `Option<f64>` instead of `f64` (#549).
- Replaced the unmaintained `chrono` (RUSTSEC-2026-0543) with `jiff` 1.1. Timestamp strings in snapshots, recordings, exports, and webhook payloads keep their formats. Breaking (library API): public timestamp fields that were `chrono::DateTime` are `jiff::Timestamp` or `jiff::ZonedDateTime`, among them `MockData::timestamp` (#545).
- Refreshed dependencies, including `curve25519-dalek` 5.1.0 for RUSTSEC-2026-0620 and `pin-project-lite` 0.2.19 in place of the yanked 0.2.18 (#545, #546).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.30.0...v0.31.0)

## v0.30.0 (2026/12/02)

- Fixed the Tenstorrent limit gauges exporting raw registers: `all_smi_tenstorrent_tdp_limit_watts` and `all_smi_tenstorrent_tdc_limit_amperes` now report the limit packed in the upper 16 bits (for example 160 instead of 10485905), falling back to the Blackhole `tdp_limit_max` / `tdc_limit_max` tags, and `all_smi_tenstorrent_thermal_limit_celsius` reports the low half of `thm_limits` as tt-smi does. Each is omitted when the firmware reports no limit (#539).
- Behavior change: `tdp_limit`, `tdc_limit`, `thermal_limit` and `dram_speed` are no longer `all_smi_gpu_info` labels on Tenstorrent devices; they ship only as their own series, so the identity series no longer churns with the power reading (#539).
- Fixed the Tenstorrent ARC firmware version dropping its major byte: `arc_fw_version`, `lib_version` and `all_smi_tenstorrent_arc_firmware_info` show `2.25.0.0` instead of `25.0.0`, and Blackhole, which leaves the register empty, no longer shows `0.0.0` (#539).
- Behavior change: Tenstorrent Wormhole total memory and TDP are per ASIC, as each n300 appears as its local ASIC: n150 reports 12 GiB (was 48 GiB) and 160 W, n300 reports 12 GiB (was 96 GiB) and 150 W (was 300 W), so the power term of n300 utilization, which divides power by the TDP, doubles and utilization reads higher for the same power (#539).
- `all-smi-mock-server` now serves what a real host of each platform serves: the same series, label keys and order, label value formats, and family order as `all-smi api`, with values that keep the real readers' relationships (Furiosa card utilization equals the mean of its per-PE rows, Apple chassis power equals the component sum, Jetson GPU memory equals host memory, and so on). Series no real exporter emits are gone, `all_smi_gpu_info` carries each reader's detail labels, every platform gains `all_smi_up`, `all_smi_build_info`, the Linux or Apple CPU and memory families and the energy counter, the disk family is reduced to total and available, device names and memory sizes follow real hardware (Rebellions, Gaudi and Apple mocks no longer report as an NVIDIA B200), and `--platform amd` no longer serves raw template placeholders.
- Behavior change: Furiosa card utilization on the `furiosa-smi` CLI path is now the average of the PE readings, as on the furiosa-smi-rs path, instead of the busiest PE, so CLI-path card numbers drop when PEs are unevenly loaded. Non-finite PE readings are ignored and each reading is clamped to 0-100 before averaging on both paths (#536).
- Added per-PE Furiosa utilization: both collection paths store each PE as `pe_utilization_<core>` in the device detail, exported as the `all_smi_furiosa_pe_utilization_percent` gauge (one row per PE, `pe` label), carried to `all-smi view` remotes, shown as a `PE` row under each Furiosa device in the TUI (truncated with `+N more` on narrow terminals), and present in `all-smi snapshot` JSON and CSV (`detail.pe_utilization_0`). The keys never become labels on `all_smi_gpu_info` (#536).
- Removed the Furiosa vendor series that read detail keys no Furiosa reader writes and so were never emitted: `all_smi_furiosa_device_info`, `all_smi_furiosa_chip_info`, `all_smi_furiosa_driver_info`, `all_smi_furiosa_utilization_percent`, `all_smi_furiosa_compute_utilization_percent`, `all_smi_furiosa_memory_used_bytes`, `all_smi_furiosa_memory_total_bytes`, `all_smi_furiosa_clock_mhz`, `all_smi_furiosa_memory_clock_mhz`, `all_smi_furiosa_status` and `all_smi_furiosa_ready`. The generic `all_smi_gpu_*` series carry those readings; `all_smi_furiosa_firmware_info` stays (#536).
- Fixed Furiosa RNGD memory showing the fixed 48 GiB constant and 0 used on furiosa-smi 2026.x, which reports `memory.used_size` and `total_size` directly under `memory` instead of under `memory.DRAM`. Both layouts are read now, and a malformed flat size no longer drops the whole `furiosa-smi status` list (#534).
- Breaking (library API): removed the unused architecture scaffolding that had no implementations. The removed paths are `all_smi::traits::{collector, exporter, renderer}` with their re-exports from `all_smi::traits`; `DynamicMockGenerator`, `ProcessMockGenerator`, `MockProcess`, `MockGeneratorFactory`, `MockGeneratorBuilder`, `TemplateEngine` and `ValueGenerator` from `all_smi::traits::mock_generator`; `all_smi::metrics::{coordinator, aggregator}`; the empty `all_smi::ui::renderers::{CpuRenderer, GpuRenderer, MemoryRenderer, StorageRenderer, ChassisRenderer}` structs; and `all_smi::common::config::AppConfig::{PROGRESS_BAR_LABEL_WIDTH, PROGRESS_BAR_BRACKET_WIDTH, PROGRESS_BAR_TEXT_WIDTH}`, which only the binary's deleted `common::progress_bar` module read. `MockGenerator` and its support types stay (#522).
- Removed the unconnected Google TPU PJRT backend and the unused TPU helpers. This is a breaking change for Linux library consumers only; all-smi itself never called these items, and TPU detection and metrics (sysfs, `tpu-info`, and the libtpu gRPC runtime metrics) are unchanged. Removed: the module `all_smi::device::readers::tpu_pjrt`; the `tpu_grpc` functions `get_tpu_metrics_grpc`, `get_tpu_metrics_grpc_sync`, `is_grpc_server_available`, `get_hlo_queue_size`, `get_hlo_queue_size_sync`, `get_hlo_execution_timing` and `get_hlo_execution_timing_sync` (use `collect_tpu_grpc_sync`); the `TpuInfoRunner` methods `is_grpc_available` and `request_refresh`; the `SysfsTpuInfo` fields `path`, `vendor_id` and `temperature`; and the `device::common::constants::google_tpu` constants `TPU_V2_HBM_BYTES` through `TPU_V7_IRONWOOD_HBM_BYTES` and `GOOGLE_VENDOR_ID_SHORT` (#523).
- Breaking (library API): removed dead code that neither the binary nor the library called, and moved test-only helpers behind `cfg(test)`. Every remaining `allow(dead_code)` or `allow(unused_imports)` in `src` is now scoped to the targets that need it or names its consumer. Removed public items: the `device::common::constants` constants `BYTES_PER_TB`, `MILLIWATTS_PER_WATT`, `ABSOLUTE_ZERO_CELSIUS`, `MAX_SAFE_TEMPERATURE_C`, `MHZ_PER_GHZ`, the `DEFAULT_*` value, process and suffix constants, `DEVICE_ID_PREFIX_NPU`, `DEVICE_ID_PREFIX_GPU` and the `furiosa` module; `device::common::parsers::parse_with_default`; `device::common::validation::validate_command_path`; `DeviceError::Timeout`; `device::container_info::MemoryStats` with `ContainerInfo::get_cpu_usage_from_cgroup`, `get_detailed_memory_stats` and the `cgroup` and `memory_usage_bytes` fields; the `device::readers::common_cache` items `StaticDeviceInfoExt`, `PlatformData`, `CacheInitializer`, `get_or_init_library_version`, `DeviceStaticInfo::new` and `PciInfo`; `intel_gpu_fdinfo::{build_intel_process_infos, build_intel_gpu_rows}` (use `intel_process_infos_from_usages` and `intel_gpu_rows_from_usages`); `nvidia_hardware::{gpm_is_supported, collect_gpm_metrics}`; the `LevelZeroProbe::compiled_in` field; `device::readers::nvidia::get_nvml_status` (use `get_nvml_status_message`); `TenstorrentReader::with_config` and `invalidate_cache`; `device::types::ProcessInfoResult`; `MetricBuilder::comment` and the NPU `status_values::{ERROR, UNKNOWN}`; the `api::handlers::snapshot::filter_snapshot_value` re-export; `doctor::Severity`, `doctor::exec::exec_stdout_ok`, `doctor::bundle_path`, `CheckResult::fix`, `Check::severity_on_fail` and `CheckCtx::include_identifiers`; `WalWriter::path`; `NetworkClient::with_auth_token`; the `ConnectParams` fields `strict_host_key` and `known_hosts`, and `SshSession::close` and `target`; `SnapshotOptions::from_args`; the `AppConfig` constants `EVENT_POLL_TIMEOUT_MS`, `DEFAULT_UPDATE_INTERVAL_SECS`, `DASHBOARD_ITEM_WIDTH`, `DEFAULT_TERMINAL_WIDTH`, `DEFAULT_TERMINAL_HEIGHT`, `LINUX_PAGE_SIZE_BYTES` and `LINUX_JIFFIES_PER_SECOND`, and `EnvConfig::max_concurrent_connections`; `parsing::common::to_bytes`; `utils::system::calculate_adaptive_interval` and `utils::test_helpers::should_skip_sudo_tests`; the modules `ui::renderers::widgets::tables` and `ui::renderers::energy_renderer`, `widgets::gauges::render_gauge` with `GAUGE_LOW_COLOR` and `GAUGE_MINIMAL_COLOR`, the `ui::renderers::widgets::get_utilization_block` and `widgets::gauges::draw_bar` re-exports (use `widgets::gauges::get_utilization_block` and `ui::widgets::draw_bar`), the `ui::filter_dsl` re-exports `Field`, `ParseError` and `Value`, the `ui::layout` items `calculate_progress_bar_layout`, `calculate_table_columns`, `ProgressBarLayout`, `ColumnSpec`, `StandardColumns` and the unread `ContentArea` and `GpuDisplayParams` fields, `ui::tabs::{calculate_tab_visibility, TabVisibility}`, `remote_sparkline_panel::PANEL_ROWS`, the `BarSegment` constructors `cpu_low_priority`, `cpu_normal`, `cpu_kernel`, `cpu_virtualized` and `swap_used`, the `EdgeClass::NvSwitch` and `EdgeClass::PcieSameRoot` variants, the topology layout `used_width` field, and `ViewState::gpu_scroll_offset`. Now test-only: `intel_gpu_fdinfo::{collect_intel_gpu_processes, sum_vram_by_card_from_fdinfo}`, the `intel_gpu_sysfs` readers `read_temperature_celsius`, `read_power_watts`, `read_energy_uj` and `read_fan_rpm` (the `_in` forms stay public), `GenericChassisReader::update_gpu_power`, `SshFallbackPolicy::any_enabled`, `BufferWriter::reset`, the `UsersRenderResult::visible_rows` field and `print_chassis_energy_row` (#524).
- The `all-smi` binary now links the `all_smi` library instead of compiling its own copy of every module, so each module and its unit tests are compiled once. Library API changes: the new modules `all_smi::view` and `all_smi::record` and the module `all_smi::common::cache_migration` are public under the `cli` feature but `#[doc(hidden)]` and not a stable API; `all_smi::common` is now backed by `src/common/mod.rs` with the same public items as before; `LocalCollector::new` and `Replayer::next` in those hidden modules are `pub(crate)`. A `default-features = false` build compiles none of these modules (#525).
- Fixed `all-smi record` spinning when given an interval of zero: intervals shorter than 100 ms are raised to 100 ms before the header is written, and `interval_ms` reports the real cadence (#531).
- Library consumers that build with `default-features = false` no longer compile the CLI-only dependencies (clap, crossterm, axum, reqwest, russh and the rest of the `cli` feature), which cuts their build time; the `all-smi` binary is unchanged (#519).
- The library-only build (`--no-default-features`) now compiles and runs its test suite, and CI runs `cargo test --no-default-features --lib --tests` so that configuration stays green (#533).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.29.1...v0.30.0)

## v0.29.1 (2026/11/24)

v0.29.0 became the latest release without its Windows ARM64 and Intel macOS archives, and its Homebrew and Debian package updates never ran because its Release run ended cancelled. This release is the first 0.29 release on Homebrew and carries every change listed under v0.29.0 below.

- Removed the Intel macOS (`x86_64-apple-darwin`) release archive. `all-smi-macos-x86_64.zip` is no longer built or published, and the Homebrew updater refuses to bump a tap formula that still has an Intel macOS stanza. Intel Macs remain supported at runtime; install with `cargo install all-smi` or build from source. v0.29.0 and earlier keep their Intel archives (#518).
- Moved the GitHub Actions in every workflow to their latest Node 24 majors: `actions/checkout` v7, `actions/cache` v6, `actions/setup-python` v7, and `softprops/action-gh-release` v3 (#516).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.29.0...v0.29.1)

## v0.29.0 (2026/11/23)

- Added N-tier CPU topology on Linux and Windows ARM. Linux detects tiers once per reader from Intel hybrid PMU cpumasks, arm64 MIDR part numbers, or the firmware `cpu_capacity` table (honoring the container cpuset), Windows ARM reports P/M/E clusters, and the local TUI renders every tier (#474).
- Added the `all_smi_cpu_tier_core_count`, `all_smi_cpu_tier_utilization`, `all_smi_cpu_tier_frequency_mhz` and `all_smi_cpu_tier_l2_cache_mb` metrics and a `cpu_tier` label on `all_smi_cpu_core_utilization`. Tier frequency and cache are reported only on Apple Silicon; existing metric names and the Apple s/p/e series are unchanged (#474).
- Added the `ALL_SMI_CPU_TEMP_SENSOR` override for the Linux CPU temperature sensor (`<driver>:temp<N>`, `<driver>:<label>`, or an absolute `/sys` path); `all-smi doctor` shows which sensor was picked and whether the override took effect (#496).
- Added Linux CPU temperature selection from motherboard sensor chips by `tempN_label` (PECI, AMD TSI, `CPU Package`, `SoC Temperature` on Ampere, and others), from the kernel `temp*_type` value on unlabelled Super I/O chips, and from ARM thermal zone types (#496, #498).
- Added the `amd.gpu_metrics.revision` doctor check, which warns when a card's `gpu_metrics` revision is newer than the bundled parser reads and names the fallbacks in use (#481).
- Added `VRAM used/total` to the local TUI GPU row (#469).
- Fixed the AMD GPU process list being empty on every Linux host that had a GPU process: the plugin computed memory percent against an unrefreshed total and sent `null`, which the host rejected (#469).
- Fixed AMD utilization reading 0% on drivers that emit `gpu_metrics` newer than the parser supports, such as MI300X with v1.9; it falls back to sysfs `gpu_busy_percent` (#469).
- Fixed MI300 temperature reading 0 °C on boards without an edge sensor; it falls back to the junction sensor (#469).
- Fixed doctor reporting "ROCm not detected" on ROCm 7.x; the version now comes from `librocm-core`, then the legacy version files, then the 7.x `core-*` files (#469).
- Fixed the header showing `0°C` on hosts without a CPU temperature sensor (now `Tmp N/A`) and the GPU Metrics panel truncating power range badges wider than 5 characters (#469).
- Fixed a base M5 being reported as Super + Performance with no efficiency cores, which dropped its E-cluster frequency and L2 cache; Apple Silicon tiers now come from every perflevel name (#472).
- Fixed the Linux CPU temperature reader taking the first of four fixed sysfs paths, which could report a motherboard sensor; it selects `coretemp`, `k10temp`/`zenpower` or `cpu_thermal` by driver name and resolves the sensor once per process (#493).
- Automatic Linux CPU temperature selection no longer prefers `asus_wmi_sensors`, whose BIOS can stop or pin fans when polled often (#498).
- Fixed NVML being initialized and shut down each time an `AllSmi` was built and dropped. One NVML handle is shared per process, and a failed init backs off from 30 s to 5 min while readers use the `nvidia-smi` fallback (#490).
- Fixed the macOS GPU core estimate reading a CPU model cached only after the call; the estimate is now parsed from the chip generation and tier (#507).
- Fixed the hl-smi monitor thread leaking on shutdown; `shutdown()` now wakes and joins it (#507).
- Fixed hosts added by a hostfile reload getting no tab, `record --hostfile` scraping nothing, a `~/` hostfile path breaking reloads, and a stale "connected" status after a deadline abort in remote mode (#509).
- Fixed installing the Debian package on a host whose NVIDIA driver came from NVIDIA's CUDA repository replacing that driver: the driver moved from `Recommends` to `Suggests`. The docs warn that `--install-suggests` installs it again (#476, #480).
- Remote collection bounds each tick: 1 s connect and 3 s request timeouts inside a 4 s budget, no retry after a timeout, and per-host backoff from 2 s to 60 s shown as `backing-off`. Bodies are parsed in each host task without a regex, the hostfile is re-read only when it changes, and the line cap rose from 1024 bytes to 32 KiB (#509).
- The TUI no longer deep-clones `AppState` every frame, and local mode idles at the 1 s tick instead of a permanent 5 Hz tick when nothing animates; mouse motion no longer triggers redraws (#506).
- Windows: one WMI worker thread owns a cached connection per namespace, CPU temperature sources back off for 30 s to 300 s after 3 consecutive failures, and `Win32_VideoController` and `Win32_Processor` results are cached (#507).
- Cut per-tick Linux CPU collection work: the machine string comes from `uname(2)` once instead of spawning `uname -m` every sample, the static `/proc/cpuinfo` fields are parsed once when the reader is built, the current frequency is read from `scaling_cur_freq` (or only the `cpu MHz` lines when cpufreq is absent), and the CPU reader no longer reads `/proc/stat` itself (#504).
- Cut per-tick process collection work: GPU readers refresh only CPU, memory, user and command line instead of `ProcessRefreshKind::everything()`, priority/nice and user names are cached per process, the merge with GPU rows no longer clones every baseline row, and the AMD and Intel readers on Windows and the Intel reader on Linux return their GPU rows to the TUI without a second full process pass (#504).
- Fixed the API and library process lists from the NVIDIA, Jetson, Tenstorrent, Intel and Windows GPU readers containing one row per thread; they now list processes only (#504).
- Fixed the API, snapshot and library process lists repeating every system process once per GPU reader on hosts with several readers (for example NVIDIA plus AMD). One system process pass is now shared, and rows are unique per (PID, device) (#505).
- Fixed the Linux TUI command column showing `[name]` instead of the full command line for processes it discovered (#504).
- Hardware detection reads the PCI inventory once from `/sys/bus/pci/devices` and runs `lspci -nn` only when sysfs is unreadable, instead of spawning `lspci` up to eight times at startup; Apple Silicon no longer runs `system_profiler SPPCIDataType` to look for an NVIDIA GPU (#504).
- On Linux hosts with cpufreq, the reported base CPU frequency is now the average `scaling_cur_freq` over all counted CPUs (previously cpu0 on ARM and the `cpu MHz` average on x86) (#504).
- Fixed the `/metrics` and `snapshot --format prometheus` exposition repeating `# HELP` and `# TYPE` once per device and interleaving metric families. Each family is now written once with contiguous samples, so the body is valid for strict text-format parsers such as `promtool check metrics` and OpenMetrics consumers on hosts with several GPUs, processes, or volumes. Sample lines are unchanged; their order in the body changes (#503).
- Fixed replay playback ignoring the recorded frame spacing and the speed setting, never pausing or looping at the end of a recording, and showing the wrong elapsed time after 1024 frames or a seek (#503).
- API mode collects on the blocking pool with a fixed tick period, renders `/metrics` once per collection instead of once per scrape, and serializes each `/events` and `/snapshot` frame once per filter instead of once per client (#503).
- A hung reader no longer leaks one blocking thread per tick in `record` and `/snapshot`; the section is reported with `kind: "busy"` until the reader returns. `snapshot`, `record`, and the `/snapshot` fallback collect sections concurrently (#503).
- Replay seeks inside the cached window do no I/O, and far seeks use the recording's index frames (#503).
- Accelerator readers no longer spawn the same vendor CLI twice per tick: Neuron (`neuron-ls`), Rebellions (`rbln-stat --json`) and Furiosa (`furiosa-smi info`/`status`) share one result between the device and process passes, and the Intel xe reader on Linux walks `/proc/*/fd` once for both the VRAM fallback and the process rows (#502).
- Neuron utilization now comes from one long-lived `neuron-monitor` child read by a single thread, instead of a process and a helper thread spawned and killed every tick. The child is respawned 30 s after it exits, a record older than 15 s is reported as absent, and static sysfs identity is read once per device (#502).
- Failures are no longer retried every tick: a missing `rbln-stat` is looked up once per 60 s, the NVIDIA `nvidia-smi` fallback backs off from 30 s up to 300 s after a failed spawn, the Jetson `nvidia-smi` process query and failed Tenstorrent chip detection wait 60 s, and the TPU metrics server is connected to at most once per 10 s while no workload runs (#502).
- Jetson memory is read from `/proc/meminfo` instead of spawning `tegrastats --once` every tick, which could block a tick for the full command timeout (#502).
- NVIDIA: device UUID and name come from the cached static info, the GPM support probe runs once per device, and `vgpu_host_mode()` / `mig_mode()` are not probed again on a GPU that answered `NotSupported`. A GPU reporting MIG disabled is still probed every tick (#502).
- Fixed Furiosa devices staying hidden for the rest of the process when the first `furiosa-smi info` call failed (#502).

- Raised the minimum supported Rust version to 1.97, matching the Launchpad PPA toolchain (#468).
- Updated sysinfo from 0.39.6 to 0.40.4 and russh from 0.64.1 to 0.65.2, with semver-compatible lockfile refreshes; sysinfo's new default `gpu` feature stays disabled (#470, #494).

### Library API

- Removed `all_smi::device::is_running_in_container` and `all_smi::device::get_container_pid_namespace` (also under `all_smi::device::platform_detection`), which nothing in all-smi used (#504).
- Removed the unused `all_smi::device::container_utils` module (`is_running_in_container`, `is_containerized_process`, `get_container_pid_mapping`, `get_self_pid_mapping`, `map_host_to_container_pid`, `find_host_pid_from_container_pid`, `build_pid_mapping_cache`, `format_process_name_with_container_info`) and `all_smi::device::process_utils` module (`get_system_process_info`) (#504).
- Removed the unused `all_smi::utils::refresh_global_processes` (#504).
- `all_smi::device::process_list::get_all_processes` no longer returns rows for userland threads (#504).
- `all_smi::device::readers::nvidia_vgpu::collect_vgpu_info` and `nvidia_mig::collect_mig_info` take a second argument, `&nvidia_hardware::NotSupportedSkipSet`, holding the device indices that already answered `NotSupported`; pass a fresh `NotSupportedSkipSet::new()` to probe every device (#502).
- Renamed `all_smi::ui::activity_panel::CollapseStrategy::PECluster` to `TierCluster` (#474).
- Added the public `CpuInfo::cpu_tiers` and `CoreUtilization::tier_index` fields; struct literals must set them or use `..CpuInfo::test_default()`. Serde defaults keep older snapshots and remote payloads readable (#474, #482).
- Added `GpuReader::includes_system_processes`, defaulting to `false` (#505).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.28.1...v0.29.0)

## v0.28.1 (2026/10/20)

- Added Rebellions REBEL100 (`RBLN-CR13`) support, verified against captures from a 4-card KMD 3.5.1 node; README, the man page, and API.md list the REBEL line (#466).
- Added per-process NPU utilization for Rebellions from each context's `util_info`, shown in the local TUI GPU% column (#466).
- Fixed the `model` label of `all_smi_rebellions_device_info` reading `ATOM` for every real card; it now follows the SKU (`ATOM`, `ATOM-Plus`, `ATOM-Max`, `REBEL100`, `REBEL`) (#466).
- Fixed the `rebellions.driver` doctor check never finding a driver version; it now reports `KMD_version` from `rbln-stat --json` (#466).
- Fixed Intel Gaudi detection on hosts whose `/dev/accel` nodes belong to another vendor, such as Rebellions REBEL; every accel node is checked and only Habana's vendor ID counts (#465).
- Fixed the `gaudi.devices` doctor check counting non-Habana accel nodes as Habana nodes (#465).
- Updated russh to 0.64.1 and the luwen crates to 0.10.0, with a semver-compatible lockfile refresh (#467).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.28.0...v0.28.1)

## v0.28.0 (2026/10/17)

- Added NVIDIA RTX Spark N1X support: the integrated NPU folds into the SoC GPU row as a DLA gauge and sparkline instead of a separate device, and the GPU reports unified memory over NVLink-C2C without PCIe gauges (#460).
- Added native Windows ARM64 (`aarch64-pc-windows-msvc`) builds and the `all-smi-windows-aarch64` release asset; building on this target requires LLVM with clang on `PATH` (#460).
- Added `all_smi_dla_power_watts`, `all_smi_dla_frequency_mhz`, `all_smi_dla_clock_memory_mhz`, `all_smi_dla_temperature_celsius`, and `all_smi_dla_max_frequency_mhz` Prometheus gauges, read back by remote view (#460, #462).
- Added the N1X DLA engine clock, read from D3DKMT node performance data because NVML reports it as unsupported (#462).
- Added Windows ARM CPU detection with P/E core mapping and a registry processor-name fallback (#460).
- Added Windows thermal-zone performance counters as a last-resort CPU temperature source (#460).
- Filled WDDM per-process GPU memory from PDH samples when NVML reports it unavailable (#460).
- Fixed constant false 100% Intel Xe GPU utilization when a GT idle-residency counter never advances (#458).
- Fixed the nvidia-smi CSV fallback dividing power draw by 1000 (#460).
- Stopped retrying the `root\WMI` temperature query every poll after an access-denied error (#460).
- Added a `windows-11-arm` CI job and a Windows ARM64 release build (#460).
- Signed the Windows ARM64 release binary on the x86_64 signing runner, so `all-smi-windows-aarch64` ships Authenticode-signed (#464).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.27.1...v0.28.0)

## v0.27.1 (2026/10/11)

- Added display-only `--hide-storage` to local and view modes, including replay, without changing storage collection or exports (#455).
- Fixed false remote host disconnection notices by sharing endpoint identities across collection and tabs (#454).
- Fixed remote energy and configured cost displays using chassis power and separate viewer-session totals for each endpoint (#454).
- Bounded remote HTTP response buffering to limit memory use (#454).
- Cancelled timed-out remote fetch tasks instead of leaving them running (#454).
- Prevented parser truncation from splitting UTF-8 characters (#454).
- Fixed Launchpad builds by compiling the AMD companion before packaging it (#450).
- Added CI guards for AMD companion build rules (#450).
- Added CI documentation-link checks and checker regression tests (#452).
- Reorganized operator documentation into focused guides (#452).
- Removed the Homebrew tap requirement after inclusion in homebrew-core (aaf1b36).
- Updated Rust dependencies, including clap 4.6.7, russh 0.63.3, uuid 1.26.1, and thiserror 2.0.21 (f987501).

[Full changelog](https://github.com/lablup/all-smi/compare/v0.27.0...v0.27.1)

## Release history
- **v0.29.1 (2026/11/24):** Stopped publishing the Intel macOS archive so releases no longer wait on the self-hosted Intel Mac, moved CI to the Node 24 releases of GitHub Actions, and brings the 0.29 changes to Homebrew.
- **v0.29.0 (2026/11/23):** Added N-tier CPU topology and wider Linux CPU temperature sensor coverage, fixed AMD MI300X metrics and ROCm 7.x detection, and cut per-tick collection, API and TUI overhead across platforms.
- **v0.28.1 (2026/10/20):** Added Rebellions REBEL100 support with per-process NPU utilization and SKU-based model labels, stopped reporting non-Habana accel nodes as Intel Gaudi, and updated russh and luwen.
- **v0.28.0 (2026/10/17):** Added NVIDIA RTX Spark N1X and native Windows ARM64 support with DLA metrics on the GPU row, read the N1X DLA engine clock, and fixed false 100% Intel Xe utilization from frozen GT idle counters.
- **v0.27.1 (2026/10/11):** Added storage hiding, fixed remote host tabs and energy accounting, hardened HTTP collection, repaired Launchpad AMD packaging, refreshed documentation, and updated dependencies.
- **v0.27.0 (2026/10/02):** Added AWS Neuron (Trainium and Inferentia) monitoring, cut per-tick collection cost on macOS and Linux, fixed Apple Silicon and Rebellions power over-counts, and stopped all_smi_gpu_info label churn
- **v0.26.3 (2026/09/01):** Fixed local TUI wrapping and duplicated metrics in narrow terminals, accepted comma-separated `--hosts` lists with startup validation, corrected user-facing CLI and doc text, and updated Rust dependencies including nvml-wrapper 0.13
- **v0.26.2 (2026/08/25):** Moved Linux AMD monitoring into a runtime-loaded companion, fixed unavailable Windows GPU metrics and Level Zero memory provenance, and made native Windows tests and lint checks pass.
- **v0.26.1 (2026/08/24):** Fixed macOS release signing and recovery, added early validation for Homebrew credentials and native Windows checks, and refreshed Rust dependencies
- **v0.26.0 (2026/08/24):** Run API mode as a supervised service on Linux, macOS, and Windows, add Windows GPU metrics via DXGI, PDH, and AMD ADL, and compile the Intel Level Zero backend into every Linux and Windows build
- **v0.25.0 (2026/07/31):** Cut local-mode collection cost with continuous IOReport sampling and a parallelized collection pipeline, give local mode its own polling cadence instead of the remote one, and make Activity history graphs scroll in time instead of shrinking as history accumulates
- **v0.24.2 (2026/07/24):** Report VRAM total, VRAM used, and power draw for Intel Battlemage GPUs on the mainline `xe` driver, which does not expose the `tile0/vram0` sysfs counters the `i915` path relies on
- **v0.24.1 (2026/07/20):** Replace the yanked `aes` and `crypto-bigint` crates (pulled in transitively through `russh`) with their latest non-yanked releases, and bump `russh` to 0.62 and `tower-http` to 0.7, moving several transitive crypto crates from prerelease to stable
- **v0.24.0 (2026/07/20):** Redesign the local Activity panel history graphs for readability: btop-style multi-row braille graphs with bottom-to-top height-gradient colors on tall terminals, soft auto-ranging and trend glyphs (up/down arrows) for single-row sparklines, bucket max-pooling resampling that preserves peaks, and width-safe panel rendering
- **v0.23.1 (2026/07/20):** Fix Prometheus scrape failures from unsanitized dynamic label names, add Intel Xe GPU utilization computed from the Xe kernel driver's gtidle idle-residency, support Xe hwmon temperature sensor numbering (temp2-based), and raise the minimum Rust version to 1.96 (MSRV)
- **v0.23.0 (2026/06/27):** Migrate the Tenstorrent reader to the upstream-published luwen 0.8.5 crates (supported architectures now Wormhole and Blackhole), suppress console windows on Windows subprocess spawns, and bump sysinfo to 0.39. **BREAKING**: Tenstorrent Grayskull is no longer supported (detected and skipped instead of aborting); building from source now requires Rust 1.95 (MSRV)
- **v0.22.0 (2026/05/27):** Harden the release workflow with a corrected macOS notarization key decode, self-healing rebuild and re-notarization of past tags, and a per-OS build target selector; document Intel client GPU support (Arc/Iris Xe) across the README, `--help` output, and developer docs
- **v0.21.1 (2026/05/27):** Add Intel client GPU monitoring (Arc/Iris Xe) on Windows and Linux with an opt-in Level Zero backend, fdinfo-based per-process memory, and engine-busy utilization; add notarized macOS and code-signed Windows release binaries
- **v0.21.0 (2026/05/26):** Major release adding `snapshot`/`record`/`view --replay`/`config`/`doctor` subcommands, cluster-wide Users (`V`) and Topology (`T`) tabs, agentless SSH transport, TOML config support, energy/cost accounting, filter query (`/`) and threshold alerts (`A`), and NVIDIA vGPU/MIG/extended thermal monitoring. **BREAKING**: rename Prometheus labels `index`/`uuid` to `gpu_index`/`gpu_uuid` (NVIDIA) and `npu_index`/`npu_uuid` (other NPUs); old names still accepted.
- **v0.20.1 (2026/04/10):** Fix local header metric row jitter by using fixed-width formatted fields; auto-promote pre-release to release in CI
- **v0.20.0 (2026/04/10):** Redesign local-mode TUI with Activity panel featuring braille sparklines, CPU per-core view, host summary bar, and per-node LED grid; add Apple M5 Pro/Max Super core (S-CPU) support
- **v0.19.0 (2026/04/08):** Fix Apple Silicon SMC float decoding to restore real CPU/GPU die temperatures, cache platform detection to avoid per-frame system_profiler on macOS, and fix TIME+/Command column alignment in process list
- **v0.18.1 (2026/04/08):** Fix TUI responsiveness over SSH with non-blocking flush, eliminate 1-second per-frame stall from RuntimeEnvironment::detect(), drain key events after render, and cache per-frame filesystem reads
- **v0.18.0 (2026/04/07):** Reduce TUI idle CPU with event-driven wakeups, snapshot-based rendering, cached view data, and trimmed hot-path overhead; fix scroll calculation and render throttle for cursor/scroll input
- **v0.17.6 (2026/04/06):** Bump hyper 1.9, nvml-wrapper 0.12.1, libamdgpu_top 0.11.3 and update GitHub Actions to Node.js 24
- **v0.17.5 (2026/03/29):** Bump dependencies including nvml-wrapper 0.12 and fix yanked uds_windows
- **v0.17.4 (2026/03/29):** Feature-gate CLI/TUI deps behind `cli` feature for lighter library builds, fix Furiosa RNGD support for latest SDK & driver APIs
- **v0.17.3 (2026/03/04):** Fix multi-GPU process duplication, upgrade breaking dependencies (rand, reqwest, sysinfo, whoami)
- **v0.17.2 (2026/02/08):** Fix file descriptor leaks in Jetson, Tenstorrent, and NVIDIA readers by using global system instance
- **v0.17.1 (2026/02/08):** Fix file descriptor leak in API mode by reusing resource handles
- **v0.17.0 (2026/01/13):** Add GPU process filter toggle ('f' key) and improve process list sort stability
- **v0.16.0 (2026/01/04):** Add proper library API for external Rust projects with high-level AllSmi client, unified error handling, and comprehensive documentation
- **v0.15.2 (2026/01/02):** Fix Rebellions NPU detection compatibility with rbln SDK 2.0.x
- **v0.15.1 (2025/12/31):** Fix memory leak in IOReportIterator on Apple Silicon by properly releasing CFDictionaryRef
- **v0.15.0 (2025/12/31):** Add Unix Domain Socket support for API mode, Windows CPU temperature fallback chain, binary size optimization, and repository organization change
- **v0.14.0 (2025/12/25):** Add Windows x64 build target, native macOS APIs for no-sudo monitoring, chassis/node-level power monitoring, and remove legacy powermetrics
- **v0.13.1 (2025/12/23):** Upgrade tonic/prost to 0.14, wmi to 0.18, libloading to 0.9, and optimize build dependencies
- **v0.13.0 (2025/12/23):** Add Google Cloud TPU monitoring support (v2-v7/Ironwood), optimize CPU utilization with improved polling and rendering
- **v0.12.0 (2025/12/07):** Add Windows build support, fix AMD GPU dependencies in Dockerfile builder stage
- **v0.11.0 (2025/11/25):** Add Intel Gaudi 3 AI accelerator support, unified AI acceleration library naming for cross-platform consistency, GPU/NPU reader caching optimization for performance, and AMD GPU driver version extraction
- **v0.10.0 (2025/11/21):** Add AMD GPU support with ROCm/libamdgpu_top integration, comprehensive security and performance review with critical fixes, refactor data collection with Strategy pattern, enhanced parsing macros, and Linux-only NPU support
- **v0.9.0 (2025/08/29):** Separate local/remote monitoring commands, Backend.AI cluster auto-discovery, modular refactoring for better maintainability, and Prometheus metric fixes
- **v0.8.0 (2025/08/08):** Container-aware resource monitoring, enhanced ARM CPU frequency detection, UI improvements for process list, license change to Apache 2.0, and PPA build enhancements
- **v0.7.2 (2025/08/06):** Reorganize man page location in release archives, add GPU core count for Apple Silicon, animated loading progress bar, and fix display issues
- **v0.7.1 (2025/08/03):** Add manpage for Debian/Ubuntu package, updated installation guide with PPA support, and fixed debian_build workflow
- **v0.7.0 (2025/08/02):** Add Furiosa RNGD NPU support, Debian/Ubuntu PPA packaging, scrolling device names, and improved CI/CD workflows
- **v0.6.3 (2025/07/28):** Add Rebellions ATOM NPU support with secure container monitoring
- **v0.6.2 (2025/07/25):** Added multi-segment bar visualization with stacked memory display, CPU temperature for Linux, CPU cache detection, per-core CPU metrics, and fixed-width CPU display formatting
- **v0.6.1 (2025/07/19):** Fixed multi-node view hanging, improved hostname handling, optimized network fetch, and updated Ubuntu release workflows
- **v0.6.0 (2025/07/18):** Added Tenstorrent NPU support, improved UI alignment and terminal resize handling, modularized API metrics, and enhanced disk filtering
- **v0.5.0 (2025/07/12):** Enhanced Apple Silicon support with ANE power in watts, P+E frequency display, thermal pressure text, interactive process sorting, and configurable PowerMetrics intervals
- **v0.4.3 (2025/07/11):** Fix P-CPU/E-CPU gauges for all Apple Silicon variants (M1/M2/M3/M4) including M1 Pro hybrid format
- **v0.4.2 (2025/07/10):** Eliminate PowerMetrics temp file growth with in-memory buffer, Homebrew installation support
- **v0.4.1 (2025/07/10):** Mock server improvements, efficient Apple Silicon and NVidia GPU support
- **v0.4.0 (2025/07/08):** Architectural refactoring, Smart sudo detection and comprehensive unit testing
- **v0.3.3 (2025/07/07):** CPU, Memory, and ANE support, and UI fixes
- **v0.3.2 (2025/07/06):** Cargo.toml for publishing and release process
- **v0.3.1 (2025/07/06):** GitHub actions and Dockerfile, and UI fixes
- **v0.3.0 (2025/07/06):** Multi-architecture support, optimized space allocation, enhanced UI
- **v0.2.2 (2025/07/06):** GPU sorting functionality with hotkeys
- **v0.2.1 (2025/07/05):** Help system improvements and code refactoring
- **v0.2.0 (2025/07/05):** Remote monitoring and cluster management features
- **v0.1.1 (2025/07/04):** ANE (Apple Neural Engine) support, page navigation keys, and scrolling fixes
- **v0.1.0 (2024/08/11):** Initial release with local GPU monitoring
