# API Metrics Reference

`all-smi` provides comprehensive hardware metrics in Prometheus format through its API mode. This document details all available metrics across different hardware platforms.

## Starting API Mode

```bash
# Start API server on TCP port
all-smi api --port 9090

# Custom update interval (default: 3 seconds)
all-smi api --port 9090 --interval 5

# Accept connections from this host only
all-smi api --bind 127.0.0.1

# Include processes that use an accelerator
all-smi api --port 9090 --processes

# Include every process on the host, without command-line arguments
all-smi api --port 9090 --processes --process-scope all --process-command argv0
```

Metrics are available at `http://localhost:9090/metrics`

The body follows the Prometheus text exposition format strictly: each metric family has one `# HELP` line, one `# TYPE` line, and all of its samples directly after them, so it passes `promtool check metrics` on hosts with any number of devices. Families appear in the order they are first produced; identify series by name and labels, not by line position.

### Unix Domain Socket Support (Unix Only)

For local IPC scenarios, API mode supports Unix Domain Sockets:

```bash
# Use default socket path (see below)
all-smi api --socket

# Use custom socket path
all-smi api --socket /custom/path/all-smi.sock

# TCP and Unix socket simultaneously
all-smi api --port 9090 --socket

# Unix socket only (disable TCP)
all-smi api --port 0 --socket
```

Access metrics via Unix socket:
```bash
curl --unix-socket "$XDG_RUNTIME_DIR/all-smi.sock" http://localhost/metrics
```

```python
# Python example, for a server started as root
import requests_unixsocket
session = requests_unixsocket.Session()
r = session.get('http+unix://%2Fvar%2Frun%2Fall-smi.sock/metrics')
```

**Default path**: without a path, `all-smi.sock` goes into the first of these places that applies. The log names the path at startup.

1. `$RUNTIME_DIRECTORY`, which systemd sets for a unit with `RuntimeDirectory=`. With the shipped unit this is `/run/all-smi`.
2. `/var/run`, when all-smi runs as root.
3. `$XDG_RUNTIME_DIR`, when it belongs to the user and nobody else can access it.
4. `all-smi-<uid>` in the temporary directory (`$TMPDIR`, or `/tmp`). all-smi creates this directory with mode `0700` and refuses to use one that has another owner or mode.

Releases up to v0.31.3 used `/tmp/all-smi.sock` on macOS and for users other than root on Linux. Pass `--socket /tmp/all-smi.sock` to keep that path.

