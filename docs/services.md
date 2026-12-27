# Running as a service

[Home](../README.md) · [Documentation](../README.md#documentation)

`all-smi api` is the data source behind `all-smi view --hosts/--hostfile`, so on a cluster it wants to start at boot, restart on failure, and log to the platform's journal. The `all-smi service` subcommand installs and controls it:

```bash
all-smi service install   [--user] [--service-user NAME] [--now] [--force] [--allow-untrusted-path]
all-smi service uninstall [--user] [--force]
all-smi service start     [--user]
all-smi service stop      [--user]
all-smi service restart   [--user]
all-smi service status    [--user] [--json]
```

The default scope is system-wide and requires root on Unix or Administrator rights on Windows. On Linux and macOS, `--user` installs a per-user service with no elevation. `status` exits `0` when the service is running and `3` when it is stopped or not installed, mirroring `systemctl is-active`; every other failure exits `1`.

There are deliberately no `--port` or `--interval` flags on `install`. Runtime configuration lives in the environment file and the TOML config file, so changing a setting never means regenerating and reinstalling the service definition.

### Where the executable must live

`install` registers the path of the `all-smi` that you run. A system service runs that file at every start, by default as root or LocalSystem, so a system-wide `install` refuses an executable that anyone but an administrator could replace. The refusal names the file or directory at fault and how to fix it.

- **Linux and macOS:** the file and every directory above it must belong to root and must not be writable by others, or by a group other than gid 0 (on macOS also `admin`). A sticky directory such as `/nix/store` may be group-writable.
- **Windows:** the file and its folder must be owned by the system, Administrators, or TrustedInstaller, and no other account may be able to change them. No other account may be able to replace a folder further up either.

On Linux and macOS the check reads owners and mode bits, not access control lists.

A binary from `cargo install`, a build tree, or an archive unpacked in your home directory does not pass. Install from a copy that only root can replace:

```bash
sudo mkdir -p /usr/local/bin
sudo install -m 0755 "$(command -v all-smi)" /usr/local/bin/
sudo /usr/local/bin/all-smi service install --now
```

- On glibc Linux with AMD GPUs, copy `liball_smi_amd.so` along with it. See [AMD companion library location](installation.md#amd-companion-library-location).
- The copy is not updated with the original. Repeat the `install` command after an upgrade, then restart the service.
- Use `/opt/all-smi/bin` instead where `/usr/local` or `/usr/local/bin` belongs to a user, as with Homebrew on an Intel Mac, or is group-writable, as on some Debian installations.
- `--allow-untrusted-path` installs anyway and prints a warning. `--force` does not imply it. On Linux it does not help for a file below `/home`, `/root`, `/run/user`, `/tmp`, or `/var/tmp`, because the unit cannot see those directories.
- `--user` installs are not checked, because such a service has no more rights than the user who owns the file. The exception is root, whose user services are checked as well.
- Services installed by an earlier release keep running from the path they were registered with. If that path does not pass, install again from a protected copy.

## Linux (systemd)

The canonical unit is [`packaging/systemd/all-smi.service`](../packaging/systemd/all-smi.service). Both installation paths use it: the Debian package ships it verbatim, and `all-smi service install` embeds the same file and rewrites `ExecStart=` plus the account directives for the scope you asked for.

**From the Debian package or PPA.** The package installs the unit but leaves it disabled, because opening a listening port as a side effect of `apt install` would be a surprise on a machine where `all-smi` is just a CLI tool:

```bash
sudo apt install all-smi
sudo systemctl enable --now all-smi
curl -s localhost:9090/metrics | head
journalctl -u all-smi -f
```

The package also creates a dedicated `all-smi` system account and installs `/etc/default/all-smi` as a conffile for environment overrides.

**From a tarball, `cargo install`, or a local build.** Use the subcommand:

```bash
# System-wide, started immediately. The binary must be in a place that
# only root can write to; see "Where the executable must live" above.
sudo all-smi service install --now
all-smi service status

# Run as a dedicated account instead of root (recommended where your
# vendor CLI permits it; create the account first).
sudo all-smi service install --service-user all-smi --now

# Per-user, no root. Add `loginctl enable-linger $USER` for boot persistence.
all-smi service install --user --now
all-smi service status --user

sudo all-smi service uninstall
```

The subcommand default is root, not a dedicated account, because vendor CLIs (`hl-smi`, `rbln-stat`, `furiosa-smi`) differ in what permissions they need, and a wrong guess yields a silently empty metrics page. The Debian package can take the opposite default because its unit is tested against the `all-smi` account.

`install` refuses to run when a package manager already owns the binary (`dpkg` at `/usr/bin/all-smi`, or a Homebrew prefix) and points at that package manager's own command instead. Both `install` and `uninstall` also refuse to touch a unit file that lacks the `# Managed by 'all-smi service'` marker. Pass `--force` to override either refusal.

`--service-user` accepts ASCII letters, digits, `_`, `-`, and `.`. For an account whose name has other characters, such as `user@domain`, add a drop-in with `sudo systemctl edit all-smi` that sets `User=` and `Group=`.

**Sandbox and limits.** The unit makes the filesystem and kernel settings read-only, limits system calls to systemd's `@system-service` set and sockets to IP, Unix, and netlink, and caps the service at 1 GiB of memory, 1024 tasks, and 4096 open files. The packaged unit, and an install with `--service-user`, also run without any capability. An install that runs as root keeps its capabilities and may also call `perf_event_open`, which the Intel GPU engine counters need. A filtered system call fails with `EPERM`, so a vendor tool that needs one loses its own metrics and the exporter goes on. If metrics that `sudo all-smi api` shows are missing from the service, relax the directive in a drop-in. This one allows more system calls and more memory:

```ini
# sudo systemctl edit all-smi
[Service]
SystemCallFilter=@debug
MemoryMax=2G
```

- For isolation, use the packaged unit or `--service-user`. The sandbox of a service that runs as root limits accidents, but does not contain a compromised process.
- A drop-in that sets `AmbientCapabilities=` must also list the same capabilities in `CapabilityBoundingSet=`.
- If the service exceeds the memory limit, the kernel stops one of its processes. systemd restarts the service only if that was the exporter itself.
- After a change of the hostname, restart the service to see the new one.
- Older systemd versions ignore the directives they do not know, with a warning in the journal.
- A user service keeps the system call, socket, and resource limits, but not the directives that need privileges. Its memory and task limits need cgroup v2.

**Configuration.** The system service reads `/etc/all-smi/config.toml`; a user service reads your usual per-user config path. Environment variables from `/etc/default/all-smi` take precedence over the TOML file:

```sh
# /etc/default/all-smi
ALL_SMI_API_PORT=9090
ALL_SMI_API_INTERVAL_SECS=3
RUST_LOG=info
```

`/etc/all-smi/config.toml` exists as its own discovery candidate because a service running as a dedicated account has no home directory, and because the unit sets `ProtectHome=true`, which makes even root's `~/.config` invisible to the service. `all-smi config path` lists the full search order for the current user.

**Unix socket.** Set `ALL_SMI_API_SOCKET=true` in the environment file. The socket is then `/run/all-smi/all-smi.sock`, in the directory that the unit provides through `RuntimeDirectory=`. Do not choose a path in `/tmp`: `PrivateTmp=true` hides it from everything outside the service.

**Access.** The service listens on every IPv4 interface. Set `ALL_SMI_API_BIND=127.0.0.1` in the environment file to accept local connections only, or `ALL_SMI_API_AUTH_TOKEN_FILE` to require a bearer token. The token file must belong to the account that the service runs as (`all-smi` for the Debian package) and have mode `0600`. See [Restricting access](../API.md#restricting-access).

**Other init systems.** OpenRC, runit, and sysvinit are not supported by the subcommand; it detects the absence of systemd and points at the canonical unit for manual adaptation.

## macOS (launchd)

The canonical job definition is [`packaging/launchd/com.lablup.all-smi.plist`](../packaging/launchd/com.lablup.all-smi.plist), a self-contained system LaunchDaemon you can also copy into `/Library/LaunchDaemons` by hand. `all-smi service install` embeds the same file and rewrites `ProgramArguments`, the log paths, and the account keys for the scope you asked for. The launchd label is `com.lablup.all-smi` in both scopes; they live in different domains, so the name never collides.

**From Homebrew.** The formula ships a service block, so `brew services` is the supported path and the subcommand refuses to install alongside it. `brew install` only writes the plist into the keg; it never calls `launchctl` for you, so the exporter is not listening until you run one of the `brew services start` commands below:

```bash
brew install all-smi

# Per-user. Bootstraps into gui/$UID, so it stops at logout.
brew services start all-smi

# Boot-time. Bootstraps into the system domain and survives a reboot
# with nobody logged in. This is the one a headless node wants.
sudo brew services start all-smi

curl -s localhost:9090/metrics | head
tail -f "$(brew --prefix)/var/log/all-smi.log"
```

The two invocations are not interchangeable. Without `sudo`, `brew services` targets your GUI login session; a rack-mounted Mac mini or Studio that reboots unattended will come back with no exporter running. With `sudo` it targets the system domain and starts at boot.

**From a zip, `cargo install`, or a local build.** Use the subcommand:

```bash
# System-wide LaunchDaemon at /Library/LaunchDaemons, started immediately.
# The binary must be in a place that only root can write to; see "Where the
# executable must live" above.
sudo all-smi service install --now
all-smi service status
sudo all-smi service uninstall

# Per-user LaunchAgent at ~/Library/LaunchAgents, no root.
all-smi service install --user --now
all-smi service status --user
```

A Homebrew installation belongs to the user who installed it, so it is also refused as a system service when `--force` lifts the Homebrew refusal. Use `sudo brew services start all-smi`, or copy the binary as described above. `sudo brew services` runs the binary as root from a prefix that this user can change, so prefer the copy where that matters.

**Logs.** The service writes `all-smi.<date>.log` in `/var/log/all-smi` for the daemon and `~/Library/Logs/all-smi` for the agent. It starts a new file every day (UTC) and keeps the last 14. The plist sets this directory through `ALL_SMI_LOG_DIR`. `all-smi.log` in the same directory is what launchd captures: startup messages, warnings of the device readers, and, after a crash, the panic message. With `--service-user NAME`, `install` creates `/var/log/all-smi/NAME` for the dated files and gives it to that account. If the dated files cannot be written, a warning goes to `all-smi.log` and so does the log itself, without rotation.

```bash
tail -f /var/log/all-smi/all-smi.*.log
```

A service installed by an earlier release logs everything to `all-smi.log` until you run `service install --now` again. That file is never rotated, so delete it afterwards if it has grown large. `uninstall` boots the job out and removes the plist but leaves the logs behind, so you can still read why you removed it.

**launchd has no separate "enabled" state.** A plist sitting in `LaunchDaemons` or `LaunchAgents` is bootstrapped automatically at boot or login, and `RunAtLoad` starts it from there. So `install` without `--now` writes the plist and stops, which is precisely "enabled at boot, not running yet"; `install --now` additionally boots the job out and back in, because launchd caches a loaded job's definition and bootstrapping over it fails rather than replacing it. `stop` boots the job out of its domain and leaves the plist, so the service returns at the next boot, matching `systemctl stop`. `install` also runs `launchctl enable` to clear a persistent disable override, which otherwise outlives both the plist and a reboot; `uninstall` deliberately does not `disable`, for the same reason.

**Configuration.** launchd has no `EnvironmentFile=` equivalent, so unlike the Linux service there is no `/etc/default/all-smi` analogue: the TOML config is the whole story. A system LaunchDaemon runs outside any login session, so `~/Library/Application Support` resolves to root's home rather than yours. `/Library/Application Support/all-smi/config.toml` is a discovery candidate exactly for that case, ordered after every per-user candidate so your own file still wins when both exist. `all-smi config path` lists the full search order.

`--service-user` sets `UserName` in system scope and drops `GroupName` rather than mirroring the account name the way the Linux renderer does. macOS has no convention that an account owns an eponymous group, so omitting the key makes launchd use the account's primary group straight from the password database. Give such an account a writable home directory, or point `[energy] wal_path` somewhere it can write, or the energy WAL degrades to in-memory with a warning in the log.

**Apple Silicon metrics under launchd.** The native readers (IOReport, the SMC, and `NSProcessInfo.thermalState`) need no GUI session and no sudo, and a LaunchAgent exports the same metric set a foreground `all-smi api` does: GPU utilization and power, SMC GPU and CPU temperatures, thermal pressure, P/E cluster frequencies, and CPU and ANE power where they are [available](../API.md#apple-silicon-power-availability). The plist sets `ProcessType` to `Background` so the exporter runs at background QoS on the efficiency cores and does not compete with the workload it is watching. That costs a few seconds of extra startup, because enumerating the IOReport channel list is the expensive part of coming up; it is a one-time cost per launch.

## Windows (Service Control Manager)

`all-smi service` registers a native Windows service through the Service Control Manager. Nothing is shelled out to `sc.exe`, and the release zip needs no extra files: the same `all-smi.exe` is both the CLI and the service host.

Every mutating action needs Administrator rights. Run them from an elevated Command Prompt, Windows Terminal, or PowerShell (right-click, "Run as administrator"); an unelevated attempt exits `1` with an explanation rather than a bare `os error 5`. `all-smi service status` works without elevation.

Put `all-smi.exe` in a folder that only administrators can change, such as `C:\Program Files\all-smi`, before you install. Copy it there rather than moving it, so that it gets the permissions of the folder. See [Where the executable must live](#where-the-executable-must-live).

```powershell
# Register and start. Starts automatically at boot from then on,
# with no logged-in user.
all-smi service install --now
all-smi service status
Invoke-WebRequest http://localhost:9090/metrics -UseBasicParsing | Select-Object -ExpandProperty Content

all-smi service restart
all-smi service stop
all-smi service uninstall
```

The service is named `all-smi` and appears in `services.msc` as **all-smi GPU/NPU Metrics Exporter**. It defaults to **LocalSystem** for service-mode sensor access; interactive monitoring does not universally require this account. Start type is plain automatic rather than delayed, so metrics exist early in boot. If the process dies, the SCM restarts it after 5 seconds, up to three times before the failure counter resets a day later.

`--user` is **not supported on Windows**: the SCM has no per-user service scope, so this is a platform limit rather than a missing feature. For a non-admin, per-login exporter, register a Task Scheduler task instead:

```powershell
schtasks /create /tn all-smi /tr "C:\path\to\all-smi.exe api" /sc onlogon
```

`all-smi service run` exists but is hidden: it is the SCM entry point, not a way to start the exporter by hand. Run from a console it explains itself and exits `1`. Use `all-smi api` for a foreground server.

**Idempotency.** Re-running `install` over a service that already points at the same `all-smi.exe` updates its configuration in place. A service of the same name that points somewhere else is refused, with the two paths named; pass `--force` to repoint it anyway. `uninstall` applies the same guard. This is the Windows counterpart of the Linux managed-by marker: the SCM offers nowhere to stamp one, so the registered binary path is the identity check.

Reconfiguring an already-running service does not restart it, matching `systemctl enable --now`. Run `all-smi service restart` to pick up a new binary path or config file.

**Configuration.** The service reads `%PROGRAMDATA%\all-smi\config.toml` (usually `C:\ProgramData\all-smi\config.toml`). That path exists because a service running as LocalSystem resolves `%APPDATA%` into `C:\Windows\System32\config\systemprofile\AppData\Roaming`, which no operator will ever edit. Your own `%APPDATA%\all-smi\config.toml` still wins for interactive runs; `all-smi config path` lists the full search order.

```toml
# C:\ProgramData\all-smi\config.toml
[api]
port = 9090
interval_secs = 3
```

Restart the service after editing it. Environment variables such as `RUST_LOG` are set for the service through its registry key, in the `Environment` value (type `REG_MULTI_SZ`) under `HKLM\SYSTEM\CurrentControlSet\Services\all-smi`.

**Data directory permissions.** `service install` gives `%PROGRAMDATA%\all-smi` and its `logs` subdirectory their own permissions instead of inheriting those of `%PROGRAMDATA%`. Both are owned by Administrators.

| Directory | SYSTEM, Administrators | Users | `--service-user` account |
|---|---|---|---|
| `all-smi` | full control | read | read |
| `all-smi\logs` | full control | no access | modify |

- `install` takes over an existing directory only when it is owned by the system or Administrators, is not a junction or symbolic link, and no other account can change its permissions. Otherwise it names the directory, exits `1`, and registers nothing.
- The service uses `config.toml` only when the file and its directory are owned by the system or Administrators and no other account can write to them. The file must also have no additional hard links. Otherwise the service logs an error and starts with the defaults and environment overrides. A file moved in from your own profile keeps you as its owner.
- Existing log files get the same permissions as new ones on every `install`, so changing the service account does not lock the new account out. A log file name that belongs to a link, a directory, or a file of an ordinary account is removed, with a warning. Other files in `logs` are left alone.
- If the registration fails, the permissions go back to those of the account that is still registered.

**When a file or directory is refused**, inspect it and remove it. If it is your own, run this from an elevated prompt, and for the data directory install again right away:

```powershell
icacls "C:\ProgramData\all-smi\config.toml" /setowner *S-1-5-32-544
icacls "C:\ProgramData\all-smi\config.toml" /reset
```

If even the owner cannot be read, take the file or directory over with `takeown /F "<path>" /A`, inspect it, then remove it.

**If the service uses the defaults and writes no log file**, it probably refused its data directory. It has no log to say so in, so run `all-smi service install` from an elevated prompt: it repairs the directory or names what is wrong with it.

**Upgrading from an earlier release.** Run `all-smi service install` once more from an elevated prompt to repair the permissions. A service running as LocalSystem also does this at start for directories that still inherit theirs. A `--service-user` service cannot, and runs without its config file and log file until you re-run the install. Permissions you set yourself on a directory with inheritance disabled stay until the next `install`, but must pass the same check.

**Energy WAL location.** The service uses `[energy] wal_path` only when the parent directory exists, is owned by the system or Administrators, and is not writable by accounts other than the service's own. The same goes for an existing WAL file, which the service's account may own. Otherwise it logs an error and uses its own cache directory. A `--service-user` account can only read `%PROGRAMDATA%\all-smi`, so give it a separate directory:

```powershell
mkdir D:\all-smi-wal
icacls D:\all-smi-wal /setowner *S-1-5-32-544
icacls D:\all-smi-wal /reset
icacls D:\all-smi-wal /inheritance:r /grant:r "*S-1-5-18:(OI)(CI)F" "*S-1-5-32-544:(OI)(CI)F" "NT AUTHORITY\LocalService:(OI)(CI)M"
```

`/reset` removes entries given to the directory itself, such as one for your own account, which `/inheritance:r` alone would keep. Leave out the last grant for a service that runs as LocalSystem.

**Logs.** stdout is void under the SCM, so the service writes to `%PROGRAMDATA%\all-smi\logs\all-smi.<date>.log`, rotated daily and pruned to the last 14 files. The default level is `info`; raise it with `RUST_LOG` through the registry value above. Reading the logs needs Administrator rights.

**Firewall.** `all-smi` never touches the firewall. To let other hosts scrape the exporter, open the port yourself from an elevated prompt:

```powershell
netsh advfirewall firewall add rule name="all-smi" dir=in action=allow protocol=TCP localport=9090
netsh advfirewall firewall delete rule name="all-smi"
```

## Log level

`all-smi api` and the services log at `all_smi=info,tower_http=warn` by default, which leaves out individual requests. Set `RUST_LOG=all_smi=debug,tower_http=debug` to log them. Rejected `/events` subscriptions are reported at most once a minute, with a count.

## Troubleshooting and readiness

A running service has bound its listener but may still be collecting its first sample. Check [`/-/ready`](../API.md#get--ready) before depending on telemetry; it also answers 503 when [collection has stalled](../API.md#stalled-collection). If the collection loop ends, the service exits with a failure and its service manager restarts it. Use the platform log paths above and [doctor](troubleshooting.md) to diagnose missing devices. For sandbox directives and account handling, see [service design notes](ARCHITECTURE.md#service-isolation).
