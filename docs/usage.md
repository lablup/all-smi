# Monitoring guide

[Home](../README.md) · [Documentation](../README.md#documentation)

## Local Mode (Monitor Local Hardware)

The `local` mode monitors your local GPUs/NPUs with a terminal-based interface. This is the default when no command is specified, unless `general.default_mode` is changed in configuration.

```bash
# Monitor local GPUs
all-smi              # Default to local mode
all-smi local        # Explicit local mode

# With custom refresh interval
all-smi local --interval 5

# Reclaim vertical space for processes without changing collected data
all-smi local --hide-storage
```

## Remote View Mode (Monitor Remote Nodes)

The `view` mode monitors multiple remote systems that are running in API mode. This mode requires specifying remote endpoints.

```bash
# Direct host specification (required)
all-smi view --hosts http://gpu-node1:9090 http://gpu-node2:9090
all-smi view --hosts http://gpu-node1:9090,http://gpu-node2:9090

# Using host file (required)
all-smi view --hostfile hosts.csv --interval 2

# Hide storage rows on host tabs
all-smi view --hosts http://gpu-node1:9090 --hide-storage
```

`--hide-storage` is a display-only option for both `local` and `view`, including replay. Storage collection, API metrics, snapshots, and recordings remain unchanged.

**Note:** HTTP view mode needs endpoints from `--hosts`, `--hostfile`, or configuration. SSH and replay use their own inputs. `--hosts` accepts endpoints separated by spaces, commas, or a mixture of both; explicit `http://` and `https://` schemes are preserved. Invalid endpoint syntax is reported before the TUI starts. For local monitoring, use `all-smi local` instead.

The view re-checks `--hostfile` on every refresh and re-reads it only when the file changed: added hosts get a tab on the next refresh, removed hosts leave, and a file that briefly cannot be read keeps the previous host list. A host that fails twice in a row is not contacted for 2 seconds, doubling up to 60 seconds, so one dead host no longer slows every refresh; it stays shown as disconnected meanwhile, and one successful scrape clears the backoff. A host that does not answer within the 4-second scrape budget is shown as disconnected on that refresh.

Host file format (CSV):
```
http://gpu-node1:9090
http://gpu-node2:9090
http://gpu-node3:9090
```

`--hosts` accepts at most 1000 endpoints, and a longer list is an error. A hostfile, and `--hosts` and a hostfile together, are cut at 1000. The warning about that is printed only at startup: when an edited hostfile grows past the limit while the view runs, the hosts over it are left out silently. Redirects are not followed: a host that answers with one is shown as disconnected with `HTTP 302: redirects are not followed; configure the final URL`, so list the `https://` URL of a proxy that redirects from `http://`. The tab of a host that is not connected shows the reason.

If the limit of open files is too low for the number of hosts, all-smi raises it as far as the hard limit allows. When that is not enough, it says so before the TUI starts, closes each connection after use, and contacts fewer hosts at once. `view --ssh` keeps a connection open for every target, so it exits with an error instead when the targets do not fit.

### Bearer token

Set `ALL_SMI_AUTH_TOKEN` when the endpoints check a bearer token, either [in `all-smi api` itself](../API.md#bearer-token) or in a reverse proxy. `view` and `record --source remote` send the same token to every host.

The token is sent only to `https://` hosts and to loopback (`localhost`, `127.0.0.0/8`, `::1`). Any other `http://` or bare `host:port` entry is not contacted, because anyone on the network path could read the token, and its tab shows `insecure-auth`. `record` stops with an error when no host is left to contact. Use `https://`, or set `ALL_SMI_ALLOW_INSECURE_AUTH=1` to send the token over cleartext HTTP on a network you trust.

Requests go through the proxy in `HTTP_PROXY`, `HTTPS_PROXY`, or `ALL_PROXY` (on macOS and Windows also the system proxy), including requests to loopback addresses. The proxy can read the token in requests to `http://` hosts, and all-smi warns at startup when that affects a loopback host. List hosts that must be reached directly in `NO_PROXY`, for example `NO_PROXY=localhost,127.0.0.1,::1`.

## Cluster Management

> Note: The Cluster Overview Dashboard, Live Statistics History, and Tabbed Interface appear in remote views (HTTP/SSH) and replay. Local mode replaces these with a compact two-line host summary bar showing hostname, CPU model, architecture, uptime, and live sparkline metrics (CPU%, GPU%, RAM, power, temperature).

- **Cluster Overview Dashboard:** Real-time statistics showing:
  - Total nodes and GPUs across the cluster
  - Average utilization and memory usage
  - Temperature statistics with standard deviation
  - Total and average power consumption
  - Per-node LED grid (rendered beside the overview cards): one dot per node, colored by GPU utilization, with filled/hollow/crossed symbols for selected/connected/disconnected states
- **Live Statistics History:** Full-width braille sparkline panel showing GPU and CPU utilization, memory, and temperature side by side
- **Tabbed Interface:** Switch between "All" view and individual host tabs
- **Adaptive Update Intervals:**
  - Local monitoring: 1 second (Apple Silicon) or 2 seconds (others)
  - 1-10 remote nodes: 3 seconds
  - 11-50 nodes: 4 seconds
  - 51-100 nodes: 5 seconds
  - 101+ nodes: 6 seconds

## Agentless SSH mode

`all-smi view --ssh user@host[,user@host2,...]` connects to one or more
remote machines over SSH and renders their metrics in the same TUI,
**without** first installing or starting `all-smi api` on the targets.

On first connect the transport probes each host, in order:

1. `all-smi snapshot --format json` — used when the binary is present
   and at least v0.22. The tab chip shows `native`.
2. `nvidia-smi --query-gpu=...` — CSV fallback for NVIDIA boxes without
   `all-smi`. Chip shows `nvidia-smi`.
3. `rocm-smi --json` — JSON fallback for AMD boxes. Chip shows
   `rocm-smi`.
4. Otherwise the host is marked `unsupported`.

A host that is `unsupported`, or whose probe timed out, is probed again every 60 seconds over the same connection, so a tool installed later is picked up without a restart.

Quick start:

```bash
# Monitor two DGX boxes over SSH, using a local private key.
all-smi view --ssh admin@dgx-01,admin@dgx-02

# Bulk mode from a hostfile (see examples/hosts-ssh.txt).
all-smi view --ssh-hostfile examples/hosts-ssh.txt

# Accept unknown host keys on first connect (TOFU) and persist them.
all-smi view --ssh admin@new-node --ssh-strict-host-key accept-new
```

SSH agent authentication and passphrase prompting are not implemented. The key must be loadable without a passphrase. `--ssh-config` is accepted but currently ignored; use explicit connection flags. See [configuration limitations](configuration.md#limitations) before overriding SSH policy through TOML.

Key flags:

| Flag | Default | Notes |
| --- | --- | --- |
| `--ssh user@host[:port][,...]` | — | Comma-separated SSH targets. |
| `--ssh-hostfile <path>` | — | One `user@host[:port]` per line; `#` comments allowed. |
| `--ssh-key <path>` | auto-probe | Overrides `~/.ssh/id_ed25519`, `id_ecdsa`, `id_rsa` discovery. |
| `--ssh-strict-host-key yes\|accept-new\|no` | `yes` | `yes` refuses unknown host keys, `accept-new` trusts a host on first use, `no` accepts any key. See [Host key verification](#host-key-verification) for what is read from `known_hosts`. |
| `--ssh-timeout-secs <n>` | `10` | Per-target limit for the TCP connect, SSH handshake, and authentication together. Remote commands have a separate 15-second limit. |
| `--ssh-fallback nvidia-smi,rocm-smi,none` | both enabled | Which shim(s) to try when `all-smi` is absent. |
| `--ssh-known-hosts <path>` | `~/.ssh/known_hosts` | Custom known-hosts file. |
| `--ssh-concurrency <n>` | `32` | Bound on concurrent SSH connects (semaphore-limited). |

Security notes:

- Password auth is **never** attempted; local private-key authentication only. No
  password ever flows through the CLI or logs.
- The SSH command string emitted on the wire is fixed per transport and
  does not interpolate remote input into shell commands.
- `--ssh-strict-host-key=no` accepts any host key, and the TUI shows no
  warning about it. Use it only where the network path is trusted.
- `known_hosts` writes use `O_NOFOLLOW` and reject a pre-existing
  symlink at the target path; an attacker who controls the directory
  cannot redirect host-key lines into an arbitrary file (e.g.
  `~/.bashrc`). If persistence fails, accepted keys are kept in an
  in-process cache so a subsequent connection in the same run can still
  detect a key change.
- Device rows from a remote host are limited to 256, and terminal control
  characters are removed from their text before it is displayed.
- A target whose user part contains whitespace or control characters is
  rejected.

### Slow and failing hosts

Each update waits at most 4 seconds for the hosts and then shows the latest result of each, so one slow host does not delay the others. The chip next to a tab shows the transport of a connected host and otherwise its state. Select the tab to see the error. The tab of an `unsupported` host says which tools were not found.

- `connecting`: no result yet.
- `timeout`: the connect, a command, or a version probe hit its limit, or a running host gave no result for 30 seconds (or two update intervals, when that is longer).
- `disconnected`: the connection failed for another reason, or a command failed.
- `backing-off`: after two failures in a row all-smi waits before it connects again, from 2 seconds up to 60 seconds. The message includes the last error.
- `auth-failed`, `host-key-rejected`, `no-key` (no usable private key found): retrying does not fix these, so the next attempt is at least 5 minutes later. Restart `view` to retry at once after correcting the cause.

A target given more than once gets one tab and one connection.

### Host key verification

`yes` and `accept-new` read the `known_hosts` file as follows:

- Plain, `[host]:port`, comma-separated, and hashed (`HashKnownHosts yes`) entries are matched against the target. Host names are compared without regard to case. New entries are written in plain form.
- A key on an `@revoked` line is rejected even if another line trusts it. An `@revoked` line whose key cannot be parsed only blocks first use, so correct it. A revocation whose host field contains a wildcard or a negation (`*`, `?`, `!`), or a hash all-smi cannot read, applies to every host.
- `@cert-authority` lines, and wildcard or negated host patterns on other lines, are not evaluated. A host covered only by such a line counts as unknown. Only the one file is read, not the system-wide `/etc/ssh/ssh_known_hosts`.
- `accept-new` refuses to add a host while the file has entries that might cover it but cannot be evaluated: a malformed or unknown host hash, or a matching line whose key cannot be parsed. Correct or remove the entry, or add the host with `ssh`.
- The server's Ed25519 key is preferred, whatever types the file holds. A host saved only with another key type is therefore rejected as changed if it also has an Ed25519 key: add that key to the file.

A rejected host shows `host-key-rejected`. The message on its tab says whether the host is not in `known_hosts`, its key has changed or is revoked, or an entry or the file cannot be read.

## Interactive UI
- **Enhanced Controls:**
  - Keyboard: Left/Right arrows (switch tabs, or scroll the process list in local mode), Up/Down arrows, Page Up/Down, Home/End
  - Mouse: Click column headers to sort (process view)
  - Sorting: 'd' (default), 'u' (utilization), 'g' (GPU memory), 'p' (PID), 'm' (memory), 'c' (CPU)
  - Filtering: 'f' (toggle GPU process filter - show only processes with GPU memory usage)
  - Query filter: '/' (open query bar), 'Ctrl-R' (recall last query), 'ESC' (clear)
  - Alerts: 'A' (toggle alert history panel)
  - Users tab: 'V' (jump to cluster-wide user aggregation tab)
  - Interface: '1'/'h' (help), 'q' (quit), ESC (close help)
- **Visual Design:**
  - Color-coded utilization and thermal status
  - Per-column coloring in process view
  - Responsive layout adapting to terminal size
  - Double-buffered rendering for flicker-free display
- **Help System:** Context-sensitive help with all keyboard shortcuts

## Cluster-Wide Users Tab (`V`)

Remote `view` mode adds a **Users** tab that aggregates per-process metrics
across every scraped host so operators can answer "who is using the cluster
and how much?" at a glance. Enable per-host process collection with
`all-smi api --processes` on every node, then press `V` in the remote view to
jump to the tab (it sits right after `All` in the tab row and is cycled by the
arrow keys). The default `--process-scope gpu` covers every device whose processes
all-smi can attribute; with `all`, processes that use no accelerator also count
toward `NODES`, `GPUs`, `PROCS`, and `LONGEST`. all-smi cannot attribute processes
to Tenstorrent devices, so a Tenstorrent host adds rows to the tab only with
`--process-scope all`, and they show no device memory.

Columns:

| Column | Meaning |
| --- | --- |
| `USER` | Username from the per-process metrics (`?` when a host emits rows without `user` labels, e.g. Windows API mode) |
| `NODES` | Distinct hosts the user has at least one process on |
| `GPUs` | Distinct `(host, gpu_index)` pairs the user touches |
| `PROCS` | Distinct `(host, pid)` pairs — the same PID on two hosts counts as two processes |
| `VRAM` | Sum of GPU memory across all of the user's processes |
| `POWER*` | Weighted power approximation (see below) |
| `LONGEST` | Oldest `TIME+` value across the user's processes |
| `CMD (top-1 by GPU mem)` | Command owning the largest VRAM row |

**Power approximation.** `POWER*` is computed as

```
sum_over_gpus(
  gpu.power × (user_vram_on_gpu / total_vram_on_gpu_across_all_users)
)
```

per GPU the user touches, summed across GPUs. The formula is an
approximation because `nvidia-smi`/NVML does not report per-process power
directly; we proxy it with the user's share of reported process VRAM on each GPU. Negative input power is clamped to zero. The `*` in the header marks the column as approximate; this is not a per-process power measurement or a billing value.

**In-tab keybindings**

- `u` sort by username (default)
- `m` sort by total GPU memory
- `p` sort by total power (derived)
- `n` sort by node count
- `t` sort by oldest process start time (`LONGEST`)
- `Enter` drill down into the highlighted user (per-host breakdown)
- `Enter` again drills into the host for the selected user (process list)
- `ESC` exits drill-down (ESC outside drill-down returns to normal handling)
- `f` toggles the system-account filter (hides `root`/`uid<1000` by default)
- `e` exports the current visible table to
  `<cache>/all-smi/users-<timestamp>.csv` (the platform cache directory
  — see [cache paths](configuration.md#cache-paths))

**Partial coverage.** When some hosts report `--processes` data and others
don't, the tab shows a yellow chip `⚠ partial coverage: M of N nodes reporting
process data` so operators don't misread the numbers. If zero hosts report
process data, the tab renders a hint pointing at the `--processes` flag
instead of an empty table.


## Topology View (`T`)

Remote and replay `view` modes add a **Topology** tab that visualises the
selected host's intra-node GPU interconnect: NvLink connections
(GPU↔GPU, GPU↔NvSwitch), NUMA affinity, and PCIe lanes. Press `T` to
jump to the tab (it sits right after `Users`); use the arrow keys
(`Left`/`Right`) to cycle between hosts while the Topology tab is active.
The tab remembers the host you last selected so pressing `T` returns to
the same node instead of snapping to the first one in the strip.

Two render modes are available; press `M` to toggle between them:

- **Graph mode** (default) — ASCII layout showing NUMA zones as boxes
  with GPUs inside and NvLink / NvSwitch edges drawn between them.
  NUMA boxes stack side-by-side on wide terminals and fall back to
  vertical stacking on narrower ones.
- **Matrix mode** — `nvidia-smi topo -m`-equivalent table with CPU
  affinity and NUMA columns. Uses the same vocabulary: `X`=self,
  `NVn`=NvLink Gen-n, `NSW`=NvSwitch, `PXB`=PCIe bridge, `NODE`=same
  NUMA, `SYS`=across NUMA.

**Graceful degradation.** The tab is designed to produce useful output
on every platform:

- Hosts without NvLink render only NUMA + PCIe groupings.
- Non-NVIDIA hosts omit the `NVn`/`SYS` vocabulary and show NUMA groups
  only.
- Hosts without NUMA topology render a single synthetic `NUMA ?` box.
- When the terminal is narrower than 100 columns the graph renderer
  drops to matrix mode automatically so the content never overflows on
  80-column sessions.

**Bandwidth hints.** When the exporter provides a per-link bandwidth
(`bandwidth_mb_s` label on `all_smi_nvlink_remote_device_type`), the
matrix derives the NVn generation from it (e.g. 50 GB/s → `NV5`).
Without the hint the renderer falls back to a generic `NV` label so no
hallucinated generation reaches the operator.


## Filtering & Alerts

Press `/` in any tab to open the filter query bar and hide/dim GPUs that do not
match a small DSL. The query compiles once and is evaluated per row per frame,
so the filter stays active across refreshes and tab switches until you clear
it with `ESC`.

**Filter DSL**

- Fields: `temp`, `util`, `mem_pct`, `mem_used`, `mem_total`, `power`, `user`,
  `host`, `gpu_name`, `driver`, `index`, `uuid`, `pstate`, `numa`,
  `device_type`.
- Numeric operators: `>`, `>=`, `<`, `<=`, `==`, `!=`.
- String operators: `==`, `!=`, `~=` (regex, size-bounded to 128 KiB).
- Combine with `&` / `|` and parenthesise with `(...)`.
- Unknown field names are a parse error; fields that a device does not expose
  (e.g. `temp` on a CPU row) make the row *not match* so mixed views stay
  readable.

Examples:

```text
/                               # open the bar
temp>85                         # GPUs over 85 °C
util<5 & power>300              # idling but still drawing power
host~=dgx                       # only dgx-* nodes
user==alice | user==bob         # either user
(temp>80 | util>90) & numa==0   # hot-or-busy GPUs on NUMA 0
```

Press `Enter` to commit, `Ctrl-R` to cycle the last five queries, and `ESC`
to clear. Invalid queries surface an inline red `parse error: ... at col N`
message without committing.

**Threshold alerts**

Alert settings follow the standard precedence order: CLI flags, environment
variables, the `[alerts]` section of the TOML config file, then built-in
defaults. The CLI exposes direct overrides for warning temperature and idle
duration:

```bash
all-smi local --alert-temp 75 --alert-util-low-mins 10
all-smi view --hosts http://n01:9090 --alert-temp 75
```

When a GPU crosses a threshold, all-smi emits:

- A 5-second toast in the status bar.
- A 2-second red border flash on the affected GPU card.
- An entry in an in-memory ring buffer (last 50 transitions).

Press `A` to toggle the alert history panel, `ESC` to close it. When the
`[alerts] webhook_url` option is set, each transition is POSTed to the
configured URL as `{timestamp, host, gpu_index, rule, from, to, value,
threshold}` JSON with a 2-second timeout, fire-and-forget.


Webhook redirects are not followed. Configure the final destination URL directly. CSV exports use owner-only files on Unix and escape spreadsheet formula prefixes. See [implementation safeguards](ARCHITECTURE.md#tui-input-and-export-safeguards).

## Reading metrics

`all-smi api` logs to standard output at `all_smi=info,tower_http=warn`, which leaves out individual requests. Start it with `RUST_LOG=all_smi=debug,tower_http=debug` to see each request, or set [`ALL_SMI_LOG_DIR`](configuration.md#other-environment-variables) to log to daily files.

- GPU/NPU cards show utilization, memory, temperature, clocks, and power where the reader supports them. NVIDIA-specific views can include MIG, vGPU, PCIe, and NvLink details.
- CPU cards show utilization, core/thread counts, clocks, and available temperature/power readings; Apple Silicon exposes P/E cluster information.
- Memory cards show RAM and swap. The swap row is hidden when no swap is configured; active swap is highlighted in red.
- Process views show available PID, command, user, CPU, and GPU memory information, with sorting and GPU-process filtering.
- Chassis readings are platform-dependent estimates, not a universal wall-power meter. On generic Linux hosts, power can be an aggregate GPU reading and inlet/outlet temperatures are the minimum/maximum readable thermal zones, not dedicated BMC inlet/outlet probes. Intel Macs use SMC estimates; Apple Silicon exposes CPU/GPU/ANE components, and hides a component or shows `N/A` when macOS publishes no reading for it (see [Apple Silicon power availability](../API.md#apple-silicon-power-availability)).

See [hardware requirements](installation.md) and the [metric reference](../API.md) for availability.

## Energy and cost

The energy row shows session energy and estimated cost. Press `R` to reset the session without resetting the lifetime Prometheus counter `all_smi_energy_consumed_joules_total`. API-mode WAL persistence preserves accumulated energy across restarts when its path is writable. Configure price, currency, and WAL behavior in [`[energy]`](configuration.md#schema); this is an estimate based on reported power, not billing-grade metering.