**Security**: The socket has mode `0600` (owner-only access) from the moment it exists. The [bearer token and the host allowlist](#restricting-access) do not apply to it.

**Existing files**: a socket that no process listens on any more is replaced. Anything else at the path, such as a regular file or the socket of a running server, stays, and the socket is not opened. A TCP listener that was requested as well keeps serving. If no listener can be opened, all-smi exits with status 1.

## Restricting Access

By default the API listens on every IPv4 interface and answers everyone, as is usual for Prometheus exporters. all-smi logs a warning about that at startup. The settings below restrict it. They are also listed in the [`[api]` configuration reference](docs/configuration.md#schema).

### Listen address

`--bind`, `ALL_SMI_API_BIND`, or `[api] bind` takes one IPv4 or IPv6 address. `127.0.0.1` or `::1` accepts connections from the same host only, for example from a reverse proxy. `::` listens on every IPv6 interface, and whether it accepts IPv4 as well follows the operating system setting (on Linux `net.ipv6.bindv6only`). Anything that is not an address stops all-smi with an error.

### Bearer token

```bash
install -m 0600 /dev/null /etc/all-smi/api-token
openssl rand -hex 32 > /etc/all-smi/api-token
ALL_SMI_API_AUTH_TOKEN_FILE=/etc/all-smi/api-token all-smi api

# `printf` is built into the shell, so the token does not appear in the process list.
printf 'Authorization: Bearer %s\n' "$(cat /etc/all-smi/api-token)" |
  curl -H @- http://localhost:9090/metrics
```

With a token configured, `/metrics`, `/snapshot`, and `/events` on the TCP listener answer `401 Unauthorized` with `WWW-Authenticate: Bearer` unless the request carries it. `/-/ready` needs no token.

| Source | Notes |
|--------|-------|
| `ALL_SMI_API_AUTH_TOKEN_FILE`, or `[api] auth_token_file` | Used first. Whitespace around the token is ignored. On Unix the file must have no access for group and others (`chmod 600`) and belong to root or to the account that all-smi runs as. A symlink is followed, and the file it leads to is checked. A Kubernetes secret that is mounted readable for a group, for example through `fsGroup`, is refused: use the environment variable instead. On Windows the permissions are not checked. |
| `ALL_SMI_API_AUTH_TOKEN` | The token itself. The programs that all-smi starts inherit it, so prefer the file. |

There is no command-line option for the token, because other users can read command lines. The token is read once at startup, so restart all-smi to change it. A source that is set but unusable, for example an empty variable or a file that others can read, stops all-smi with an error instead of leaving the API open. The same goes for `auth_token` and `allowed_hosts` in the `[api]` section, which are not settings.

The exporter does not support TLS, so the token and the metrics travel in cleartext. When clients are on other hosts, bind to `127.0.0.1` and put a reverse proxy that terminates TLS in front. all-smi logs a warning when a token is used on an address that is not loopback.

In Prometheus, set `authorization: { credentials_file: ... }` in the scrape config. `all-smi view` and `record` send the token in `ALL_SMI_AUTH_TOKEN`, but refuse to send it to another host over `http://` unless `ALL_SMI_ALLOW_INSECURE_AUTH` is set. See [Bearer token](docs/usage.md#bearer-token). A browser `EventSource` cannot send the header.

### Host allowlist

`ALL_SMI_API_ALLOWED_HOSTS` (environment only) is a comma-separated list of `host` or `host:port` values, such as `node-1.example,127.0.0.1:9090,[::1]`. An entry without a port matches every port. `/metrics`, `/snapshot`, and `/events` on the TCP listener then answer `421 Misdirected Request` when the `Host` of a request is not on the list, or missing as in some HTTP/1.0 requests. This stops a web page from reaching the API through a DNS name it controls (DNS rebinding). List every name and address that your clients use.

`/-/ready` is exempt, because orchestrator probes send the address of the pod or host. Without the variable every host is accepted. An entry that is not a host stops all-smi with an error.

### Unreadable config file

If all-smi finds a config file but cannot read it, for example because it is a symlink or has no read permission, its settings are missing. `all-smi api` then exits with status 1 instead of answering the network without the restrictions that the file may contain. It still starts when it listens only on a loopback address or a Unix socket, or when a token is set through the environment.

### Connection limits

- **Open connections.** At most 512 connections, over TCP and the Unix socket together, are open at the same time. Set `ALL_SMI_API_MAX_CONNECTIONS` to change that, or to `0` for no limit. Clients over the limit wait until a connection closes, and all-smi logs a warning the first time that happens. When both listeners are used, 16 of the connections (half of them below a limit of 32) are reserved for the Unix socket, so that clients on the network cannot lock out local ones. Each listener needs at least one, so the smallest effective limit is then 2.
- **Open files.** all-smi raises its soft limit on open files as far as the hard limit allows, and logs a warning when the connections still do not fit.
- **Idle connections.** A client has 30 seconds to send the headers of a request. This also closes a keep-alive connection that is idle for 30 seconds, so a scraper with a longer interval reconnects for each scrape. `/events` streams are not affected.
- **Clients that stop reading.** A connection is closed when data for the client has been waiting for 30 seconds and the client took none of it.
- **Not covered.** There is no limit per client. One client can hold many connections by sending a request on each of them every 30 seconds. Use a firewall or a reverse proxy where that matters.

## Readiness and the Startup Window

`/metrics` answers `200 OK` from the moment the listener binds, which is before the first collection cycle has run. That is deliberate and unchanged: an existing scraper never sees a non-200 from this endpoint. What is guaranteed on top of it is that the body is never empty. Two families are emitted unconditionally on every response, ahead of all device metrics:

| Metric | Type | Value | Labels |
|--------|------|-------|--------|
| `all_smi_up` | gauge | `1` while collection cycles complete, `0` before the first one and when collection has [stalled](#stalled-collection) | `instance`, `hostname` |
| `all_smi_build_info` | gauge | always `1` | `instance`, `hostname`, `version`, `os`, `arch` |

Without these, a scrape landing in the startup window recorded a *successful* scrape with zero samples, which reads as a silent gap in the series rather than a failed target and therefore does not alert.

### `GET /-/ready`

The dedicated readiness gate, for consumers that need a yes/no answer rather than an in-band sample.

| Condition | Status | Headers | Body |
|-----------|--------|---------|------|
| No collection cycle completed yet | `503 Service Unavailable` | `Retry-After: 1`, `Cache-Control: no-store` | `all-smi is not ready: no collection cycle has completed yet.` |
| Collection cycles complete | `200 OK` | `Cache-Control: no-store` | `all-smi is ready.` |
| The last cycle is older than the staleness threshold | `503 Service Unavailable` | `Retry-After: 1`, `Cache-Control: no-store` | `all-smi is not ready: the last collection cycle completed more than <N> s ago.` |
| The collection loop ended and the process is shutting down | `503 Service Unavailable` | `Retry-After: 1`, `Cache-Control: no-store` | `all-smi is not ready: the collection loop has stopped.` |

```bash
# Wait for real data before scraping.
until curl -sf --max-time 5 localhost:9090/-/ready >/dev/null; do sleep 1; done
```

Use `/-/ready` for Kubernetes `readinessProbe`s, load-balancer health checks, and service-startup gates. A probe pointed at `/metrics` passes immediately, before there is anything to serve. The path follows the Prometheus-ecosystem convention (`/-/ready` on Prometheus, Alertmanager, and the Pushgateway).

`all_smi_up` and `/-/ready` are two views of one verdict and cannot disagree. Do not use `/-/ready` as a liveness probe: it is 503 during a slow start too, and all-smi exits by itself when its collection loop ends.

### Stalled collection

From the first completed collection cycle on, `/metrics` also reports on collection itself:

| Metric | Type | Value | Labels |
|--------|------|-------|--------|
| `all_smi_last_collection_timestamp_seconds` | gauge | Unix time at which the last cycle completed | `instance`, `hostname` |
| `all_smi_collection_duration_seconds` | gauge | Duration of the last cycle | `instance`, `hostname` |
| `all_smi_collection_section_errors_total` | counter | Cycles in which a section produced no data | `instance`, `hostname`, `section`, `kind` |

`section` is `gpu`, `cpu`, `memory`, `chassis`, `process` (only with `--processes`), or `storage`. `kind` is `timeout`, `busy`, `panic`, or `error`, as in the `errors` array of [`/snapshot`](#get-snapshot). Every pair is exported from the first cycle on, at `0`.

**One section hangs.** Each section gets 10 times the collection interval, at least 30 s and at most 300 s, to answer. Set `ALL_SMI_API_SECTION_TIMEOUT_SECS` (1 to 3600) to change that. The cycle in which a driver call or vendor tool hangs lasts that long, and the other sections keep their previous values during it. Later cycles skip the section and count it as `busy` until the call returns, so the others are current again. The section's series are missing from `/metrics` meanwhile, its energy counters included. Chassis power that is only the sum of the GPUs goes with the GPU section. `all_smi_up` stays `1`. Energy used during an outage longer than `energy.gap_interpolate_seconds` is not counted.

**One section is slow.** A reader that takes longer than the timeout but does return is called again in a later cycle, which then waits for the whole timeout again. The other sections can therefore repeatedly be as old as the section timeout while `all_smi_up` is `1`. `all_smi_last_collection_timestamp_seconds` shows it. Set `ALL_SMI_API_SECTION_TIMEOUT_SECS` to a lower value to shorten these waits.

**No cycle completes.** Once the last cycle is older than the section timeout plus two intervals (36 s by default), `/metrics` still answers `200 OK` but contains only `all_smi_up 0`, `all_smi_build_info`, and the three families above with their last values. Prometheus then ends the device series instead of extending old readings. Everything returns with the next completed cycle.

**The collection loop ends.** all-smi drains open requests, saves the energy totals, and exits with status 1, so that a service manager restarts it.

### Useful queries

```promql
# Exporters that answer but have no current data.
all_smi_up == 0

# Age of the data in seconds, also while collection is stalled.
time() - all_smi_last_collection_timestamp_seconds

# Hosts on which a section produced no data in the last 10 minutes.
sum by (instance, section) (increase(all_smi_collection_section_errors_total[10m])) > 0

# Attach the running version to any series.
all_smi_gpu_utilization * on (instance) group_left(version) all_smi_build_info

# Version skew across the fleet.
count by (version) (all_smi_build_info)
```

## JSON Endpoints (Streaming + One-Shot)

Alongside `/metrics`, API mode exposes two JSON endpoints that share the
same schema as the `snapshot` subcommand (`schema: 1`). `timestamp` is
when the collection of the frame started.

### `GET /snapshot`

One-shot JSON payload reflecting the latest collection cycle. When the
last cached frame is older than `2 × interval` (or no cycle has
completed yet), the handler waits up to one interval for the next
collection cycle and, if none arrives, runs a fresh collection so the
response never silently serves stale data. A fresh collection is reused
for requests that arrive within the next interval and ask for sections it
covers.

Each entry of `errors` has a `section`, a `kind` (`timeout`, `panic`,
`error`, or `busy`) and a `message`. `busy` means the section was skipped
because its previous reader call has not returned yet; the section is
absent from that response and comes back once the reader does.

```
GET /snapshot
Content-Type: application/json
Cache-Control: no-store
X-Accel-Buffering: no

{
  "schema": 1,
  "timestamp": "2026-04-20T12:34:56Z",
  "hostname": "gpu-01",
  "gpus":   [ … ],
  "cpus":   [ … ],
  "memory": [ … ],
  "chassis":[ … ],
  "errors": []
}
```

**Query parameters**

| Parameter | Default | Meaning |
|-----------|---------|---------|
| `include` | `gpu,cpu,memory,chassis` | Comma-separated sections. Valid values: `gpu`, `cpu`, `memory`, `chassis`, `process`, `storage`. |
| `pretty`  | `0` | Pretty-print the JSON body when `1` / `true` / `yes`. |

### `GET /events`

Server-Sent Events stream. Emits one JSON frame per collection cycle.

```
GET /events
Accept: text/event-stream

event: snapshot
id: 2026-04-20T12:34:56Z
data: {"schema":1,"timestamp":"2026-04-20T12:34:56Z", …}

event: snapshot
id: 2026-04-20T12:34:57Z
data: { … }
```

**Query parameters**

| Parameter | Default | Meaning |
|-----------|---------|---------|
| `include` | `gpu,cpu,memory,chassis` | Same grammar as `/snapshot`. |
| `throttle` | = collection interval | Minimum seconds between emitted events. Clamped to `>=` the collection interval. |
| `heartbeat` | `30` | Keep-alive comment interval in seconds, at most 60. |

**Keep-alive and lag**

The server emits a bare SSE comment every `heartbeat` seconds so reverse
proxies do not idle-timeout the connection:

```
: keep-alive
```

When a client falls behind the server's broadcast buffer, the stream
inserts a synthetic `lag` event and continues with the freshest live
frame:

```
event: lag
data: {"dropped": 3}
```

**Reconnect**

`Last-Event-ID` is accepted but never triggers history replay — `all-smi`
does not retain historical frames. On reconnect the client resumes with
the next live frame regardless of the ID it sent.

**Server shutdown**

After a shutdown signal the server stops accepting connections, gives
open requests 3 seconds to finish, and then closes what is left,
including `/events` streams.

**Reverse-proxy guidance**

The response advertises `X-Accel-Buffering: no` and `Cache-Control:
no-store`. nginx operators should additionally set `proxy_buffering
off;` on the location block. haproxy users want `option http-buffer-request`
turned off for the SSE route.

**Example clients**

- [`examples/sse_client.html`](examples/sse_client.html) — browser
  `EventSource` demo.
- `curl -N http://localhost:9090/events` — raw inspection.

### Security knobs

For the listen address, the bearer token, the host allowlist, and connection limits, see [Restricting access](#restricting-access).

| Env var | Default | Effect |
|---------|---------|--------|
| `ALL_SMI_API_CORS_ALLOWED_ORIGINS` | (empty → **no CORS**) | Comma-separated list of origins permitted to read `/metrics`, `/snapshot`, and `/events` cross-origin. Set to `*` to allow all origins; a warning is logged in that case. |
| `ALL_SMI_API_MAX_SSE_SUBSCRIBERS` | `256` | Cap on concurrent `/events` subscribers. Extra clients get `503 Service Unavailable` with `Retry-After: 5`. `/snapshot` requests do not count. Set to `0` to disable the cap. |

The default CORS posture blocks cross-origin browser reads of the live
telemetry stream. That includes process command lines (when
`--processes` is enabled), usernames, GPU utilization, and power
consumption — keep the allowlist narrow.

**Process scope and command lines.** `--processes` exports only
processes that use an accelerator. `--process-scope all` adds every
other process on the host on readers that list them (NVIDIA, Jetson,
Tenstorrent, and AMD or Intel on Windows). `--process-command argv0`
exports only the text up to the first whitespace of each command line,
and `--process-command omit` an empty string. Both settings apply to
`/metrics`, `/snapshot`, and `/events` alike, and without `--processes`
no surface returns process data, whatever `?include=` asks for. Patterns
such as `--password=...` are not redacted; use `argv0` or `omit` where
command lines may carry secrets.

**Process label truncation.** `command`, `process_name`, and `user`
fields are truncated at 256 / 128 / 128 bytes respectively on all
output surfaces (Prometheus `/metrics`, JSON `/snapshot`, and SSE
`/events`). Longer strings are emitted with a trailing
`...(N bytes truncated)` marker. This caps scrape-response
amplification and limits the blast radius of secrets that happen to
live in argv.

For command-line exports and recording, see [Snapshots, recording, and replay](docs/recording-and-scripting.md). For background operation, see [Running as a service](docs/services.md).

## Energy accounting

`all_smi_energy_consumed_joules_total` is a lifetime energy counter with `host` and `scope` labels (`gpu`, `cpu`, or `chassis`); GPU samples also carry `gpu_index` and `gpu_uuid`. Resetting the TUI session with `R` does not reset this counter. A missed poll is bridged with the last reading, but CPU and chassis time that was polled without a power reading for longer than `gap_interpolate_seconds` is not counted, so on Apple Silicon these totals can miss time (see [Apple Silicon power availability](#apple-silicon-power-availability)). Configure persistence and cost estimates through [`[energy]`](docs/configuration.md#schema).

## Available Metrics

### GPU Metrics (All Platforms)

The base labels of every `all_smi_gpu_*` series are `gpu` (device name), `instance`, `gpu_uuid`, and `gpu_index`. NPUs use the same generic series and labels, so one query covers mixed clusters; vendor-specific NPU series use `npu`, `instance`, `npu_uuid`, and `npu_index` instead.

| Metric                                | Description                | Unit    | Labels                                    |
|---------------------------------------|----------------------------|---------|-------------------------------------------|
| `all_smi_gpu_utilization`             | GPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_used_bytes`       | GPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_total_bytes`      | GPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_temperature_celsius`     | GPU temperature            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_power_consumption_watts` | GPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_frequency_mhz`           | GPU frequency              | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_fan_speed_rpm`           | GPU fan speed              | RPM     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_fan_duty_cycle`          | GPU fan duty cycle         | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_pcie_gen_current`        | Current PCIe generation    | -       | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_pcie_width_current`      | Current PCIe link width    | -       | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_free_bytes`       | GPU memory free            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_hotspot_temperature_celsius` | GPU hotspot temperature | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_temperature_celsius` | GPU memory die temperature | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_controller_activity` | GPU memory controller activity | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_process_vram_used_bytes` | VRAM used by the all-smi process | bytes | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_process_vram_budget_bytes` | VRAM budget of the all-smi process | bytes | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_engine_utilization`      | GPU engine utilization, one row per engine class | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index`, `engine` |
| `all_smi_gpu_clock_domain_current_mhz` | GPU clock domain frequency, one row per clock domain | MHz | `gpu`, `instance`, `gpu_uuid`, `gpu_index`, `domain` |
| `all_smi_gpu_info`                    | GPU device information     | info    | base labels plus `type` and the static details the reader provides |

`all_smi_gpu_fan_speed_rpm` is emitted only by devices that expose a fan tachometer: AMD via amdgpu on Linux and ADL on Windows, and Intel via hwmon `fan1_input` or Level Zero Sysman. Passively cooled datacenter cards omit the series entirely, so absence means "no tachometer" rather than "fan stopped". A Level Zero device whose driver exposes no tachometer reports its fan as a duty cycle instead, which ships as `all_smi_gpu_fan_duty_cycle`; the two families never appear together on one device. The legacy `fan_speed` label on `all_smi_gpu_info` is gone: the reading ships only as the gauges.

The two PCIe current gauges ship on NVIDIA NVML hosts and on Linux AMD hosts, but the two vendors report different freshness. On NVIDIA the reading is the link state seen when the reader initialised (it lives in the startup-cached static detail map, the same contract as `all_smi_gpu_clock_memory_max_mhz` and `power_limit_current`); on Linux AMD it is live and re-read on every poll, because AMD GPUs retrain the link with the power state. Both widths are bare lane counts (`16`), not `x16`.

The AMD ADL sensor gauges (`all_smi_gpu_hotspot_temperature_celsius`, `all_smi_gpu_memory_temperature_celsius`, `all_smi_gpu_memory_controller_activity`) ship on Windows hosts with the AMD driver, live and re-read on every poll; they are absent when a sensor does not answer, and a card without the AMD ADL library publishes none of them. `all_smi_gpu_memory_free_bytes` ships on Intel Gaudi hosts, taken from hl-smi's own CSV column rather than derived as total minus used. `all_smi_gpu_process_vram_used_bytes` and `all_smi_gpu_process_vram_budget_bytes` ship on Windows hosts: both are scoped to the process running all-smi, which is always the exporter itself, so the dimension collapses onto the device row and neither is mixed into the system-wide `all_smi_gpu_memory_used_bytes`.

On Windows, `all_smi_gpu_power_consumption_watts` is omitted for the integrated GPU of an AMD APU: the driver's power sensors there cover the whole package, CPU cores included. On a host with no other GPU, `all_smi_chassis_power_watts` is omitted too unless the chassis has a reading of its own, and neither the GPU nor that chassis accumulates `all_smi_energy_consumed_joules_total`. Discrete Radeon cards report it through ADL. The `Variant` detail (`Integrated` or `Discrete`) comes from the AMD driver when it answers, so it does not depend on how much memory the BIOS reserves for the GPU.

`all_smi_gpu_engine_utilization` and `all_smi_gpu_clock_domain_current_mhz` ship on Intel hosts, one row per discovered engine class and clock domain. The `engine` label carries the class name, and the `domain` label the clock domain; a Level Zero-sourced row keeps the driver's `(L0)` qualifier in its label value, so the two provenances stay distinct series rather than flipping one series between samples.

### `all_smi_gpu_info` carries device identity only

The label set of `all_smi_gpu_info` describes what a device *is*: name, instance, UUID, index, type, and the reader's static details (serial, firmware, driver and library versions, PCI address, and so on). A changing reading does not belong on it. Prometheus identifies a series by its full label set, so a label whose value moves between scrapes starts a new series on each scrape and leaves the previous one stale, making series and index cardinality grow with the number of scrapes instead of the number of devices. Readings have a dedicated series instead, which is also what makes `group_left` joins against `all_smi_gpu_info` stable over a range.

The sweep is complete: every `detail` key whose value is a continuously varying measurement is registered in `detail_keys::VOLATILE_DETAIL_KEYS`, and each one's reading ships as a dedicated series. A registry entry matches by exact key, by the sanitized label name it would have produced, or, for the Intel engine and clock families a reader builds at runtime, by a reserved key prefix. Keys that hold a discrete state (`Status`, `Performance State`), a settable limit or mode, or a provenance string are identity and stay labels.

Readings that used to ride on this label set, and the series that carries each of them now:

| Former label                                     | Devices             | Read it from                                           |
|--------------------------------------------------|---------------------|---------------------------------------------------------|
| `card_power_watts`                               | Rebellions ATOM Max | `all_smi_gpu_card_power_watts` (new; see the Rebellions section, and do not sum it) |
| `vdd_voltage`, `current`                         | Tenstorrent         | `all_smi_tenstorrent_voltage_volts`, `all_smi_tenstorrent_current_amperes` |
| `asic_temperature`, `vr_temperature`, `inlet_temperature` | Tenstorrent | `all_smi_tenstorrent_asic_temperature_celsius`, `all_smi_tenstorrent_vreg_temperature_celsius`, `all_smi_tenstorrent_inlet_temperature_celsius` |
| `ai_clock`, `arc_clock`, `axi_clock`             | Tenstorrent         | `all_smi_tenstorrent_aiclk_mhz`, `all_smi_tenstorrent_arcclk_mhz`, `all_smi_tenstorrent_axiclk_mhz` |
| `combined_power_mw`                              | Apple Silicon       | `all_smi_combined_power_watts` (the same reading, in watts) |
| `cpu_temperature`                                | Apple Silicon       | `all_smi_cpu_temperature_celsius`                       |
| `gpu_temperature`                                | Apple Silicon       | `all_smi_gpu_temperature_celsius`                       |
| `frequency`                                      | Furiosa             | `all_smi_gpu_frequency_mhz`                             |
| `current_power`                                  | Intel Gaudi, Google TPU | `all_smi_gpu_power_consumption_watts`                |
| `used_memory`                                    | Intel Gaudi, Google TPU | `all_smi_gpu_memory_used_bytes`                      |
| `hlo_queue_size`, `hlo_exec_mean`, `hlo_exec_p50`, `hlo_exec_p90`, `hlo_exec_p95`, `hlo_exec_p99_9` | Google TPU | `all_smi_tpu_hlo_queue_size`, `all_smi_tpu_hlo_exec_mean_microseconds`, and the `p50`, `p90`, `p95` and `p999` variants |
| `pcie_generation`, `pcie_width`                  | NVIDIA             | `all_smi_gpu_pcie_gen_current`, `all_smi_gpu_pcie_width_current` (new; the width is a bare lane count rather than `x16`, and the reading is the link state at reader initialisation) |
| `current_link`                                   | AMD (Linux)        | `all_smi_gpu_pcie_gen_current`, `all_smi_gpu_pcie_width_current` (live) |
| `memory_clock`                                   | AMD (Linux, Windows ADL) | `all_smi_gpu_clock_memory_current_mhz` (live; both vendors write the same bare-`MHz` key) |
| `fan_speed`                                      | AMD, Intel         | `all_smi_gpu_fan_speed_rpm`, or `all_smi_gpu_fan_duty_cycle` for a Level Zero device whose driver exposes no tachometer |
| `free_memory`                                    | Intel Gaudi        | `all_smi_gpu_memory_free_bytes` (the same reading, in bytes, taken from hl-smi's CSV column) |
| `hotspot_temperature`                            | AMD (Windows ADL)  | `all_smi_gpu_hotspot_temperature_celsius`               |
| `memory_temperature`                             | AMD (Windows ADL)  | `all_smi_gpu_memory_temperature_celsius`                |
| `memory_controller_activity`                     | AMD (Windows ADL)  | `all_smi_gpu_memory_controller_activity`                |
| `vram_usage__this_process_`, `vram_budget__this_process_` | Windows (DXGI) | `all_smi_gpu_process_vram_used_bytes`, `all_smi_gpu_process_vram_budget_bytes` |
| `power__l0_`                                     | Intel (Level Zero) | `all_smi_gpu_power_consumption_watts` (the same reading, assigned to the typed power field) |
| `engine__<class>`, `engine__<class>__l0_`        | Intel (sysfs, Level Zero) | `all_smi_gpu_engine_utilization`, one row per engine class keyed by the `engine` label |
| `frequency__<domain>__l0_`                       | Intel (Level Zero) | `all_smi_gpu_clock_domain_current_mhz`, one row per clock domain keyed by the `domain` label |

This is an intentional exposition change: a scraper or dashboard that read any of these off `all_smi_gpu_info` must move to the series named above. Three differences are worth knowing when migrating. `all_smi_cpu_temperature_celsius` and `all_smi_gpu_temperature_celsius` are whole degrees, while the old Apple Silicon labels carried one decimal, so a migrated panel loses that decimal. `all_smi_cpu_temperature_celsius` carries the CPU label set (`cpu_model`, `instance`, `hostname`, `index`), not the GPU one, so a panel that joined on `gpu_uuid` joins on `instance` instead. And the Intel engine rows gained an `engine` label carrying the class name, so a panel that read `Engine: <class>` off the identity series filters on `engine="<class>"` instead.

The exposition also sorts these labels by name, so an unchanged device renders byte-identically from scrape to scrape and two scrapes can be compared with `diff`.

### Unified AI Acceleration Library Labels

The `all_smi_gpu_info` metric includes standardized labels for AI acceleration libraries across all GPU/accelerator platforms. These unified labels allow platform-agnostic queries and dashboards:

| Label         | Description                              | Example Values                    |
|---------------|------------------------------------------|-----------------------------------|
| `lib_name`    | Name of the AI acceleration library      | `CUDA`, `ROCm`, `Metal`          |
| `lib_version` | Version of the AI acceleration library   | `13.0`, `7.0.2`, `Metal 3`       |

#### Platform-Specific Library Mappings

| Platform          | lib_name | lib_version Source | Platform-Specific Label |
|-------------------|----------|-------------------|-------------------------|
| NVIDIA GPU        | `CUDA`   | CUDA version      | `cuda_version`         |
| AMD GPU           | `ROCm`   | ROCm version      | `rocm_version`         |
| NVIDIA Jetson     | `CUDA`   | CUDA version      | `cuda_version`         |
| Apple Silicon     | `Metal`  | Metal version     | N/A                    |
| Intel Gaudi       | `Habana` | Driver version    | N/A                    |
| Google TPU        | `libtpu` | Runtime version   | N/A                    |
| Tenstorrent       | `Luwen`  | ARC firmware version | `arc_fw_version`    |
| Rebellions        | `RBLN-SDK` | Kernel driver version | `kmd_version`      |

**Note**: Platform-specific labels (e.g., `cuda_version`, `rocm_version`) are maintained for backward compatibility with existing queries and dashboards.

#### Example PromQL Queries

```promql
# Count devices by AI library type
count by (lib_name) (all_smi_gpu_info)

# Get all CUDA devices with version 12 or higher
all_smi_gpu_info{lib_name="CUDA", lib_version=~"1[2-9].*|[2-9][0-9].*"}

# Alert on outdated ROCm versions (< 7.0)
all_smi_gpu_info{lib_name="ROCm", lib_version!~"[7-9].*"} == 1

# Cross-platform library distribution
sum by (lib_name, lib_version) (all_smi_gpu_info)

# Find all devices using Metal (Apple Silicon)
all_smi_gpu_info{lib_name="Metal"}

# Monitor library version consistency across cluster
count by (lib_name, lib_version) (all_smi_gpu_info) > 1
```

### NVIDIA GPU Specific Metrics

| Metric                                                    | Description                                                        | Unit    | Labels                               |
|-----------------------------------------------------------|--------------------------------------------------------------------|---------|--------------------------------------|
| `all_smi_gpu_performance_state`                           | GPU performance state (P0=0 … P15=15; omitted when not reported)  | -       | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_temperature_threshold_slowdown_celsius`      | Slowdown temperature threshold                                     | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_temperature_threshold_shutdown_celsius`      | Shutdown temperature threshold                                     | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_temperature_threshold_max_operating_celsius` | Maximum operating temperature threshold                            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_temperature_threshold_acoustic_celsius`      | Acoustic (fan-noise) temperature threshold                         | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_clock_graphics_max_mhz`                      | Maximum graphics clock                                             | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_clock_memory_max_mhz`                        | Maximum memory clock                                               | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_power_limit_current_watts`                   | Current power limit                                                | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |
| `all_smi_gpu_power_limit_max_watts`                       | Maximum power limit                                                | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index`   |

**Notes:**
- Threshold metrics (`temperature_threshold_*`) and `performance_state` are NVIDIA-only. Each metric is emitted only when the driver exposes the value; hosts where the driver does not report a given threshold simply omit that metric line.
- `performance_state` maps NVML `PerformanceState` variants: P0 (maximum performance) = 0 through P15 = 15. The `Unknown` sentinel is suppressed (`None`) rather than emitted.
- The acoustic threshold is available on newer drivers and some GPU SKUs; older drivers leave it absent.
- The two PCIe current gauges have moved to the all-platform GPU table, where they also cover Linux AMD hosts (see above for the freshness difference). The NVIDIA `all_smi_gpu_info` labels `pcie_generation` and `pcie_width` (the latter `"x16"`) are removed, not renamed; their readings travel as the two gauges instead, written from the same NVML reads under `detail.pcie_gen_current` and `detail.pcie_width_current`. NVIDIA's static `pcie_gen_max` and `pcie_width_max` remain `all_smi_gpu_info` labels, unchanged.

### NVIDIA Hardware Details Metrics

Extended NVIDIA hardware detail metrics (NUMA topology, GSP firmware, NvLink topology, and GPU Performance Monitoring). All metrics in this group share the same four-label base set as other NVIDIA-specific metrics (`gpu`, `instance`, `gpu_uuid`, `gpu_index`) and are omitted entirely for non-NVIDIA devices, on older drivers that do not expose the underlying NVML APIs, or when the field value is unavailable.

| Metric                                    | Description                                                                                                      | Unit  | Labels                                                               |
|-------------------------------------------|------------------------------------------------------------------------------------------------------------------|-------|----------------------------------------------------------------------|
| `all_smi_gpu_numa_node_id`                | NUMA node the GPU is attached to; omitted when the host has no NUMA topology or the driver does not report one   | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`                                   |
| `all_smi_gpu_gsp_firmware_mode`           | GSP firmware mode: `0`=disabled, `1`=enabled, `2`=default; omitted on pre-R525 drivers or non-datacenter SKUs  | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`                                   |
| `all_smi_gpu_gsp_firmware_version_info`   | Info-style metric (value always 1) carrying the GSP firmware version string in a `version` label                | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`, `version`                        |
| `all_smi_nvlink_remote_device_type`       | Info-style metric (value always 1) per active NvLink; classification in `remote_type` label                     | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`, `link_index`, `remote_type`      |
| `all_smi_gpu_sm_occupancy`                | GPM-reported SM occupancy fraction (0.0–1.0); omitted on pre-Hopper GPUs or when GPM has not yet sampled        | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`                                   |
| `all_smi_gpu_memory_bandwidth_utilization`| GPM-reported DRAM bandwidth utilization fraction (0.0–1.0); omitted when GPM is unsupported or unsampled        | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index`                                   |

**Label values for `all_smi_nvlink_remote_device_type`:**

| Label        | Values                                   | Description                                       |
|--------------|------------------------------------------|---------------------------------------------------|
| `link_index` | `"0"`, `"1"`, …                         | NvLink port index on the GPU                      |
| `remote_type`| `"gpu"`, `"switch"`, `"ibmnpu"`, `"unknown"` | Classification of the remote endpoint        |

**Notes:**
- `all_smi_gpu_numa_node_id`: NVML reports `-1` for GPUs without a NUMA attachment; this value is canonicalised to `None` and the metric is omitted rather than emitting a negative number.
- `all_smi_gpu_gsp_firmware_version_info`: the `version` label carries a string such as `"550.54.15"`. Because the version is static for the lifetime of the driver, it is cached after the first successful NVML call.
- `all_smi_nvlink_remote_device_type`: one metric row is emitted per active NvLink. A GPU with no active links produces no rows for this metric family.
- `all_smi_gpu_sm_occupancy` and `all_smi_gpu_memory_bandwidth_utilization`: GPM requires a two-sample handshake before values are available. Until the handshake completes the exporter holds `None` for both fields and emits nothing, preventing spurious zero readings. These metrics are currently plumbing only — values are populated on Hopper and later hardware when the GPM handshake succeeds.
- To simulate the full set of extended hardware detail metrics (including the thermal thresholds and `performance_state` listed in the NVIDIA GPU Specific Metrics table above) in development/testing without a modern NVIDIA driver, set `ALL_SMI_MOCK_HARDWARE_DETAILS=1` when running with the `mock` feature. When unset, the mock omits these families to simulate an older driver that does not expose the underlying NVML APIs.

### NVIDIA vGPU Metrics

NVIDIA vGPU metrics are emitted only on hosts with vGPU SR-IOV enabled. Non-vGPU hosts produce no output for these metric families.

#### Host-Level vGPU Metrics

| Metric                         | Description                                               | Unit  | Labels                                                                  |
|--------------------------------|-----------------------------------------------------------|-------|-------------------------------------------------------------------------|
| `all_smi_vgpu_host_mode`       | vGPU host mode (0=NonSriov, 1=Sriov, 2=Disabled)         | gauge | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `host_mode`        |
| `all_smi_vgpu_scheduler_state` | vGPU scheduler ARR mode (0=unsupported, 1=off, 2=ARR)    | gauge | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `arr_supported`    |
| `all_smi_vgpu_scheduler_policy`| vGPU scheduler policy id                                 | gauge | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`                     |

#### Per-vGPU Instance Metrics

| Metric                           | Description                                             | Unit    | Labels                                                                                              |
|----------------------------------|---------------------------------------------------------|---------|-----------------------------------------------------------------------------------------------------|
| `all_smi_vgpu_utilization`       | Per-vGPU GPU utilization percentage (0-100)             | percent | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `vgpu_id`, `vgpu_uuid`, `vgpu_type`, `vgpu_vm_id` |
| `all_smi_vgpu_memory_utilization`| Per-vGPU memory bandwidth utilization percentage (0-100)| percent | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `vgpu_id`, `vgpu_uuid`, `vgpu_type`, `vgpu_vm_id` |
| `all_smi_vgpu_memory_used_bytes` | Per-vGPU framebuffer memory used                        | bytes   | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `vgpu_id`, `vgpu_uuid`, `vgpu_type`, `vgpu_vm_id` |
| `all_smi_vgpu_memory_total_bytes`| Per-vGPU framebuffer memory budget                      | bytes   | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `vgpu_id`, `vgpu_uuid`, `vgpu_type`, `vgpu_vm_id` |
| `all_smi_vgpu_active`            | Per-vGPU liveness (1=accounting PID active, 0=idle)     | gauge   | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `vgpu_id`, `vgpu_uuid`, `vgpu_type`, `vgpu_vm_id` |

**Notes:**
- `vgpu_utilization` is only emitted when NVML accounting data is available for the vGPU instance.
- `vgpu_memory_utilization` is only emitted when NVML reports memory bandwidth usage.
- The `vgpu_vm_id` label carries the owning VM identifier so remote scrapers can reconstruct the same VM column shown in the TUI.
- To simulate vGPU responses in development/testing without real vGPU hardware, set `ALL_SMI_MOCK_VGPU=1` when running with the `mock` feature.

### NVIDIA MIG Metrics

NVIDIA MIG (Multi-Instance GPU) metrics are emitted only on hosts where at least one GPU has MIG mode enabled or has active MIG instances. Non-MIG hosts produce no output for these metric families.

#### Per-GPU MIG Mode

| Metric                  | Description                                         | Unit  | Labels                                                          |
|-------------------------|-----------------------------------------------------|-------|-----------------------------------------------------------------|
| `all_smi_gpu_mig_mode`  | MIG mode per parent GPU (1=enabled, 0=disabled)     | gauge | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`             |

#### Per-MIG-Instance Metrics

| Metric                                    | Description                                           | Unit    | Labels                                                                                                                    |
|-------------------------------------------|-------------------------------------------------------|---------|---------------------------------------------------------------------------------------------------------------------------|
| `all_smi_mig_instance_utilization_gpu`    | Per-MIG-instance GPU SM utilization percentage (0-100)| percent | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `mig_instance`, `mig_uuid`, `mig_profile`, `gpu_instance_id`, `compute_instance_id` |
| `all_smi_mig_instance_utilization_memory` | Per-MIG-instance memory bandwidth utilization (0-100) | percent | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `mig_instance`, `mig_uuid`, `mig_profile`, `gpu_instance_id`, `compute_instance_id` |
| `all_smi_mig_instance_memory_used_bytes`  | Per-MIG-instance framebuffer memory used              | bytes   | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `mig_instance`, `mig_uuid`, `mig_profile`, `gpu_instance_id`, `compute_instance_id` |
| `all_smi_mig_instance_memory_total_bytes` | Per-MIG-instance framebuffer memory total carve-out   | bytes   | `gpu_index`, `gpu_uuid`, `gpu`, `instance`, `host`, `mig_instance`, `mig_uuid`, `mig_profile`, `gpu_instance_id`, `compute_instance_id` |

**Label descriptions for per-instance metrics:**

| Label                | Description                                                                 |
|----------------------|-----------------------------------------------------------------------------|
| `gpu_index`          | Physical GPU index on the host                                              |
| `gpu_uuid`           | UUID of the parent physical GPU                                             |
| `gpu`                | Name of the parent GPU model                                                |
| `instance`           | Prometheus instance label (hostname or host:port)                           |
| `host`               | Hostname of the server                                                      |
| `mig_instance`       | MIG instance ordinal index within the parent GPU                            |
| `mig_uuid`           | UUID of the MIG compute instance (assigned by NVML)                         |
| `mig_profile`        | MIG profile name (e.g. `1g.5gb`, `3g.20gb`, `7g.40gb`)                    |
| `gpu_instance_id`    | NVML GPU instance ID; empty string when not reported by the driver          |
| `compute_instance_id`| NVML compute instance ID; empty string when not reported by the driver      |

**Notes:**
- `all_smi_mig_instance_utilization_gpu` and `all_smi_mig_instance_utilization_memory` are emitted only when NVML reports utilization for that instance; the metric line is absent when the value is unavailable.
- `gpu_instance_id` and `compute_instance_id` are emitted as empty string labels when NVML cannot report them, preserving round-trip fidelity in the remote parser.
- MIG instances appear as nested rows under their parent GPU in the TUI, matched by `gpu_uuid` with a hostname+GPU-name fallback.
- `all_smi_gpu_mig_mode` is emitted for every GPU that supports MIG (enabled or disabled), so consumers can detect mode transitions even when no instances are active.
- To simulate MIG responses in development/testing without MIG hardware, set `ALL_SMI_MOCK_MIG=1` when running with the `mock` feature.

### NVIDIA DLA Metrics (Jetson and RTX Spark N1X)

| Metric                            | Description                                                  | Unit    | Labels                  |
|-----------------------------------|--------------------------------------------------------------|---------|-------------------------|
| `all_smi_dla_utilization`         | DLA (Deep Learning Accelerator) utilization                  | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_dla_power_watts`         | DLA power consumption                                        | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_dla_frequency_mhz`       | DLA engine clock                                             | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_dla_max_frequency_mhz`   | DLA maximum engine clock                                     | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_dla_clock_memory_mhz`    | DLA memory clock                                             | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_dla_temperature_celsius` | DLA temperature                                              | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |

On the NVIDIA RTX Spark N1X (Windows on ARM64) the NPU that NVML lists as a separate `DLA-` device is folded into the GPU row, so these series carry the GPU's labels instead of a device of their own. Every series except `all_smi_dla_utilization` is omitted when the driver does not report it. NVML exposes no DLA engine clock on N1X, so `all_smi_dla_frequency_mhz` and `all_smi_dla_max_frequency_mhz` come from the NPU adapter's D3DKMT node performance data, the source `nvidia-smi -q` uses for its `DLA Clocks` section; the remote view parses both back and drops values above 100000 MHz.

### AMD GPU Specific Metrics

AMD GPUs (Radeon and Instinct series) provide comprehensive monitoring through ROCm and the DRM subsystem:

| Metric                        | Description                              | Unit    | Labels                                      |
|-------------------------------|------------------------------------------|---------|---------------------------------------------|
| `all_smi_gpu_clock_memory_current_mhz` | Current memory clock            | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index`  |

**Additional Details Available** (in `all_smi_gpu_info` labels):
- **Driver Version**: AMDGPU kernel driver version (e.g., "30.10.1")
- **ROCm Version**: ROCm software stack version (e.g., "7.0.2")
- **PCIe Information**: The negotiated link ships as the `all_smi_gpu_pcie_gen_current` and `all_smi_gpu_pcie_width_current` gauges, re-read live on every poll; the static max GPU/system link capabilities remain labels
- **VBIOS**: Version and date information
- **Power Management**: Current, minimum, and maximum power cap values
- **ASIC Information**: Device ID, revision ID, ASIC name
- **Memory Clock**: Current memory clock frequency, shipped as the `all_smi_gpu_clock_memory_current_mhz` gauge

The per-poll readings no longer ride on `all_smi_gpu_info` labels: `Current Link` (formatted `Gen<N> x<W>`) now ships as the two PCIe current gauges, `Memory Clock` as `all_smi_gpu_clock_memory_current_mhz`, and the tachometer reading only as `all_smi_gpu_fan_speed_rpm`. The same gauge covers Windows: the AMD ADL reader writes the same bare-`MHz` key from PMLog, so both vendors feed one memory-clock family, and the four ADL sensor readings on Windows (edge temperature floors at 0 in the typed field, so a sub-zero die on a cold-started machine keeps its true value only in the detail string) ship as the `all_smi_gpu_hotspot_temperature_celsius`, `all_smi_gpu_memory_temperature_celsius` and `all_smi_gpu_memory_controller_activity` gauges instead of labels. The rename is visible outside Prometheus too: snapshot JSON and CSV expose `detail` verbatim, so a query path such as `detail.Current Link` becomes `detail.pcie_gen_current` and `detail.pcie_width_current` (bare lane count), `detail.Memory Clock` becomes `detail.clock_memory_current` (bare MHz), and the values are numbers rather than unit-suffixed strings. The static `Max GPU Link`, `Max System Link`, `Min DPM Link` and `Max DPM Link` labels are unchanged.

**Process Tracking**:
- AMD GPU process detection uses `fdinfo` from `/proc/<pid>/fdinfo/` for accurate memory tracking
- Tracks both VRAM and GTT memory usage per process
- Available with `--processes` flag in API mode

**Platform Requirements** (Linux):
- Requires the `amdgpu` driver and the `liball_smi_amd.so` companion library, which carries the libdrm dependency; see [hardware requirements](docs/installation.md#platform-specific-requirements)
- Requires access to the `/dev/dri` devices, through root or the `video`/`render` groups
- Only available in glibc builds (not musl static builds)

### Apple Silicon GPU Specific Metrics

| Metric                          | Description            | Unit  | Labels                           |
|---------------------------------|------------------------|-------|----------------------------------|
| `all_smi_ane_utilization`       | ANE power (legacy name) | mW   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_ane_power_watts`       | ANE power consumption  | watts | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_combined_power_watts`  | CPU + GPU + ANE power  | watts | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_thermal_pressure_info` | Thermal pressure level | info  | `gpu`, `instance`, `gpu_uuid`, `gpu_index`, `level` |

Note: on Apple Silicon `all_smi_gpu_temperature_celsius` reports the SMC die reading, falling back to the CPU die when the GPU thermistor keys are not exposed, and is omitted entirely when neither sensor answers; `all_smi_thermal_pressure_info` reports the OS thermal pressure level alongside it. The CPU die reading is also published on its own as `all_smi_cpu_temperature_celsius`.

#### Apple Silicon power availability

macOS updates its CPU, ANE, and DRAM energy counters only while a process holding a private Apple entitlement samples them; all-smi needs no sudo and does not start such a process. A series whose rail has no reading is omitted, never reported as 0:

- CPU power (`all_smi_cpu_power_consumption_watts`, `all_smi_chassis_cpu_power_watts`) comes from the counters while they are being published. Otherwise it is estimated from the power management processor's energy histograms where the chip has them (found on M4, M5 Max, M5 Ultra, and M6, and absent on M1 Ultra, M2 Max, and M3 Ultra). On an M5 Max the estimate stayed within 1.5 W of the live counter between 0.5 W and 39 W. On M4 and M6 there was no live counter to compare with, so its accuracy there is unverified.
- ANE power (`all_smi_ane_utilization`, `all_smi_ane_power_watts`, `all_smi_chassis_ane_power_watts`) has no second source and is omitted while the counters are not published.
- GPU power uses a counter that is always published.
- Totals (`all_smi_combined_power_watts`, `all_smi_chassis_power_watts`) need both CPU and GPU power, and are omitted otherwise. Without an ANE reading they are CPU + GPU.

After start, a live counter needs about 2 s before its first reading. The series can therefore be missing from the first scrape, and from a one-shot `all-smi snapshot`; `--samples 4 --interval 1` (JSON or CSV) has it.

### Tenstorrent NPU Metrics

#### Basic NPU Metrics
| Metric                                | Description                | Unit    | Labels                                    |
|---------------------------------------|----------------------------|---------|-------------------------------------------|
| `all_smi_gpu_utilization`             | NPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_used_bytes`       | NPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_total_bytes`      | NPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_temperature_celsius`     | NPU ASIC temperature       | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_power_consumption_watts` | NPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_frequency_mhz`           | NPU AI clock frequency     | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_info`                    | NPU device information     | info    | base labels plus `type` and the static details the reader provides |

#### Tenstorrent-Specific Metrics
| Metric                                          | Description                        | Unit    | Labels                                                    |
|-------------------------------------------------|------------------------------------|---------|-----------------------------------------------------------|
| `all_smi_tenstorrent_board_info`                | Board and architecture information | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `board_type`, `board_id`, `architecture` |
| **Firmware Versions**                           |                                    |         |                                                           |
| `all_smi_tenstorrent_arc_firmware_info`         | ARC firmware version               | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tenstorrent_eth_firmware_info`         | Ethernet firmware version          | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tenstorrent_ddr_firmware_info`         | DDR firmware version               | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tenstorrent_spibootrom_firmware_info`  | SPI Boot ROM firmware version      | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tenstorrent_firmware_date_info`        | Firmware build date                | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `date`               |
| **Temperature Sensors**                         |                                    |         |                                                           |
| `all_smi_tenstorrent_asic_temperature_celsius`  | ASIC temperature                   | celsius | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_vreg_temperature_celsius`  | Voltage regulator temperature      | celsius | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_inlet_temperature_celsius` | Inlet temperature                  | celsius | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| **Clock Frequencies**                           |                                    |         |                                                           |
| `all_smi_tenstorrent_aiclk_mhz`                | AI clock frequency                 | MHz     | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_axiclk_mhz`               | AXI clock frequency                | MHz     | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_arcclk_mhz`               | ARC clock frequency                | MHz     | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| **Power and Electrical**                        |                                    |         |                                                           |
| `all_smi_tenstorrent_voltage_volts`            | Core voltage                       | volts   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_current_amperes`          | Current draw                       | amperes | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_tdp_limit_watts`          | TDP limit                          | watts   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_tdc_limit_amperes`        | TDC limit                          | amperes | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_thermal_limit_celsius`    | Thermal limit                      | celsius | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| **Status and Health**                           |                                    |         |                                                           |
| `all_smi_tenstorrent_heartbeat`                | Device heartbeat counter           | counter | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_arc0_health`              | ARC0 health counter                | counter | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_arc3_health`              | ARC3 health counter                | counter | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_faults`                   | Fault register value               | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_throttler`                | Throttler state register           | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_pcie_status_info`         | PCIe status register               | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `status`             |
| `all_smi_tenstorrent_eth_status_info`          | Ethernet status register           | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `port`, `status`     |
| `all_smi_tenstorrent_ddr_status`               | DDR status register                | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| **Fan Metrics**                                 |                                    |         |                                                           |
| `all_smi_tenstorrent_fan_speed_percent`        | Fan speed percentage               | percent | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_fan_rpm`                  | Fan speed in RPM                   | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| **PCIe Information**                            |                                    |         |                                                           |
| `all_smi_tenstorrent_pcie_generation`          | PCIe generation                    | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_pcie_width`               | PCIe link width                    | gauge   | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tenstorrent_pcie_address_info`        | PCIe address                       | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `address`            |
| `all_smi_tenstorrent_pcie_device_info`         | PCIe device identification         | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `vendor_id`, `device_id` |
| **DRAM Information**                            |                                    |         |                                                           |
| `all_smi_tenstorrent_dram_info`                | DRAM configuration                 | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `speed`              |

Note: Tenstorrent NPUs use the same basic metric names as GPUs for compatibility with existing monitoring infrastructure. Additional Tenstorrent-specific metrics provide detailed hardware monitoring capabilities.

The telemetry gauges above (`all_smi_tenstorrent_voltage_volts`, `all_smi_tenstorrent_current_amperes`, the ASIC, voltage-regulator and inlet temperatures, and the AI, ARC and AXI clocks) now actually appear in the exposition. They had been documented and declared for some time without ever being emitted: the exporter looked up snake_case keys holding bare numbers while the reader wrote Title Case keys holding unit-suffixed strings such as `"800MHz"`, so every lookup missed and the readings reached Prometheus only as churning `all_smi_gpu_info` labels. The reader now writes the keys the exporter reads, at the same precision and without the unit suffix.

The rename is visible outside Prometheus too. Snapshot JSON and CSV expose `detail` verbatim, so a query path such as `detail.AI Clock` becomes `detail.aiclk_mhz`, and the value is now `800` rather than `"800MHz"`. The full mapping is `VDD Voltage` to `voltage`, `Current` to `current`, `ASIC Temperature` to `asic_temperature`, `VR Temperature` to `vreg_temperature`, `Inlet Temperature` to `inlet_temperature`, `AI Clock` to `aiclk_mhz`, `ARC Clock` to `arcclk_mhz`, and `AXI Clock` to `axiclk_mhz`.

The same convention now covers the static details and the health registers. The reader writes its board, firmware and PCIe information under the snake_case keys its exporter reads (`board_type`, `board_id`, `arc_fw_version`, `eth_fw_version`, `fw_date`, `ddr_fw_version`, `spibootrom_fw_version`, `pcie_address`, `pcie_vendor_id`, `pcie_device_id`, `pcie_link_gen`, `pcie_link_width`), which renames the corresponding snapshot JSON and CSV fields the same way; in the `all_smi_gpu_info` label set the names are unchanged except `pcie_generation`, which becomes `pcie_link_gen`, and the `pcie_link_width` value is now a bare lane count (`16`) rather than `x16`. The reader also populates the health and status values luwen already reported (`faults`, `throttler`, `arc0_health`, `arc3_health`, `pcie_status`, `eth_status0`, `eth_status1`, `ddr_status`, `fan_speed`, `fan_rpm`, `heartbeat`, `tdp_limit`, `tdc_limit`, `thermal_limit`, `dram_speed`), so the board, firmware, health, fan, PCIe and DRAM series above all appear; the register keys travel as their own series and never as `all_smi_gpu_info` labels. The limits are decoded, not raw registers: on Wormhole the TDP and TDC limits are the upper 16 bits of the `tdp` and `tdc` registers (the lower halves are the live power and current) and the thermal limit is the lower 16 bits of `thm_limits`, as tt-smi reads them; Blackhole reports the TDP and TDC limits in their own telemetry tags. A limit the firmware does not report is omitted. The ARC firmware version carries all four register bytes (`2.25.0.0`, not `25.0.0`) and is omitted on Blackhole, whose firmware does not fill the register. Total memory and the TDP that `all_smi_gpu_utilization` divides by are per ASIC, because each n300 appears as its local ASIC: 12 GiB and 160 W on n150, 12 GiB and 150 W on n300. `all_smi_tenstorrent_collection_method_info`, `all_smi_tenstorrent_outlet1_temperature_celsius`, `all_smi_tenstorrent_outlet2_temperature_celsius` and `all_smi_tenstorrent_power_raw_watts` are gone: luwen exposes no outlet sensor, the collection method is already an `all_smi_gpu_info` label (`lib_name` = `Luwen`), and the raw power reading already ships as `all_smi_gpu_power_consumption_watts`.

### Rebellions NPU Metrics

#### Basic NPU Metrics
| Metric                                | Description                | Unit    | Labels                                                    |
|---------------------------------------|----------------------------|---------|-----------------------------------------------------------|
| `all_smi_gpu_utilization`             | NPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index`             |
| `all_smi_gpu_memory_used_bytes`       | NPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index`             |
| `all_smi_gpu_memory_total_bytes`      | NPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index`             |
| `all_smi_gpu_temperature_celsius`     | NPU temperature            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index`             |
| `all_smi_gpu_power_consumption_watts` | NPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index`             |
| `all_smi_gpu_info`                    | NPU device information     | gauge   | base labels plus `type` and the static details the reader provides |

#### Rebellions-Specific Metrics
| Metric                                    | Description                          | Unit  | Labels                                                               |
|-------------------------------------------|--------------------------------------|-------|----------------------------------------------------------------------|
| `all_smi_rebellions_device_info`       | Device model, board serial and slot     | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`, `model`, `sid`, `location` |
| `all_smi_rebellions_firmware_info`     | NPU firmware version                    | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`, `firmware`                 |
| `all_smi_rebellions_kmd_info`          | Kernel Mode Driver version              | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`                    |
| `all_smi_rebellions_pstate_info`       | Current performance state (P0-P15)      | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`, `pstate`                   |
| `all_smi_rebellions_status`            | Device operational status               | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`, `status`                   |
| `all_smi_gpu_card_power_watts`         | Power of the card this die sits on, for display only. **Do not sum.** | gauge | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |

Note: Rebellions NPUs come as ATOM, ATOM+ and ATOM Max boards, and as REBEL100
(`RBLN-CR13`) in the REBEL line that succeeds ATOM. On ATOM Max a single
physical card carries four dies, and `rbln-stat` enumerates dies rather than cards --
group by the `sid` label to recover cards. Both ATOM+ (`RBLN-CA22`) and ATOM Max
(`RBLN-CA25`) report a PCIe 32.0 GT/s x16 link, i.e. Gen5 x16.

The `model` label of `all_smi_rebellions_device_info` follows the SKU the card reports:
`RBLN-CA22` is `ATOM-Plus`, `RBLN-CA25` is `ATOM-Max`, any other `RBLN-CA*` is `ATOM`,
`RBLN-CR13` is `REBEL100`, and any other `RBLN-CR*` is `REBEL`.

Power on ATOM Max: `rbln-stat` reports one power figure per card and repeats it on
every die. `all_smi_gpu_power_consumption_watts` is therefore emitted once per card,
on the die with the lowest kernel index (`rblnN`) among the dies sharing a `sid`; the
other three dies of the card have no power series, so
`sum by (instance) (all_smi_gpu_power_consumption_watts)` is the real NPU draw.

The per-card value is also published on every die of a multi-die card as
`all_smi_gpu_card_power_watts`, with the same labels as the power series, so each die's
row can show the draw of the card it sits on. **Do not sum or average it**: all four dies
of a card repeat one board reading, so `sum(all_smi_gpu_card_power_watts)` reports four
times the node's real draw, which is exactly the overcount that the one-series-per-card
rule above exists to prevent. Use it per device, or with `max by (sid)`, and sum
`all_smi_gpu_power_consumption_watts` when you want a total. ATOM+ is one die per card,
so every ATOM+ device reports its own power and publishes no
`all_smi_gpu_card_power_watts` series. REBEL100 is one die per card as well.

### Furiosa NPU Metrics

#### Basic NPU Metrics
| Metric                                | Description                | Unit    | Labels                                    |
|---------------------------------------|----------------------------|---------|-------------------------------------------|
| `all_smi_gpu_utilization`             | NPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_used_bytes`       | NPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_total_bytes`      | NPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_temperature_celsius`     | NPU temperature            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_power_consumption_watts` | NPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_frequency_mhz`           | NPU clock frequency        | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_info`                    | NPU device information     | info    | base labels plus `type` and the static details the reader provides |

#### Furiosa-Specific Metrics
| Metric                                   | Description                                      | Unit    | Labels                                                  |
|------------------------------------------|--------------------------------------------------|---------|---------------------------------------------------------|
| `all_smi_furiosa_firmware_info`          | NPU firmware version                             | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`   |
| `all_smi_furiosa_pe_utilization_percent` | Utilization of one Processing Element (PE), one row per PE in ascending core order | percent | `npu`, `instance`, `npu_uuid`, `npu_index`, `pe` |

Note: Furiosa NPUs use the RNGD architecture with 8 cores per NPU. `all_smi_gpu_utilization` for a Furiosa NPU is the average of its PE readings (each clamped to 0-100, non-finite readings ignored) on both collection paths (the `furiosa-smi` CLI and the `furiosa` feature's furiosa-smi-rs backend). Because PEs are allocated to workloads in groups, a fully busy allocation can read as a low card average; `all_smi_furiosa_pe_utilization_percent` shows each PE. The per-PE readings are never labels on `all_smi_gpu_info`.

### Intel Gaudi NPU Metrics

#### Basic NPU Metrics
| Metric                                | Description                | Unit    | Labels                                    |
|---------------------------------------|----------------------------|---------|-------------------------------------------|
| `all_smi_gpu_utilization`             | NPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_used_bytes`       | NPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_total_bytes`      | NPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_free_bytes`       | NPU memory free            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_temperature_celsius`     | NPU temperature            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_power_consumption_watts` | NPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_frequency_mhz`           | NPU clock frequency        | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_info`                    | NPU device information     | info    | base labels plus `type` and the static details the reader provides |

`all_smi_gpu_memory_free_bytes` is taken from hl-smi's own CSV column rather than derived as `all_smi_gpu_memory_total_bytes` minus `all_smi_gpu_memory_used_bytes`, so it is the tool's reading and not an approximation of one. The old `Free Memory` label on `all_smi_gpu_info` is gone: the reading ships only as this gauge.

#### Intel Gaudi-Specific Metrics
| Metric                                        | Description                              | Unit    | Labels                                                        |
|-----------------------------------------------|------------------------------------------|---------|---------------------------------------------------------------|
| `all_smi_gaudi_device_info`                   | Device model and information             | info    | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_internal_name_info`            | Internal device name (e.g., HL-325L)     | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `internal_name`          |
| `all_smi_gaudi_driver_info`                   | Habana driver version                    | info    | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`                |
| `all_smi_gaudi_aip_utilization_percent`       | AIP (AI Processor) utilization           | percent | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_memory_used_bytes`             | HBM memory used                          | bytes   | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_memory_total_bytes`            | HBM total memory                         | bytes   | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_memory_utilization_percent`    | HBM memory utilization percentage        | percent | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_power_draw_watts`              | Current power consumption                | watts   | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_power_max_watts`               | Maximum power limit                      | watts   | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_power_utilization_percent`     | Power utilization percentage             | percent | `npu`, `instance`, `npu_uuid`, `npu_index`                           |
| `all_smi_gaudi_temperature_celsius`           | AIP temperature                          | celsius | `npu`, `instance`, `npu_uuid`, `npu_index`                           |

Note: Intel Gaudi NPUs (Gaudi 1/2/3) are monitored via the `hl-smi` command-line tool running as a background process. When it stops reporting, the device series disappear after 15 seconds or three collection intervals, whichever is longer. Device names are automatically mapped from internal identifiers (e.g., HL-325L) to human-friendly names (e.g., Intel Gaudi 3 PCIe LP). The tool supports various form factors including PCIe, OAM, UBB, and HLS variants.

### Google TPU Metrics

#### Basic NPU Metrics
| Metric                                | Description                | Unit    | Labels                                    |
|---------------------------------------|----------------------------|---------|-------------------------------------------|
| `all_smi_gpu_utilization`             | TPU utilization percentage | percent | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_used_bytes`       | TPU memory used            | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_memory_total_bytes`      | TPU memory total           | bytes   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_temperature_celsius`     | TPU temperature            | celsius | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_power_consumption_watts` | TPU power consumption      | watts   | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_frequency_mhz`           | TPU clock frequency        | MHz     | `gpu`, `instance`, `gpu_uuid`, `gpu_index` |
| `all_smi_gpu_info`                    | TPU device information     | info    | base labels plus `type` and the static details the reader provides |

#### TPU-Specific Metrics
| Metric                                     | Description                          | Unit  | Labels                                                   |
|--------------------------------------------|--------------------------------------|-------|----------------------------------------------------------|
| `all_smi_tpu_utilization_percent`          | TPU duty cycle utilization           | percent| `npu`, `instance`, `npu_uuid`, `npu_index`                      |
| `all_smi_tpu_memory_used_bytes`            | TPU HBM memory used                  | bytes | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_memory_total_bytes`           | TPU HBM memory total                 | bytes | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_memory_utilization_percent`   | TPU HBM memory utilization percentage| percent| `npu`, `instance`, `npu_uuid`, `npu_index`                      |
| `all_smi_tpu_chip_version_info`            | TPU chip version information         | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tpu_accelerator_type_info`        | TPU accelerator type information     | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `type`               |
| `all_smi_tpu_core_count`                   | Number of TPU cores                  | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_tensorcore_count`             | Number of TensorCores per chip       | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_memory_type_info`             | TPU memory type (HBM2/HBM2e/HBM3e)    | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `type`               |
| `all_smi_tpu_runtime_version_info`         | TPU runtime/library version          | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `version`            |
| `all_smi_tpu_power_max_watts`              | TPU maximum power limit              | watts | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_queue_size`               | Number of pending HLO programs       | gauge | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_exec_mean_microseconds`   | HLO execution timing (mean)          | µs    | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_exec_p50_microseconds`    | HLO execution timing (P50)           | µs    | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_exec_p90_microseconds`    | HLO execution timing (P90)           | µs    | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_exec_p95_microseconds`    | HLO execution timing (P95)           | µs    | `npu`, `instance`, `npu_uuid`, `npu_index`                       |
| `all_smi_tpu_hlo_exec_p999_microseconds`   | HLO execution timing (P99.9)         | µs    | `npu`, `instance`, `npu_uuid`, `npu_index`                       |

Note: Google Cloud TPUs (v2-v7/Ironwood) are monitored through the libtpu gRPC metrics server while a workload runs, and by running the `tpu-info` command-line tool every 30 seconds otherwise. `tpu-info` values older than 90 seconds are dropped. When neither source answers, the utilization series are left out and used memory reads 0, because it has no way to say that a value is missing. Metrics include duty cycle utilization, HBM memory tracking, and chip configuration details.

### AWS Neuron NPU Metrics

Each NeuronCore is one device row, so a Trainium or Inferentia device with several cores publishes the generic `all_smi_gpu_*` series once per core. `all_smi_gpu_utilization` appears only while `neuron-monitor` reports a Neuron runtime attached to the device.

#### AWS Neuron-Specific Metrics
| Metric                               | Description                                    | Unit  | Labels |
|--------------------------------------|------------------------------------------------|-------|--------|
| `all_smi_neuron_device_info`         | PCI address of the parent device               | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `bdf` |
| `all_smi_neuron_serial_info`         | Hardware serial number                         | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `serial_number` |
| `all_smi_neuron_arch_info`           | NeuronCore architecture                        | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `architecture` |
| `all_smi_neuron_instance_info`       | EC2 instance type reported by the driver       | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `instance_type` |
| `all_smi_neuron_driver_info`         | Neuron kernel driver version                   | info  | `npu`, `instance`, `npu_uuid`, `npu_index`, `version` |
| `all_smi_neuron_device_index`        | Driver enumeration index of the device         | gauge | `npu`, `instance`, `npu_uuid`, `npu_index` |
| `all_smi_neuron_core_index`          | Global flat NeuronCore index                   | gauge | `npu`, `instance`, `npu_uuid`, `npu_index` |
| `all_smi_neuron_core_count`          | NeuronCores on the parent device               | gauge | `npu`, `instance`, `npu_uuid`, `npu_index` |
| `all_smi_neuron_device_memory_bytes` | HBM on the parent device; do not sum over its cores | bytes | `npu`, `instance`, `npu_uuid`, `npu_index` |

### CPU Metrics (All Platforms)

| Metric                                | Description                | Unit    | Labels   |
|---------------------------------------|----------------------------|---------|----------|
| `all_smi_cpu_utilization`             | CPU utilization percentage | percent | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_socket_count`            | Number of CPU sockets      | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_core_count`              | Total number of CPU cores  | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_thread_count`            | Total number of CPU threads| count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_frequency_mhz`           | CPU frequency              | MHz     | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_temperature_celsius`     | CPU temperature            | celsius | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_power_consumption_watts` | CPU power consumption      | watts   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_socket_utilization`      | Per-socket CPU utilization | percent | `cpu_model`, `instance`, `hostname`, `cpu_index`, `socket_id` |
| `all_smi_cpu_socket_frequency_mhz`    | Per-socket CPU frequency   | MHz     | `cpu_model`, `instance`, `hostname`, `cpu_index`, `socket_id` |
| `all_smi_cpu_socket_temperature_celsius` | Per-socket CPU temperature (when reported) | celsius | `cpu_model`, `instance`, `hostname`, `cpu_index`, `socket_id` |
| `all_smi_cpu_core_utilization`        | Per-core CPU utilization   | percent | `cpu_model`, `instance`, `hostname`, `core_id`, `core_type`, `cpu_tier` |
| `all_smi_cpu_info`                    | CPU device information     | info    | `cpu_model`, `instance`, `hostname`, `index`, `architecture`, `platform_type` |

### Apple Silicon CPU Specific Metrics

| Metric                                | Description                    | Unit    | Labels |
|---------------------------------------|--------------------------------|---------|--------|
| `all_smi_cpu_s_core_count`            | Number of Super cores          | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_p_core_count`            | Number of performance cores    | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_e_core_count`            | Number of efficiency cores     | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_gpu_core_count`          | Number of integrated GPU cores | count   | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_s_core_utilization`      | S-core utilization percentage  | percent | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_p_core_utilization`      | P-core utilization percentage  | percent | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_e_core_utilization`      | E-core utilization percentage  | percent | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_s_cluster_frequency_mhz` | S-cluster frequency            | MHz     | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_p_cluster_frequency_mhz` | P-cluster frequency            | MHz     | `cpu_model`, `instance`, `hostname`, `index` |
| `all_smi_cpu_e_cluster_frequency_mhz` | E-cluster frequency            | MHz     | `cpu_model`, `instance`, `hostname`, `index` |

On Apple Silicon, `all_smi_cpu_power_consumption_watts` is omitted when no source has a reading; see [Apple Silicon power availability](#apple-silicon-power-availability).

Apple Silicon exposes two `hw.perflevelN` clusters whose tier names differ by chip: M1-M4 report Performance + Efficiency (`8P+4E`), base M5 reports Super + Efficiency (`4S+6E`), and M5 Pro/Max report Super + Performance (`6S+12P`). The `s_core_*` series are published only when the chip has Super cores, a tier the chip lacks reports zero cores and zero utilization, and its cluster frequency is omitted. `all_smi_cpu_core_utilization` labels each core with the tier (`core_type` is `S`, `P`, `E`, or `C`) that the perflevel name assigns, so base M5 E-cores appear as `E`.

### Heterogeneous CPU Tier Metrics

Every heterogeneous CPU exposes one ordered, fastest-first tier list, regardless of how the platform discovered it: Apple Silicon perflevels, Intel hybrid PMUs, arm64 `MIDR_EL1` part numbers, or a firmware capacity split. The tier label is the `cpu_tier` value.

| Label | Meaning |
|-------|---------|
| `S` | Apple Silicon Super core |
| `P` | Fastest tier on every platform (Intel P-core, ARM Cortex-X, highest firmware capacity) |
| `M` | ARM mid cluster (Cortex-A7xx) or the second capacity group |
| `E` | Efficiency / little tier (Cortex-A5xx, Intel E-core) |
| `E4`, `E5`, ... | Additional capacity groups beyond three, numbered from the fixed `E` rank |

| Metric | Description | Unit | Labels |
|--------|-------------|------|--------|
| `all_smi_cpu_tier_core_count` | Number of cores in a tier | count | `cpu_model`, `instance`, `hostname`, `index`, `cpu_tier` |
| `all_smi_cpu_tier_utilization` | Tier utilization percentage | percent | `cpu_model`, `instance`, `hostname`, `index`, `cpu_tier` |
| `all_smi_cpu_tier_frequency_mhz` | Tier frequency (when reported) | MHz | `cpu_model`, `instance`, `hostname`, `index`, `cpu_tier` |
| `all_smi_cpu_tier_l2_cache_mb` | Tier L2 cache size (when reported) | MB | `cpu_model`, `instance`, `hostname`, `index`, `cpu_tier` |

The whole family is absent for a homogeneous CPU or when topology detection could not confirm at least two tiers. Frequency and cache are emitted only where the platform reports a per-tier value: Apple Silicon does, while Linux and Windows report neither, so `all_smi_cpu_tier_frequency_mhz` and `all_smi_cpu_tier_l2_cache_mb` are absent there while core count and utilization are present.

`all_smi_cpu_core_utilization` carries both the existing `core_type` label (`S`, `P`, `E`, or `C`) and a `cpu_tier` label. `cpu_tier` is the exact tier when the core's index resolves, otherwise the `core_type` short label, so every core line keeps the same label set.

Detection runs once per reader construction, never per scrape: Intel hybrid `cpu_core`/`cpu_atom` PMU cpumasks, arm64 `MIDR_EL1` part numbers, and the `cpu_capacity` firmware table on Linux; registry `Identifier` part numbers on Windows ARM; `hw.perflevelN` on Apple Silicon. Unreadable or ambiguous sources leave the affected cores untiered rather than guessing.

A quota-only container (a CPU quota without a cpuset) detects tiers across the whole host but emits only the cores it may use. Its reader recounts every tier from the cores actually present, drops tiers that have no core, remaps `tier_index`, and reports no list when fewer than two tiers remain, so the tier counts and the per-core series describe the same set of cores.

### Memory Metrics (All Platforms)

| Metric                           | Description                   | Unit    | Labels |
|----------------------------------|-------------------------------|---------|--------|
| `all_smi_memory_total_bytes`     | Total system memory           | bytes   | `instance`, `hostname`, `index` |
| `all_smi_memory_used_bytes`      | Used system memory            | bytes   | `instance`, `hostname`, `index` |
| `all_smi_memory_available_bytes` | Available system memory       | bytes   | `instance`, `hostname`, `index` |
| `all_smi_memory_free_bytes`      | Free system memory            | bytes   | `instance`, `hostname`, `index` |
| `all_smi_memory_utilization`     | Memory utilization percentage | percent | `instance`, `hostname`, `index` |
| `all_smi_swap_total_bytes`       | Total swap space              | bytes   | `instance`, `hostname`, `index` |
| `all_smi_swap_used_bytes`        | Used swap space               | bytes   | `instance`, `hostname`, `index` |
| `all_smi_swap_free_bytes`        | Free swap space               | bytes   | `instance`, `hostname`, `index` |

### Linux-Specific Memory Metrics

| Metric                         | Description             | Unit  | Labels |
|--------------------------------|-------------------------|-------|--------|
| `all_smi_memory_buffers_bytes` | Memory used for buffers | bytes | `instance`, `hostname`, `index` |
| `all_smi_memory_cached_bytes`  | Memory used for cache   | bytes | `instance`, `hostname`, `index` |

### Storage Metrics

| Metric                         | Description          | Unit  | Labels        |
|--------------------------------|----------------------|-------|---------------|
| `all_smi_disk_total_bytes`     | Total disk space     | bytes | `instance`, `mount_point`, `index` |
| `all_smi_disk_available_bytes` | Available disk space | bytes | `instance`, `mount_point`, `index` |

Note: Storage metrics exclude Docker bind mounts and are filtered to show only relevant filesystems.

### Chassis/Node-Level Metrics

Chassis metrics provide visibility into system-wide power consumption, thermal conditions, and cooling status at the node level. Availability and meaning depend on the platform reader. Generic Linux readers use DMI, thermal zones, and available aggregate GPU power rather than a BMC integration.

#### Common Chassis Metrics (All Platforms)

| Metric                              | Description                                    | Unit    | Labels                  |
|-------------------------------------|------------------------------------------------|---------|-------------------------|
| `all_smi_chassis_power_watts`       | Platform-reported or estimated chassis power  | watts   | `hostname`, `instance`  |
| `all_smi_chassis_info`              | Chassis identification; the detail labels appear when the platform reports them | info | `hostname`, `instance`, `platform`, `product_name`, `vendor`, `board`, `version`, `bios_version` |

#### Apple Silicon Chassis Metrics

| Metric                                   | Description                               | Unit    | Labels                           |
|------------------------------------------|-------------------------------------------|---------|----------------------------------|
| `all_smi_chassis_thermal_pressure_info`  | Thermal pressure level                    | info    | `hostname`, `instance`, `level`  |
| `all_smi_chassis_cpu_power_watts`        | CPU power consumption                     | watts   | `hostname`, `instance`           |
| `all_smi_chassis_gpu_power_watts`        | GPU power consumption                     | watts   | `hostname`, `instance`           |
| `all_smi_chassis_ane_power_watts`        | ANE (Apple Neural Engine) power           | watts   | `hostname`, `instance`           |

A component without a reading is omitted, and so is `all_smi_chassis_power_watts` when CPU power is unknown; see [Apple Silicon power availability](#apple-silicon-power-availability).

#### Chassis temperatures and fans

| Metric                                      | Description                      | Unit    | Labels                                     |
|---------------------------------------------|----------------------------------|---------|-------------------------------------------|
| `all_smi_chassis_inlet_temperature_celsius` | Minimum readable thermal-zone temperature on generic Linux hosts | celsius | `hostname`, `instance`                    |
| `all_smi_chassis_outlet_temperature_celsius`| Maximum readable thermal-zone temperature on generic Linux hosts | celsius | `hostname`, `instance`                    |
| `all_smi_chassis_fan_speed_rpm`             | Fan speed                        | RPM     | `hostname`, `instance`, `fan_id`, `fan_name` |

Note: Chassis metrics provide a unified view of node-level power consumption and thermal conditions, useful for cluster-wide capacity planning and power monitoring.

### Runtime Environment Metrics

| Metric                              | Description                                      | Unit  | Labels                                           |
|-------------------------------------|--------------------------------------------------|-------|--------------------------------------------------|
| `all_smi_runtime_environment`       | Current runtime environment (container or VM)    | gauge | `hostname`, `environment`                        |
| `all_smi_container_runtime_info`    | Container runtime environment information        | gauge | `hostname`, `runtime`, `container_id`            |
| `all_smi_kubernetes_pod_info`       | Kubernetes pod information (K8s only)            | gauge | `hostname`, `pod_name`, `namespace`              |
| `all_smi_virtualization_info`       | Virtualization environment information           | gauge | `hostname`, `vm_type`, `hypervisor`             |

Runtime environment metrics are detected at startup and provide information about the execution context:
- Container environments: Docker, Kubernetes, Podman, containerd, LXC, CRI-O, Backend.AI
- Virtualization platforms: VMware, VirtualBox, KVM, QEMU, Hyper-V, Xen, AWS EC2, Google Cloud, Azure, DigitalOcean, Parallels

### Process Metrics (When --processes Flag is Used)

| Metric                               | Description                                     | Unit    | Labels |
|--------------------------------------|-------------------------------------------------|---------|--------|
| `all_smi_process_memory_used_bytes`  | GPU memory used by the process                  | bytes   | `pid`, `name`, `user`, `device_id`, `gpu_index`, `device_uuid`, `command` |
| `all_smi_process_cpu_percent`        | CPU utilization of the process                  | percent | `pid`, `name`, `user`, `device_id`, `gpu_index`, `device_uuid`, `command` |
| `all_smi_process_start_time_seconds` | Seconds derived from the process `TIME+` value  | seconds | `pid`, `name`, `user`, `device_id`, `gpu_index`, `device_uuid`, `command` |

By default only processes that use an accelerator are exported. `--process-scope all` (`[api] process_scope`, `ALL_SMI_API_PROCESS_SCOPE`) exports every process on the host on NVIDIA, Jetson, and Tenstorrent hosts and on Windows hosts with AMD or Intel GPUs; releases up to v0.31.3 always did so there. all-smi cannot attribute processes to Tenstorrent devices, so a Tenstorrent host exports no process series with `gpu`; use `all` to see any. Processes without an accelerator have an empty `device_uuid` and 0 memory. On Linux a new one can appear up to four collections, or about 15 seconds, later than a process on a GPU. `--process-command` (`[api] process_command`, `ALL_SMI_API_PROCESS_COMMAND`) limits the `command` label to `argv0` or empties it with `omit`; the label itself is always present.

`device_id` and `gpu_index` carry the same value. Long `command`, `name`, and `user` values are truncated, but a command line can still contain secrets, so enable `--processes` only where every scraper may see them.

## Platform Support Matrix

| Platform              | Device metrics | CPU and memory | Per-process device memory |
|-----------------------|----------------|----------------|---------------------------|
| Linux + NVIDIA        | Full           | Full           | Yes                       |
| Linux + AMD           | Full, with the companion library (glibc only) | Full | Yes       |
| Linux + Intel GPU     | Varies by driver and Level Zero runtime | Full | Yes             |
| NVIDIA Jetson         | Full + DLA     | Full           | Yes                       |
| Linux + Intel Gaudi   | Full           | Full           | No                        |
| Linux + Google TPU    | Full           | Full           | No                        |
| Linux + Tenstorrent   | Full, plus board telemetry | Full | No                      |
| Linux + Rebellions    | Full           | Full           | Yes                       |
| Linux + Furiosa       | Full           | Full           | Yes                       |
| Linux + AWS Neuron    | Memory and topology; utilization only while a Neuron runtime is attached; no temperature or power | Full | Yes |
| macOS + Apple Silicon | Full; power depends on the chip and on what macOS publishes | Full, with per-tier CPU metrics | No |
| macOS (Intel)         | None           | Full           | No                        |
| Windows + NVIDIA, AMD, or Intel GPU | Varies by driver | Sensors depend on drivers and permissions | Yes |

This table describes what each reader can collect, not what every device reports. See [hardware requirements](docs/installation.md#platform-specific-requirements) for drivers and permissions.

## Example Prometheus Queries

### Basic Monitoring
```promql
# Average GPU utilization across all GPUs
avg(all_smi_gpu_utilization)

# Memory usage percentage per GPU
(all_smi_gpu_memory_used_bytes / all_smi_gpu_memory_total_bytes) * 100

# GPUs running above 80°C
all_smi_gpu_temperature_celsius > 80
```

### Power Monitoring
```promql
# Total power consumption across all GPUs
sum(all_smi_gpu_power_consumption_watts)

# Power efficiency (utilization per watt)
all_smi_gpu_utilization / all_smi_gpu_power_consumption_watts
```

### NVIDIA Thermal Thresholds and P-State
```promql
# GPUs within 5°C of the slowdown threshold (approaching throttle)
all_smi_gpu_temperature_threshold_slowdown_celsius - all_smi_gpu_temperature_celsius < 5

# GPUs within 2°C of the shutdown threshold (critical)
all_smi_gpu_temperature_threshold_shutdown_celsius - all_smi_gpu_temperature_celsius < 2

# Thermal headroom to slowdown per GPU
all_smi_gpu_temperature_threshold_slowdown_celsius - all_smi_gpu_temperature_celsius

# GPUs currently in a degraded performance state (not P0)
all_smi_gpu_performance_state > 0
```

### NVIDIA vGPU Specific
```promql
# All vGPU-enabled physical GPUs by SR-IOV host mode
all_smi_vgpu_host_mode{host_mode="Sriov"}

# vGPU instances with high utilization (> 80%)
all_smi_vgpu_utilization > 80

# vGPU framebuffer occupancy per instance
all_smi_vgpu_memory_used_bytes / all_smi_vgpu_memory_total_bytes * 100

# Count active vGPU instances per physical GPU
count by (gpu_uuid) (all_smi_vgpu_active == 1)

# GPUs using Adaptive Round Robin scheduler
all_smi_vgpu_scheduler_state == 2

# vGPU memory bandwidth saturation
all_smi_vgpu_memory_utilization > 90
```

### NVIDIA MIG Specific
```promql
# GPUs with MIG mode enabled
all_smi_gpu_mig_mode == 1

# MIG instances with high GPU SM utilization (> 80%)
all_smi_mig_instance_utilization_gpu > 80

# MIG framebuffer occupancy per instance
all_smi_mig_instance_memory_used_bytes / all_smi_mig_instance_memory_total_bytes * 100

# Count active MIG instances per parent GPU
count by (gpu_uuid) (all_smi_mig_instance_memory_total_bytes)

# MIG instances by profile type
count by (mig_profile) (all_smi_mig_instance_memory_total_bytes)

# Total memory carved out for MIG across the cluster
sum(all_smi_mig_instance_memory_total_bytes)
```

### AMD GPU Specific
```promql
# AMD GPUs with high fan speed (potential cooling issues)
all_smi_gpu_fan_speed_rpm > 3000

# VRAM utilization percentage
(all_smi_gpu_memory_used_bytes / all_smi_gpu_memory_total_bytes) * 100

# AMD GPU thermal efficiency (utilization per degree)
all_smi_gpu_utilization / all_smi_gpu_temperature_celsius
```

### Apple Silicon Specific
```promql
# Tier utilization comparison (a tier the chip lacks reports 0)
all_smi_cpu_s_core_utilization - all_smi_cpu_p_core_utilization
all_smi_cpu_p_core_utilization - all_smi_cpu_e_core_utilization

# ANE power consumption in watts
all_smi_ane_power_watts
```

### Tenstorrent NPU Specific
```promql
# NPUs with high temperature on any sensor
max by (instance) ({
  __name__=~"all_smi_tenstorrent_.*_temperature_celsius",
  instance=~"tt.*"
}) > 80

# Power efficiency by board type
all_smi_gpu_utilization / on(instance) group_left(board_type) 
  (all_smi_tenstorrent_board_info * 0 + all_smi_gpu_power_consumption_watts)

# Throttling detection
all_smi_tenstorrent_throttler > 0

# Health monitoring - ARC processors not incrementing
rate(all_smi_tenstorrent_arc0_health[5m]) == 0
```

### Rebellions NPU Specific
```promql
# NPUs in lower performance states (P6-P15)
all_smi_rebellions_pstate_info{pstate=~"P([6-9]|1[0-5])"} == 1

# Devices with non-operational status
all_smi_rebellions_status{status!="normal"} == 1

# Device memory saturation
(all_smi_gpu_memory_used_bytes / all_smi_gpu_memory_total_bytes) > 0.9
```

### Furiosa NPU Specific
```promql
# Busiest PE of each NPU (the card utilization is the PE average)
max by (instance, npu_index) (all_smi_furiosa_pe_utilization_percent)

# PEs saturated while the card average stays low
all_smi_furiosa_pe_utilization_percent > 95

# Firmware version per NPU
all_smi_furiosa_firmware_info
```

### Intel Gaudi NPU Specific
```promql
# NPUs with high AIP utilization
all_smi_gaudi_aip_utilization_percent > 80

# HBM memory utilization across cluster
avg by (instance) (all_smi_gaudi_memory_utilization_percent)

# NPUs approaching power limit
all_smi_gaudi_power_draw_watts / all_smi_gaudi_power_max_watts > 0.9

# Power efficiency (AIP utilization per watt)
all_smi_gaudi_aip_utilization_percent / all_smi_gaudi_power_draw_watts

# NPUs running hot (temperature > 70°C)
all_smi_gaudi_temperature_celsius > 70

# Total HBM memory usage across all Gaudi NPUs
sum(all_smi_gaudi_memory_used_bytes)

# Gaudi NPUs by device variant
count by (internal_name) (all_smi_gaudi_internal_name_info)

# Driver version consistency check
count by (version) (all_smi_gaudi_driver_info) > 1
```

### Google TPU Specific
```promql
# TPU utilization across all chips
avg(all_smi_tpu_utilization_percent)

# HBM memory utilization percentage
all_smi_tpu_memory_utilization_percent

# Count TPUs by accelerator type
count by (type) (all_smi_tpu_accelerator_type_info)

# Monitor HLO queue size
all_smi_tpu_hlo_queue_size > 5

# Alert on high HLO execution latency
all_smi_tpu_hlo_exec_p90_microseconds > 1000000
```

### Process Monitoring
```promql
# Top 5 GPU memory consumers
topk(5, all_smi_process_memory_used_bytes)

# Processes using more than 1GB GPU memory
all_smi_process_memory_used_bytes > 1073741824
```

### Chassis/Node-Level Monitoring
```promql
# Total power consumption across all nodes
sum(all_smi_chassis_power_watts)

# Nodes with high power consumption (> 3000W)
all_smi_chassis_power_watts > 3000

# Power breakdown by component (Apple Silicon)
sum by (hostname) (all_smi_chassis_cpu_power_watts)
sum by (hostname) (all_smi_chassis_gpu_power_watts)
sum by (hostname) (all_smi_chassis_ane_power_watts)

# Nodes with non-nominal thermal pressure
all_smi_chassis_thermal_pressure_info{level!="Nominal"}

# Average chassis power per node
avg(all_smi_chassis_power_watts)

# Nodes with high inlet temperature
all_smi_chassis_inlet_temperature_celsius > 35

# Delta between inlet and outlet temperature (thermal dissipation)
all_smi_chassis_outlet_temperature_celsius - all_smi_chassis_inlet_temperature_celsius

# Fan speed monitoring
avg by (hostname) (all_smi_chassis_fan_speed_rpm)
```

### Runtime Environment Monitoring
```promql
# All containers running in Kubernetes
all_smi_container_runtime_info{runtime="Kubernetes"}

# All instances running in AWS EC2
all_smi_virtualization_info{vm_type="AWS EC2"}

# Containers running in Backend.AI
all_smi_runtime_environment{environment="Backend.AI"}

# Group metrics by runtime environment
sum by (environment) (all_smi_gpu_utilization) * on(hostname) group_left(environment) all_smi_runtime_environment
```

## Integration Examples

### Grafana Dashboard
Create a comprehensive monitoring dashboard with:
- GPU utilization heatmap
- Memory usage time series
- Power consumption stacked graph
- Temperature alerts
- Process resource usage table

### AlertManager Rules
```yaml
groups:
  - name: gpu_alerts
    rules:
      - alert: HighGPUTemperature
        expr: all_smi_gpu_temperature_celsius > 85
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "GPU {{ $labels.gpu }} is running hot"
          
      - alert: GPUMemoryExhausted
        expr: (all_smi_gpu_memory_used_bytes / all_smi_gpu_memory_total_bytes) > 0.95
        for: 5m
        labels:
          severity: critical
          
      - alert: TenstorrentNPUFault
        expr: all_smi_tenstorrent_faults > 0
        for: 1m
        labels:
          severity: critical
        annotations:
          summary: "Tenstorrent NPU {{ $labels.instance }} has fault condition"
          
      - alert: TenstorrentNPUThrottling
        expr: all_smi_tenstorrent_throttler > 0
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "Tenstorrent NPU {{ $labels.instance }} is throttling"
          
      - alert: RebellionsNPULowPerformance
        expr: all_smi_rebellions_pstate_info{pstate=~"P([6-9]|1[0-5])"} == 1
        for: 10m
        labels:
          severity: warning
        annotations:
          summary: "Rebellions NPU {{ $labels.instance }} stuck in low performance state {{ $labels.pstate }}"
          
      - alert: FuriosaNPUPeSaturated
        expr: all_smi_furiosa_pe_utilization_percent > 98
        for: 10m
        labels:
          severity: warning
        annotations:
          summary: "Furiosa NPU {{ $labels.instance }} PE {{ $labels.pe }} saturated"

      - alert: GaudiNPUHighTemperature
        expr: all_smi_gaudi_temperature_celsius > 80
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "Intel Gaudi NPU {{ $labels.instance }} is running hot at {{ $value }}°C"

      - alert: GaudiNPUPowerLimitApproaching
        expr: all_smi_gaudi_power_draw_watts / all_smi_gaudi_power_max_watts > 0.95
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "Intel Gaudi NPU {{ $labels.instance }} approaching power limit"

      - alert: GaudiNPUHBMMemoryExhausted
        expr: all_smi_gaudi_memory_utilization_percent > 95
        for: 5m
        labels:
          severity: critical
        annotations:
          summary: "Intel Gaudi NPU {{ $labels.instance }} HBM memory nearly exhausted"

      - alert: ChassisHighPowerConsumption
        expr: all_smi_chassis_power_watts > 3500
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "Chassis {{ $labels.hostname }} power consumption is high at {{ $value }}W"

      - alert: ChassisThermalPressureElevated
        expr: all_smi_chassis_thermal_pressure_info{level!="Nominal"} == 1
        for: 2m
        labels:
          severity: warning
        annotations:
          summary: "Chassis {{ $labels.hostname }} thermal pressure elevated to {{ $labels.level }}"

      - alert: ChassisHighInletTemperature
        expr: all_smi_chassis_inlet_temperature_celsius > 40
        for: 5m
        labels:
          severity: warning
        annotations:
          summary: "Chassis {{ $labels.hostname }} inlet temperature is high at {{ $value }}°C"
```

## Update Intervals

The metrics update interval can be configured:
- Default: 3 seconds
- Minimum recommended: 1 second
- Maximum recommended: 60 seconds

Higher update rates provide more real-time data but increase system load. For production monitoring, 5-10 seconds is typically sufficient.

## Notes

1. All metrics follow Prometheus naming conventions
2. Labels are used to differentiate between multiple devices
3. Info metrics (ending in `_info`) provide static metadata
4. Some metrics may not be available on all platforms
5. Process metrics require the `--processes` flag and may impact performance
6. Tenstorrent NPU metrics include comprehensive hardware monitoring data:
   - Multiple temperature sensors (ASIC, voltage regulator, inlet)
   - Detailed firmware versions and health counters
   - Power limits (TDP/TDC) and throttling information
   - PCIe and DDR status registers for diagnostics
7. Tenstorrent utilization is calculated based on power consumption as a proxy metric
8. Rebellions NPU metrics include:
   - Performance state monitoring (P0-P15) for power management
   - Device status and KMD version tracking
   - Support for ATOM, ATOM+, ATOM Max, and REBEL100
   - Board serial and die-position labels for grouping ATOM Max dies by physical card
   - ATOM Max card power counted once per card (one power series per `sid`), with the
     card value on every die as `all_smi_gpu_card_power_watts`, which is for display
     only and must not be summed
9. Furiosa NPU metrics include:
   - Per-PE utilization, with the card utilization as their average
   - Firmware version, and the power governor mode as an `all_smi_gpu_info` label
   - RNGD architecture with 8 cores per NPU
10. Intel Gaudi NPU metrics include:
    - AIP (AI Processor) utilization monitoring
    - HBM memory usage and utilization tracking (up to 128GB per device)
    - Power consumption with configurable power limits (up to 850W)
    - Temperature monitoring
    - Automatic device name mapping (HL-325L → Intel Gaudi 3 PCIe LP)
    - Support for Gaudi 1/2/3 across PCIe, OAM, UBB, and HLS form factors
    - Background process monitoring via hl-smi, reporting only its latest output
11. Chassis/Node-level metrics include:
    - Total chassis power consumption aggregating CPU, GPU, and ANE power
    - Thermal pressure monitoring (Apple Silicon)
    - Individual power component breakdown (CPU, GPU, ANE)
    - Thermal-zone temperature estimates on generic Linux hosts; these are not dedicated BMC inlet/outlet probes
    - Fan speed monitoring with per-fan granularity
12. NVIDIA vGPU metrics include:
    - Host-level SR-IOV mode and scheduler configuration per physical GPU
    - Per-vGPU instance utilization, framebuffer memory, and liveness
    - VM identifier label (`vgpu_vm_id`) for correlating instances with virtual machines
    - Completely silent on non-vGPU hosts — no empty metric families are emitted
    - Requires NVIDIA vGPU-capable hardware and the GRID/vGPU driver stack
    - Set `ALL_SMI_MOCK_VGPU=1` (with `--features mock` build) to simulate vGPU data for development
13. NVIDIA MIG metrics include:
    - Per-GPU MIG mode status (`all_smi_gpu_mig_mode`); emitted for every MIG-capable GPU regardless of whether instances are active
    - Per-instance SM utilization, memory bandwidth utilization, and framebuffer used/total bytes
    - MIG profile name (`mig_profile`, e.g. `1g.5gb`, `3g.20gb`) and NVML instance IDs for correlating with `nvidia-smi mig`
    - TUI renders MIG instances as nested rows under each parent GPU, matched by UUID with hostname+GPU-name fallback
    - Completely silent on non-MIG hosts — no empty metric families are emitted
    - Set `ALL_SMI_MOCK_MIG=1` (with `--features mock` build) to simulate MIG data for development
14. NVIDIA extended hardware detail metrics include:
    - NUMA topology (`all_smi_gpu_numa_node_id`), GSP firmware mode/version, NvLink remote endpoint classification, and GPM SM occupancy / memory bandwidth utilization
    - Thermal thresholds (`all_smi_gpu_temperature_threshold_{slowdown,shutdown,max_operating,acoustic}_celsius`) and the canonical `all_smi_gpu_performance_state` gauge
    - Emitted only when the driver exposes the underlying NVML APIs; older drivers silently omit these metrics
    - Set `ALL_SMI_MOCK_HARDWARE_DETAILS=1` (with `--features mock` build) to have the mock emit the full extended hardware-detail set; when unset, the mock simulates an older driver
15. `all_smi_gpu_info` carries device identity only. A changing reading does not belong on it, because a moving label starts a new Prometheus series on every scrape; each such reading has a dedicated series instead. The readings that used to ride on the label set, and where to read each of them now, are covered under "`all_smi_gpu_info` carries device identity only" above.
