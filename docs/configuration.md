# Configuration reference

[Home](../README.md) · [Documentation](../README.md#documentation)

`all-smi` reads optional settings from a TOML config file. Every field has a compiled default, so a fresh install requires no file; operators only create one when they want persistent overrides (hostfile path, update interval, alert thresholds, `$/kWh`, etc.).

### File locations

| Platform | Canonical path | Also searched |
|----------|----------------|---------------|
| Linux    | `$XDG_CONFIG_HOME/all-smi/config.toml` (fallback `~/.config/all-smi/config.toml`) | `/etc/all-smi/config.toml` |
| macOS    | `~/Library/Application Support/all-smi/config.toml` | `~/.config/all-smi/config.toml`, then `/Library/Application Support/all-smi/config.toml` |
| Windows  | `%APPDATA%\all-smi\config.toml` | `%PROGRAMDATA%\all-smi\config.toml` |

Candidates are probed in order and the first existing file wins, so a per-user file always beats the machine-wide one. The machine-wide paths exist for daemons. On Linux a service running as a dedicated account has no home directory, so no per-user candidate ever resolves for it; on macOS a launchd LaunchDaemon runs outside any login session, so `~/Library/Application Support` resolves to root's home rather than the administrator's, and launchd has no environment-file mechanism to work around it; on Windows a service running as LocalSystem resolves `%APPDATA%` into `C:\Windows\System32\config\systemprofile\AppData\Roaming`, which no operator will ever edit (see [Running as a service](services.md)). `all-smi config init` only ever writes the per-user path; creating `/etc/all-smi/config.toml`, `/Library/Application Support/all-smi/config.toml`, or `%PROGRAMDATA%\all-smi\config.toml` is an administrator's decision.

Pass `--config <PATH>` to any subcommand to override the discovery and force a specific file. A missing or malformed `--config` target is a hard error (exit 2); implicit discovery silently falls back to defaults when no candidate file exists. To print the active path for the current user without writing any file, run `all-smi config path` (also surfaced in `all-smi --help` under the "Configuration file" section).

On Linux and macOS, root skips a discovered config file that another user could have written. The file and every directory above it must belong to root, must not be writable by other users, and must not be writable by a group other than gid 0. A skipped file is reported once with `config: ignoring <path>: <reason>`, and the search goes on with the next candidate. This applies when `sudo` keeps your `HOME` or `XDG_CONFIG_HOME`, as it does on macOS by default and with `sudo -E`: `sudo all-smi` then no longer applies your own config. It also applies in a container that runs as root with a config file mounted from another uid. The simplest remedy is `sudo -H all-smi`, which uses root's own home. To use the skipped file, pass it with `--config <PATH>`, which is never filtered; for settings that should apply to everyone, create the machine-wide file as root. For the same reason, `sudo all-smi config init` with a preserved `HOME` exits 1 instead of creating a file in your home. Runs as a normal user are not affected.

On Windows, an elevated process skips the machine-wide `%PROGRAMDATA%\all-smi\config.toml` in the same way when an account other than SYSTEM, Administrators, or TrustedInstaller owns or can change the file or its directory. This is the check that the [Windows service](services.md) makes. The directory has suitable permissions after `all-smi service install`; one created by hand usually inherits write access for all users from `%PROGRAMDATA%`. The per-user file is not checked.

### Precedence

Highest to lowest: **CLI flag > environment variable > config file > compiled default.** For example, `--port 9091` beats `ALL_SMI_API_PORT=9200` beats `[api] port = 9300` in `config.toml` beats the compiled default of `9090`. Env-var names follow the canonical pattern `ALL_SMI_<SECTION>_<KEY>` in upper-snake; legacy aliases from earlier releases (`ALL_SMI_ALERT_TEMP`, `ALL_SMI_ENERGY_PRICE`, etc.) keep working.

The snapshot format and some SSH flags have current precedence exceptions; see [Limitations](#limitations).

### Helpers

- `all-smi config init [--force]` writes a commented example config to the platform-canonical path. Refuses to overwrite without `--force`. The file is created with `O_NOFOLLOW` and mode `0o600` on Unix.
- `all-smi config print [--format toml|json] [--show-secrets]` prints the fully merged effective configuration. `webhook_url` is redacted unless `--show-secrets` is passed.
- `all-smi config validate [<path>] [--strict]` parses a config file, by default the one that all-smi would load, and reports any errors (with line/column on parse failures). Exit 0 valid, 2 invalid. `--strict` rejects unknown keys.
- `all-smi config path [--json]` prints the active config-file path with an `(active)` / `(not found)` marker, plus the candidate search order. A file that root or an elevated Windows process skips is marked `(ignored: <reason>)`, and the JSON form lists it under `ignored`. Read-only — no file is created. The same active path is shown in `all-smi --help` under the "Configuration file" block.

### Reload

Config reload is not supported — restart the process to pick up changes. This keeps the Prometheus counter and WAL state semantics simple.

### Schema

The canonical schema carries `schema_version = 1` at the top level and nine sections. Unknown keys are tolerated by default (forward compat) and reported by `config print`; `config validate --strict` rejects them. Future schema versions produce a hard error instead of silently loading.

**`[general]`** — cross-mode defaults

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `default_mode` | string | `"local"` | `ALL_SMI_GENERAL_DEFAULT_MODE` | Which subcommand runs when none is specified: `"local"`, `"view"`, or `"api"`. |
| `theme` | string | `"auto"` | `ALL_SMI_GENERAL_THEME` | Reserved setting (currently not applied to the TUI): `"auto"`, `"light"`, `"dark"`, `"high-contrast"`, `"mono"`. |
| `locale` | string | `"en"` | `ALL_SMI_GENERAL_LOCALE` | Display locale setting. It is accepted but currently has no effect; output remains in English. |

**`[local]`** — options for `all-smi local`

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `interval_secs` | integer | adaptive | `ALL_SMI_LOCAL_INTERVAL_SECS` | Collection interval in seconds, 1 to 3600. Omit for adaptive pacing. |

**`[view]`** — options for `all-smi view`

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `hostfile` | string | — | `ALL_SMI_VIEW_HOSTFILE` | Path to a CSV/newline file listing remote `http://host:port` endpoints. |
| `hosts` | array of strings | `[]` | `ALL_SMI_VIEW_HOSTS` (comma-separated) | Inline list of up to 1000 remote endpoints (alternative to `hostfile`). |
| `interval_secs` | integer | adaptive | `ALL_SMI_VIEW_INTERVAL_SECS` | Scrape interval in seconds, 1 to 3600. Omit for adaptive (based on host count). |

**`[api]`** — options for `all-smi api`

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `bind` | string | `"0.0.0.0"` | `ALL_SMI_API_BIND` | IPv4 or IPv6 address to listen on, for example `127.0.0.1` or `::1` for this host only. An invalid address stops all-smi with an error. |
| `port` | integer | `9090` | `ALL_SMI_API_PORT` | TCP port for the Prometheus metrics endpoint. `0` disables TCP. |
| `socket` | bool or string | `false` | `ALL_SMI_API_SOCKET` | Unix socket: `false` = disabled, `true` = [default path](../API.md#unix-domain-socket-support-unix-only), or an explicit path string. |
| `processes` | bool | `false` | `ALL_SMI_API_PROCESSES` | Export the process list in `/metrics`, `/snapshot`, and `/events`. |
| `process_scope` | string | `gpu` | `ALL_SMI_API_PROCESS_SCOPE` | Which processes to export when `processes` is on: `gpu` (processes that use an accelerator) or `all` (every process on the host, on readers that list them). See the [compatibility note](#process-export-compatibility). |
| `process_command` | string | `full` | `ALL_SMI_API_PROCESS_COMMAND` | How much of each command line to export: `full`, `argv0` (the text up to the first whitespace), or `omit` (an empty string). |
| `interval_secs` | integer | `3` | `ALL_SMI_API_INTERVAL_SECS` | Collection interval in seconds, 1 to 3600. |
| `auth_token_file` | string | not set | `ALL_SMI_API_AUTH_TOKEN_FILE` | File with the [bearer token](../API.md#bearer-token) that TCP clients must send. On Unix it needs mode `0600` or stricter and must belong to root or the account that all-smi runs as. A leading `~` is expanded. |

These settings have an environment variable only:

| Env var | Default | Description |
|---------|---------|-------------|
| `ALL_SMI_API_AUTH_TOKEN` | not set | The bearer token itself. `auth_token_file` wins over it. |
| `ALL_SMI_API_ALLOWED_HOSTS` | every host | Comma-separated `host` or `host:port` values accepted in the `Host` header. See [Host allowlist](../API.md#host-allowlist). |
| `ALL_SMI_API_MAX_CONNECTIONS` | `512` | Limit on open connections. `0` removes it. See [Connection limits](../API.md#connection-limits). |
| `ALL_SMI_API_MAX_SSE_SUBSCRIBERS` | `256` | Limit on concurrent `/events` streams. `0` removes it. |

In all three sections, an `interval_secs` outside 1 to 3600 is moved to the nearest limit with a warning. On the command line it is an error.

`ALL_SMI_API_SECTION_TIMEOUT_SECS` (1 to 3600, environment only) sets how long one section of a collection cycle, such as the GPUs, may take before the API server continues without it. The default is 10 times the interval, at least 30 and at most 300 seconds. See [stalled collection](../API.md#stalled-collection).

`auth_token` and `allowed_hosts` are not settings, and all-smi stops with an error when one of them is in the `[api]` section. If the config file exists but cannot be read, `all-smi api` [does not start](../API.md#unreadable-config-file) unless access is restricted in another way.

An unknown `process_scope` or `process_command` value stops all-smi with an error, in the file and in the environment, instead of falling back to a default that may export more.

<a id="process-export-compatibility"></a>**Compatibility note.** Releases up to v0.31.3 had no scope setting: with `processes` on, all-smi exported every process on the host on NVIDIA, Jetson, and Tenstorrent hosts and on Windows hosts with AMD or Intel GPUs. The default is now `gpu` on every platform. If a dashboard reads series of processes that do not use an accelerator, set `process_scope = "all"`. all-smi cannot attribute processes to Tenstorrent devices, so on a Tenstorrent host `gpu` exports no processes and `all` is needed to see any. The Users tab in remote view gains only counts from processes without an accelerator.

**`[alerts]`** — threshold alerting

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `enabled` | bool | — | — | Accepted but ignored; currently does not disable alerts. |
| `temp_warn_c` | integer | `80` | `ALL_SMI_ALERTS_TEMP_WARN_C` | GPU temperature warning threshold in °C. |
| `temp_crit_c` | integer | `90` | `ALL_SMI_ALERTS_TEMP_CRIT_C` | GPU temperature critical threshold in °C. |
| `util_idle_pct` | integer | `5` | `ALL_SMI_ALERTS_UTIL_IDLE_PCT` | Utilisation % below which a GPU is considered idle. |
| `util_idle_warn_mins` | integer | `15` | `ALL_SMI_ALERTS_UTIL_IDLE_WARN_MINS` | Minutes idle before an alert fires. |
| `hysteresis_c` | integer | `2` | `ALL_SMI_ALERTS_HYSTERESIS_C` | °C gap below a threshold before an alert clears. |
| `bell_on_critical` | bool | `false` | `ALL_SMI_ALERTS_BELL_ON_CRITICAL` | Ring the terminal bell when a critical alert triggers. |
| `webhook_url` | string | `""` | `ALL_SMI_ALERTS_WEBHOOK_URL` | HTTP(S) URL to POST JSON alert payloads to. Redacted in `config print` unless `--show-secrets`. |
| `power_crit_w` | integer | `0` | `ALL_SMI_ALERTS_POWER_CRIT_W` | GPU power draw critical threshold in watts (`0` = disabled). |

**`[energy]`** — energy accounting and cost estimation

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `price_per_kwh` | float | `0.12` | `ALL_SMI_ENERGY_PRICE_PER_KWH` | Electricity price in $/kWh for cost estimation. |
| `currency` | string | `"USD"` | `ALL_SMI_ENERGY_CURRENCY` | Currency symbol shown in the TUI. |
| `show_cost` | bool | `true` | `ALL_SMI_ENERGY_SHOW_COST` | Toggle cost column in the TUI. |
| `wal_path` | string | platform cache dir + `all-smi/energy-wal.bin` ([cache paths](#cache-paths)) | `ALL_SMI_ENERGY_WAL_PATH` | Path to the energy write-ahead log for persistent kWh accumulation. Operator overrides support `~` expansion; when unset, the platform cache directory is used. Its directory must not be a symlink, and has more requirements [for root](#cache-paths). |
| `gap_interpolate_seconds` | integer | `10` | `ALL_SMI_ENERGY_GAP_INTERPOLATE_SECONDS` | Max gap (1–3600 s) between two power samples to interpolate across; a longer one is charged at the last reading. CPU and chassis time that was polled without a power reading for longer than this is not counted. |
| `wal_enabled` | bool | `true` | `ALL_SMI_ENERGY_WAL_ENABLED` | Enable the WAL. Disable in read-only container environments. |

**`[display]`** — reserved TUI settings

These settings are loaded and stored but the current renderers do not read them; changing them does not alter the display.

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `color_scheme` | string | `"default"` | `ALL_SMI_DISPLAY_COLOR_SCHEME` | Colour palette: `"default"`, `"colorblind"`, `"mono"`. |
| `gauge_style` | string | `"blocks"` | `ALL_SMI_DISPLAY_GAUGE_STYLE` | Bar-chart fill style: `"blocks"` or `"braille"`. |
| `show_led_grid` | bool | `true` | `ALL_SMI_DISPLAY_SHOW_LED_GRID` | Reserved LED-grid toggle. |

**`[record]`** — defaults for `all-smi record`

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `output_dir` | string | platform cache dir + `all-smi/records` ([cache paths](#cache-paths)) | `ALL_SMI_RECORD_OUTPUT_DIR` | Directory where recording segments are written. Operator overrides support `~` expansion; when unset, the platform cache directory is used. |
| `compress` | string | `"zstd"` | `ALL_SMI_RECORD_COMPRESS` | Compression codec: `"zstd"`, `"gzip"`, or `"none"`. |

**`[snapshot]`** — defaults for `all-smi snapshot`

| Key | Type | Default | Env var | Description |
|-----|------|---------|---------|-------------|
| `default_format` | string | `"json"` | `ALL_SMI_SNAPSHOT_DEFAULT_FORMAT` | Output format: `"json"`, `"csv"`, or `"prometheus"`. |
| `default_pretty` | bool | `true` | `ALL_SMI_SNAPSHOT_DEFAULT_PRETTY` | Pretty-print JSON output. |

### Legacy environment variable aliases

Older releases introduced environment variables with different naming. All aliases remain supported; when both the legacy and canonical name are set, the canonical name takes precedence.

| Legacy alias | Canonical equivalent | Description |
|---|---|---|
| `ALL_SMI_ALERT_TEMP` | `ALL_SMI_ALERTS_TEMP_WARN_C` | Temperature warning threshold (°C); also auto-raises `temp_crit_c` if needed. |
| `ALL_SMI_ALERT_UTIL_LOW_MINS` | `ALL_SMI_ALERTS_UTIL_IDLE_WARN_MINS` | Minutes idle before alert fires. |
| `ALL_SMI_ENERGY_PRICE` | `ALL_SMI_ENERGY_PRICE_PER_KWH` | Price per kWh. |
| `ALL_SMI_ENERGY_NO_COST` | `ALL_SMI_ENERGY_SHOW_COST=false` | Set to `1`/`true` to hide the cost column. |
| `ALL_SMI_ENERGY_WAL_PATH` | `ALL_SMI_ENERGY_WAL_PATH` | WAL file path (same canonical name). |
| `ALL_SMI_ENERGY_NO_WAL` | `ALL_SMI_ENERGY_WAL_ENABLED=false` | Set to `1`/`true` to disable WAL. |
| `ALL_SMI_ENERGY_GAP_SECONDS` | `ALL_SMI_ENERGY_GAP_INTERPOLATE_SECONDS` | Interpolation gap in seconds. |
| `ALL_SMI_ENERGY_CURRENCY` | `ALL_SMI_ENERGY_CURRENCY` | Currency symbol (same canonical name). |

### Other environment variables

These variables have no config-file key; except for `ALL_SMI_LOG_DIR`, they also apply when all-smi is used as a library.

| Env var | Description |
|---|---|
| `ALL_SMI_CPU_TEMP_SENSOR` | Linux only. Selects the CPU temperature sensor: `<driver>:temp<N>` (for example `it87:temp2`), `<driver>:<label>` (for example `nct6798:CPUTIN`), or an absolute path to a `temp*_input` or thermal zone `temp` file under `/sys`. Read once per process; an invalid value is ignored and reported by `all-smi doctor`. See [Wrong or missing CPU temperature on Linux](troubleshooting.md#wrong-or-missing-cpu-temperature-on-linux). |
| `ALL_SMI_LOG_DIR` | API mode only. Directory for daily log files (`all-smi.<date>.log`, the last 14 are kept) instead of standard output. Created if missing. It must not be a symbolic link, and root also needs a path that no other user or group can write to, which rules out `/var/log` on Ubuntu. If it cannot be used, all-smi prints a warning and logs to standard output. The [launchd service](services.md#macos-launchd) sets it. |
| `ALL_SMI_AMD_PLUGIN` | Absolute path to the Linux AMD companion library (`liball_smi_amd.so`), in a [trusted location](installation.md#amd-companion-library-location). See [Cargo features](LIB_mode.md#cargo-features). |

The HTTP client of `view` and `record --source remote` reads these:

| Env var | Description |
|---|---|
| `ALL_SMI_AUTH_TOKEN` | Bearer token sent to every remote host. It is not sent over cleartext HTTP except to loopback; see [Bearer token](usage.md#bearer-token). |
| `ALL_SMI_ALLOW_INSECURE_AUTH` | `1` or `true` sends the token to non-loopback `http://` hosts too. Without it these hosts are not contacted while a token is set. |
| `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY`, `NO_PROXY` | Proxy for remote hosts, loopback included. The proxy can read the token in requests to `http://` hosts, with a warning at startup when that affects a loopback host. |
| `SUPPRESS_LOCALHOST_WARNING` | When set, hides the startup warning about loopback, private, and link-local addresses. |

### Cache paths

The platform cache directory is `$XDG_CACHE_HOME` (or `~/.cache`) on Linux, `~/Library/Caches` on macOS, and `%LOCALAPPDATA%` on Windows. Record output, the energy WAL, and users-CSV exports use this location consistently when no explicit path is configured.

If the energy WAL cannot be opened, API mode keeps counting in memory, logs a warning, and tries again every minute and at shutdown. On Windows an open first waits up to a second for another process, such as a virus scanner, to release the file. If the WAL cannot be read at startup, the lifetime counters start from zero until the next restart; the recorded totals stay in the file, which is then not compacted. Compaction is also off for the rest of the process when the file changed while all-smi could not open it, and permanently when it has the totals of more than 10,000 devices. Give each all-smi instance its own `wal_path`. On Unix, API mode locks the WAL through a `<wal_path>.lock` file next to it. An instance that finds the lock taken waits up to 6 seconds for the other one to shut down. After that it logs a warning, starts from the recorded totals, and does not persist its own energy, even after the other instance exits. If the filesystem does not support locks, all-smi logs a warning and writes anyway, and two instances sharing one file can then corrupt records.

The directory that holds the WAL, the Intel energy cache, a users-CSV export, or a recording without `--output` and `record.output_dir` must not itself be a symlink. For root on Linux and macOS, it must also meet the rule for [config files](#file-locations): it and every directory above it belong to root and are not writable by other users or by a group other than gid 0. Otherwise nothing is read or written there, and `record` exits with an error. For the WAL, all-smi logs one warning, and until the next start the counters start from zero and stay in memory; a file that is already there is left as it is. Typical cases and what to do:

- `sudo all-smi` with a preserved `HOME`: use `sudo -H`, or set `ALL_SMI_ENERGY_WAL_PATH` to a file in a directory that only root can write to, such as `/var/lib/all-smi/energy-wal.bin`.
- A root process with a `wal_path` below `/tmp` or on a volume that everyone can write to, such as a Kubernetes `emptyDir` (mode 0777), or that belongs to another uid: run all-smi as the uid that owns the volume, or use a volume that only root can write to.
- A directory that is a symlink: use the path it points to. systemd does this to `CacheDirectory=` and `StateDirectory=` in a unit with `DynamicUser=yes`, so use `/var/cache/private/<name>` or `/var/lib/private/<name>` there. The packaged unit has its own account and is not affected.

Energy is tracked for up to 10,000 devices. When more appear, API mode logs a warning and the TUI shows one. From 5,000 devices on, those not seen for an hour are dropped to make room. API mode with a WAL keeps the totals of up to 10,000 dropped devices and continues from them if they return. It drops devices only while it can write the WAL, so set `wal_enabled = false` on a read-only system. Without a WAL, and in the TUI, the total of a dropped device is lost.

On Windows, choose a `wal_path` that untrusted users cannot read, because any user who can open the file can keep it open and block persistence. The Windows service accepts a `wal_path` only in an existing directory that is owned by the system or Administrators and not writable by other accounts ([details](services.md#windows-service-control-manager)).

### SSH settings

The `[view]` section also accepts `ssh` (array of targets), `ssh_hostfile`, `ssh_key`, `ssh_config`, `ssh_strict_host_key`, `ssh_timeout_secs`, `ssh_fallback`, `ssh_known_hosts`, and `ssh_concurrency`. These keys do not have environment-variable overlays. See [SSH usage](usage.md#agentless-ssh-mode) for their meanings. `ssh_config` is accepted but not applied.

### Limitations

- `alerts.enabled = false` does not disable alerts; this key is currently a no-op.

- `general.theme`, `general.locale`, and the `[display]` settings are accepted and printed but are not currently applied by the TUI renderers.
- An explicit `snapshot --format json` does not override a non-JSON `snapshot.default_format`; the current CLI cannot distinguish that flag from its compiled default. Set `snapshot.default_format = "json"` in the selected config when a script requires JSON.
- Explicit SSH values equal to the CLI defaults (`--ssh-strict-host-key yes`, `--ssh-timeout-secs 10`, `--ssh-concurrency 32`) can be replaced by the corresponding config values. Check your selected config, especially the host-key policy.
- SSH keys are accepted by the loader but currently reported as unknown by `config validate --strict`; `config print` does not include them.
