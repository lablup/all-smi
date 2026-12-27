// Copyright 2025 Lablup Inc. and Jeongkyu Shin
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Support-bundle packer — writes a tar.gz containing the rendered
//! report plus a curated set of system context files.

use std::fs::File;
use std::path::{Path, PathBuf};
// Only the Unix-gated context collectors (uname/lspci/lsmod/dmesg/
// system_profiler) use these; on Windows none are compiled in.
#[cfg(unix)]
use std::time::Duration;

use anyhow::{Context, Result};
use flate2::Compression;
use flate2::write::GzEncoder;

use crate::common::config_env::SENSITIVE_ENV_VARS;
use crate::common::http_hosts::redact_host_list;
#[cfg(unix)]
use crate::doctor::exec::try_exec;
// Used on command output, which only Unix collects.
#[cfg(unix)]
use crate::doctor::redact::scrub_text;
use crate::doctor::redact::{RedactOptions, scrub, scrub_credentials};
use crate::doctor::report::{render_human_string, render_json_string};
use crate::doctor::{DoctorOptions, Report};

/// Build the support bundle at `path`. The archive layout is:
///
/// ```text
/// all-smi-doctor/
/// +-- report.txt         (human-readable)
/// +-- report.json        (machine-readable)
/// +-- env.txt            (filtered env vars, redacted)
/// +-- uname.txt          (Unix only)
/// +-- lspci.txt          (Linux only, GPU/accel keyword filter)
/// +-- lsmod.txt          (Linux only)
/// +-- dmesg-gpu.txt      (Linux only, last 200 GPU-keyword lines)
/// +-- version.txt        (package name+version+features+target)
/// +-- system_profiler_display.txt   (macOS only, --verbose only)
/// ```
pub fn write_bundle(path: &Path, report: &Report, opts: &DoctorOptions) -> Result<()> {
    let redact = opts.redact_options();

    // Compose the archive in-memory first so we can include derived pieces
    // (like the short-form version.txt that references the other files).
    let entries = collect_entries(report, opts, &redact)?;

    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create bundle parent {parent:?}"))?;
    }
    write_via_temp_file(path, |file| write_archive(file, &entries))
}

/// Write `entries` as a tar.gz stream into `file` and hand it back.
fn write_archive(file: File, entries: &[(String, Vec<u8>)]) -> Result<File> {
    let gz = GzEncoder::new(file, Compression::default());
    let mut tar = tar::Builder::new(gz);

    for (name, bytes) in entries {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o600);
        header.set_mtime(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
        header.set_cksum();
        tar.append_data(&mut header, name, bytes.as_slice())
            .with_context(|| format!("failed to append {name} to bundle"))?;
    }

    let gz = tar.into_inner().context("failed to finalise tar stream")?;
    gz.finish().context("failed to finalise gzip stream")
}

/// Create the file at `path` through a temporary sibling and a rename.
///
/// `write` gets the new temporary file and hands it back when it is done. The
/// file is then synced and renamed onto `path`, so `path` always ends up as a
/// new file with the permissions of [`open_temp_file`]: an earlier file is
/// replaced instead of being written into (its mode and owner do not carry
/// over), and a symlink is replaced instead of being followed. On any error
/// the temporary file is removed and `path` is left as it was.
///
/// An existing `path` that is not a regular file (a directory, a device, a
/// pipe) is refused, because the rename would replace it.
fn write_via_temp_file(path: &Path, write: impl FnOnce(File) -> Result<File>) -> Result<()> {
    if std::fs::metadata(path).is_ok_and(|md| !md.is_file()) {
        anyhow::bail!("{path:?} exists and is not a regular file");
    }

    let (file, temp) =
        create_temp_sibling(path).with_context(|| format!("failed to create {path:?}"))?;
    let file = write(file)?;
    // Persist the archive to disk before it appears under its final name.
    file.sync_all()
        .with_context(|| format!("failed to fsync bundle {path:?}"))?;
    // Windows cannot rename a file that is open without sharing.
    drop(file);
    temp.rename_to(path)
        .with_context(|| format!("failed to move the bundle to {path:?}"))
}

/// Removes the temporary file on drop unless it was renamed.
struct TempFile(Option<PathBuf>);

impl TempFile {
    fn rename_to(mut self, path: &Path) -> std::io::Result<()> {
        if let Some(temp) = &self.0 {
            retry_while_in_use(|| std::fs::rename(temp, path))?;
            self.0 = None;
        }
        Ok(())
    }
}

/// Run `rename`, and on Windows try again for up to half a second while a file
/// is in use: a virus scanner may briefly open the new archive, or the old one
/// it replaces.
fn retry_while_in_use(mut rename: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    const ATTEMPTS: u32 = 10;
    const DELAY: std::time::Duration = std::time::Duration::from_millis(50);
    // ERROR_ACCESS_DENIED and ERROR_SHARING_VIOLATION.
    let in_use = |e: &std::io::Error| cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32));
    for _ in 0..ATTEMPTS {
        match rename() {
            Err(e) if in_use(&e) => std::thread::sleep(DELAY),
            result => return result,
        }
    }
    rename()
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if let Some(temp) = &self.0 {
            let _ = std::fs::remove_file(temp);
        }
    }
}

/// Create `<path>.tmp.<pid>` next to `path`.
///
/// A killed run can leave that name behind, and PIDs repeat (in a container
/// they are nearly constant), so a taken name moves on to a numbered one.
/// An existing file is never opened.
fn create_temp_sibling(path: &Path) -> std::io::Result<(File, TempFile)> {
    const ATTEMPTS: u32 = 16;
    let mut attempt = 0;
    loop {
        let mut name = path.as_os_str().to_os_string();
        name.push(format!(".tmp.{}", std::process::id()));
        if attempt > 0 {
            name.push(format!(".{attempt}"));
        }
        let temp = PathBuf::from(name);
        match open_temp_file(&temp) {
            Ok(file) => return Ok((file, TempFile(Some(temp)))),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < ATTEMPTS => {
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Create a file that must not exist yet, readable by its owner only.
///
/// The same flags as the recorder's output (`src/record/writer.rs`). On Unix
/// that is `O_CREAT | O_EXCL | O_NOFOLLOW` with mode `0o600`; because the
/// file is always new, the mode always applies. On Windows the file is opened
/// with `share_mode(0)`, so no other process can open it while the archive is
/// being written.
fn open_temp_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(0);
    }
    options.open(path)
}

fn collect_entries(
    report: &Report,
    opts: &DoctorOptions,
    redact: &RedactOptions,
) -> Result<Vec<(String, Vec<u8>)>> {
    let mut out: Vec<(String, Vec<u8>)> = vec![
        (
            "all-smi-doctor/report.txt".to_string(),
            render_human_string(report, redact, opts)?.into_bytes(),
        ),
        (
            "all-smi-doctor/report.json".to_string(),
            render_json_string(report, redact)?.into_bytes(),
        ),
        (
            "all-smi-doctor/env.txt".to_string(),
            env_dump(redact).into_bytes(),
        ),
        (
            "all-smi-doctor/version.txt".to_string(),
            version_dump(report).into_bytes(),
        ),
    ];

    if let Some(bytes) = uname_bytes(redact) {
        out.push(("all-smi-doctor/uname.txt".to_string(), bytes));
    }
    if let Some(bytes) = lspci_bytes(redact) {
        out.push(("all-smi-doctor/lspci.txt".to_string(), bytes));
    }
    if let Some(bytes) = lsmod_bytes(redact) {
        out.push(("all-smi-doctor/lsmod.txt".to_string(), bytes));
    }
    if let Some(bytes) = dmesg_gpu_bytes(redact) {
        out.push(("all-smi-doctor/dmesg-gpu.txt".to_string(), bytes));
    }

    #[cfg(target_os = "macos")]
    if opts.verbose
        && let Some(bytes) = macos_system_profiler_bytes(redact)
    {
        out.push((
            "all-smi-doctor/system_profiler_display.txt".to_string(),
            bytes,
        ));
    }

    // TODO: once the effective merged config file (issue #192) ships,
    // append `all-smi-doctor/config.toml` here with the sensitive fields
    // redacted. Intentionally skipped for now because the config-file
    // tree does not yet exist.

    // Silence unused variable warnings on non-macOS builds.
    let _ = opts;

    Ok(out)
}

/// Case-insensitive substrings that mark a variable name as likely to
/// contain a secret. When any of these appear in the variable name (e.g.
/// `BACKENDAI_SECRET_KEY`, `NVIDIA_API_TOKEN`, `HUGGINGFACE_HUB_TOKEN`),
/// the value is replaced with a redaction marker before it is written to
/// the bundle. Match is substring-based so variant spellings such as
/// `ACCESS_KEY_ID`, `CLIENT_SECRET`, `BEARER_TOKEN` are all covered.
///
/// This list is applied even when `--include-identifiers` is set —
/// that flag opts back in to hostnames / IPs / usernames, not to
/// credential values which should never appear in a support bundle.
const SECRET_NAME_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "API_KEY",
    "APIKEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "AUTH",
    "SESSION",
    "COOKIE",
    "BEARER",
    "SIGNATURE",
    "ENCRYPTION_KEY",
    "CLIENT_SECRET",
];

/// Redaction marker substituted for the value of any variable whose
/// name matches [`is_secret_env_name`].
pub(crate) const REDACT_SECRET_VALUE: &str = "<redacted:secret>";

/// Returns `true` when `name` looks like a credential-bearing env var.
/// Matching is case-insensitive and substring-based so both
/// `BACKENDAI_SECRET_KEY` and `backendai_secret_key` are caught. Variables
/// behind a setting that `config print` redacts ([`SENSITIVE_ENV_VARS`])
/// count as well, whatever their name looks like.
pub(crate) fn is_secret_env_name(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_NAME_SUBSTRINGS.iter().any(|p| upper.contains(p))
        || SENSITIVE_ENV_VARS.contains(&upper.as_str())
}

/// Variables holding a comma-separated list of remote hosts, which may omit
/// the scheme that [`scrub_credentials`] needs to recognise a URL.
const HOST_LIST_ENV_VARS: &[&str] = &["ALL_SMI_VIEW_HOSTS", "BACKENDAI_CLUSTER_HOSTS"];

fn env_dump(redact: &RedactOptions) -> String {
    // `vars()` panics on a value that is not UTF-8.
    let vars = std::env::vars_os().map(|(k, v)| {
        (
            k.to_string_lossy().into_owned(),
            v.to_string_lossy().into_owned(),
        )
    });
    env_dump_from(vars, redact)
}

/// [`env_dump`] for the given variables.
fn env_dump_from(
    vars: impl IntoIterator<Item = (String, String)>,
    redact: &RedactOptions,
) -> String {
    // Keep the env dump focused on hardware-related prefixes so we
    // do not leak the whole environment unnecessarily. `PATH` and
    // `LD_LIBRARY_PATH` are intentionally *not* included verbatim —
    // their values frequently contain `/home/<username>` segments
    // and private build directories. A compact length-only summary
    // is emitted for them instead so the bundle still reflects
    // whether they are set without leaking personal filesystem
    // layout.
    let keep = [
        "ALL_SMI_",
        "CUDA_",
        "NVIDIA_",
        "ROCR_",
        "HIP_",
        "HSA_",
        "TPU_",
        "CLOUD_TPU_",
        "HL_",
        "HABANA_",
        "NO_COLOR",
        "USER",
        "HOSTNAME",
        "KUBERNETES_",
        "BACKENDAI_",
        "HOME",
    ];
    let all: Vec<(String, String)> = vars.into_iter().collect();
    let mut vars: Vec<(String, String)> = all
        .iter()
        .filter(|(k, _)| keep.iter().any(|p| k.starts_with(*p) || k == p))
        .cloned()
        .map(|(k, v)| {
            if is_secret_env_name(&k) {
                (k, REDACT_SECRET_VALUE.to_string())
            } else if HOST_LIST_ENV_VARS.contains(&k.as_str()) {
                let hosts = redact_host_list(&v);
                (k, hosts)
            } else {
                let v = scrub_credentials(&v);
                (k, v)
            }
        })
        .collect();
    vars.sort_by(|a, b| a.0.cmp(&b.0));

    let mut text = String::new();
    for (k, v) in vars {
        text.push_str(&format!("{k}={v}\n"));
    }

    // Summarise PATH / LD_LIBRARY_PATH without their content: the
    // fact of being set and the number of entries is useful for
    // debugging; the actual paths are not.
    for var in ["PATH", "LD_LIBRARY_PATH"] {
        match all.iter().find(|(k, _)| k == var) {
            Some((_, v)) if !v.is_empty() => {
                let sep = if cfg!(windows) { ';' } else { ':' };
                let entries = v.split(sep).filter(|s| !s.is_empty()).count();
                text.push_str(&format!("{var}=<redacted:path-list {entries} entries>\n"));
            }
            _ => {}
        }
    }

    // Credentials are gone already, value by value. Looking for them again in
    // the joined text could match from one host list entry into the next.
    scrub(&text, redact)
}

fn version_dump(report: &Report) -> String {
    let features = enabled_features().join(",");
    let level_zero = level_zero_effective();
    let triple = crate::doctor::checks::platform::checks()
        .iter()
        .find(|c| c.id == "platform.runtime")
        .map(|c| (c.run)(&Default::default()))
        .map(|r| r.message().to_string())
        .unwrap_or_else(|| "target unknown".to_string());
    let version = &report.version;
    let schema = report.schema;
    let timestamp = &report.timestamp;
    format!(
        "all-smi {version}\nschema: {schema}\ntimestamp: {timestamp}\nfeatures: {features}\nlevel_zero: {level_zero}\nruntime: {triple}\n"
    )
}

/// Whether the Intel Level Zero backend was compiled into this binary.
///
/// Deliberately separate from [`enabled_features`], which is contractually
/// a list of enabled *cargo features*. Level Zero is not purely a feature:
/// `build.rs` turns it on for every Windows target regardless of
/// `--features level_zero`, so on Windows the feature list says nothing
/// about whether the backend is there. That is exactly what someone
/// reading a support bundle needs to know, because it decides whether GPU
/// temperature, power, and frequency can be collected at all.
fn level_zero_effective() -> &'static str {
    if cfg!(all_smi_level_zero) {
        "compiled-in"
    } else {
        "absent"
    }
}

fn enabled_features() -> Vec<&'static str> {
    let mut v = vec![
        #[cfg(feature = "cli")]
        "cli",
        // Retained as a cargo-feature record for compatibility. It is a no-op;
        // `amd.libamdgpu_top.abi` in the doctor report carries effective plugin
        // availability and the exact runtime failure reason.
        #[cfg(feature = "amd")]
        "amd",
        #[cfg(feature = "mock")]
        "mock",
        #[cfg(feature = "furiosa")]
        "furiosa",
        // Recorded because this feature decides what the Intel GPU readers can
        // collect at all: with it the readers dlopen the Level Zero loader and
        // surface per-engine activity plus Sysman power, without it they fall
        // back to the sysfs/WMI baseline. Omitting it hid the one fact that
        // explains why two builds report different Intel GPU metrics (issue
        // #362). Every feature declared in Cargo.toml except `default` must have
        // an arm here; `bundle_covers_every_declared_feature` enforces that.
        //
        // This arm tracks the cargo feature and nothing else. On Windows the
        // backend is compiled in whether or not the feature is set, so read the
        // `level_zero:` line of version.txt for the effective state; see
        // `level_zero_effective`.
        #[cfg(feature = "level_zero")]
        "level_zero",
    ];
    if v.is_empty() {
        v.push("none");
    }
    v
}

fn uname_bytes(redact: &RedactOptions) -> Option<Vec<u8>> {
    #[cfg(unix)]
    {
        let out = try_exec("uname", &["-a"], Duration::from_millis(500))?;
        if out.success() {
            return Some(scrub_text(out.stdout.trim_end(), redact).into_bytes());
        }
        None
    }
    #[cfg(not(unix))]
    {
        let _ = redact;
        None
    }
}

fn lspci_bytes(redact: &RedactOptions) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let out = try_exec("lspci", &["-vv"], Duration::from_millis(2_500))?;
        if !out.success() {
            return None;
        }
        // Filter to GPU-relevant lines plus their indented continuations
        // so reviewers see the accompanying capability / driver block.
        let mut keep: Vec<String> = Vec::new();
        let mut in_match = false;
        let keywords = [
            "VGA",
            "3D",
            "Display",
            "NVIDIA",
            "AMD",
            "Habana",
            "Tenstorrent",
            "Accel",
        ];
        for line in out.stdout.lines() {
            let trimmed = line.trim_start();
            if trimmed == line && !line.is_empty() {
                // New device block — decide whether to keep it.
                in_match = keywords.iter().any(|k| line.contains(k));
            }
            if in_match {
                keep.push(line.to_string());
            }
        }
        let text = keep.join("\n");
        Some(scrub_text(&text, redact).into_bytes())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = redact;
        None
    }
}

fn lsmod_bytes(redact: &RedactOptions) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        let out = try_exec("lsmod", &[], Duration::from_millis(1_000))?;
        if !out.success() {
            return None;
        }
        Some(scrub_text(&out.stdout, redact).into_bytes())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = redact;
        None
    }
}

fn dmesg_gpu_bytes(redact: &RedactOptions) -> Option<Vec<u8>> {
    #[cfg(target_os = "linux")]
    {
        // `dmesg` on modern kernels requires CAP_SYSLOG or `kernel.dmesg_restrict=0`.
        // If it fails (permission denied) we silently omit the file, per the
        // issue spec.
        let out = try_exec("dmesg", &["-T"], Duration::from_millis(2_500))?;
        if !out.success() {
            return None;
        }
        let keywords = ["nvidia", "amdgpu", "i915", "habanalabs", "drm", "tt-kmd"];
        let filtered: Vec<&str> = out
            .stdout
            .lines()
            .filter(|l| keywords.iter().any(|k| l.to_lowercase().contains(k)))
            .collect();
        // Last 200 lines only.
        let start = filtered.len().saturating_sub(200);
        let text = filtered[start..].join("\n");
        Some(scrub_text(&text, redact).into_bytes())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = redact;
        None
    }
}

#[cfg(target_os = "macos")]
fn macos_system_profiler_bytes(redact: &RedactOptions) -> Option<Vec<u8>> {
    // system_profiler SPDisplaysDataType is expensive — gated behind
    // --verbose in the CLI surface.
    let out = try_exec(
        "system_profiler",
        &["SPDisplaysDataType"],
        Duration::from_millis(2_900),
    )?;
    if !out.success() {
        return None;
    }
    Some(scrub_text(&out.stdout, redact).into_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doctor::Summary;

    /// Both sources are embedded at compile time. `Cargo.toml` is reached
    /// through `CARGO_MANIFEST_DIR` and this module's own file through a
    /// relative include, so neither depends on the working directory.
    const MANIFEST: &str = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml"));
    const BUNDLE_SOURCE: &str = include_str!("bundle.rs");

    /// Feature names declared in the `[features]` table of `Cargo.toml`.
    ///
    /// Continuation lines of multi-line arrays carry no `=` and are skipped,
    /// as are comments and blank lines. Keys that are not bare identifiers
    /// are ignored so a stray quoted entry cannot be mistaken for a feature.
    fn declared_features(manifest: &str) -> Vec<&str> {
        let mut out = Vec::new();
        let mut in_features = false;
        for line in manifest.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('[') {
                in_features = trimmed == "[features]";
                continue;
            }
            if !in_features || trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((name, _)) = trimmed.split_once('=') else {
                continue;
            };
            let name = name.trim();
            if !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
            {
                out.push(name);
            }
        }
        out
    }

    /// Source text of `enabled_features`, from its signature to the next
    /// top-level `fn`. Restricting the scan to this span keeps unrelated
    /// feature gates elsewhere in the file, and the literals in this test
    /// module, from satisfying the coverage assertion.
    fn enabled_features_body(source: &str) -> &str {
        let start = source.find("fn enabled_features()").expect(
            "fn enabled_features() not found in bundle.rs; if it was renamed or moved, update \
             this test to point at the new location",
        );
        let rest = &source[start..];
        let end = rest.find("\nfn ").unwrap_or(rest.len());
        &rest[..end]
    }

    /// Feature names appearing in `#[cfg(feature = "...")]` attributes.
    fn cfg_gated_features(body: &str) -> Vec<&str> {
        const MARKER: &str = "#[cfg(feature = \"";
        let mut out = Vec::new();
        let mut rest = body;
        while let Some(i) = rest.find(MARKER) {
            rest = &rest[i + MARKER.len()..];
            let Some((name, tail)) = rest.split_once('"') else {
                break;
            };
            out.push(name);
            rest = tail;
        }
        out
    }

    /// Every declared cargo feature must be representable in the bundle's
    /// feature list.
    ///
    /// The arms are `#[cfg]`-gated, so a running test only observes the
    /// features it was itself built with and cannot notice a missing arm for
    /// a disabled one. Comparing the manifest against the source text is what
    /// makes the check independent of the build configuration. This function
    /// has already drifted twice (`amd` arrived late in #358, `level_zero` was
    /// missing from the start, #362), which is what the assertion is for.
    ///
    /// `default` is excluded: it is an alias for other features rather than a
    /// runtime capability of its own.
    #[test]
    fn bundle_covers_every_declared_feature() {
        let declared = declared_features(MANIFEST);
        assert!(
            declared.contains(&"default") && declared.contains(&"cli"),
            "parsing the [features] table of Cargo.toml looks broken, got {declared:?}"
        );

        let covered = cfg_gated_features(enabled_features_body(BUNDLE_SOURCE));
        for feature in declared {
            if feature == "default" {
                continue;
            }
            assert!(
                covered.contains(&feature),
                "cargo feature `{feature}` is declared in Cargo.toml but enabled_features() has \
                 no arm for it, so a build with it would understate itself in support bundles; \
                 arms found: {covered:?}"
            );
        }
    }

    /// The reported list must match what the binary was actually built with,
    /// in both directions: a compiled-in feature appears and a compiled-out
    /// one does not.
    #[test]
    fn enabled_features_matches_build_configuration() {
        let features = enabled_features();
        for (name, compiled_in) in [
            ("cli", cfg!(feature = "cli")),
            ("amd", cfg!(feature = "amd")),
            ("mock", cfg!(feature = "mock")),
            ("furiosa", cfg!(feature = "furiosa")),
            ("level_zero", cfg!(feature = "level_zero")),
        ] {
            assert_eq!(
                features.contains(&name),
                compiled_in,
                "feature `{name}` compiled in: {compiled_in}, but reported list is {features:?}"
            );
        }
    }

    #[test]
    fn bundle_writes_expected_entries() {
        // A `NamedTempFile` stays open at the path it owns, and
        // `write_bundle` creates or replaces a file at that same path.
        // Windows refuses that while the handle is alive (os error 32);
        // Unix permits it, which is why this passed everywhere else. Hand
        // the writer a path inside a temp directory instead, so nothing
        // else holds it open.
        let dir = tempfile::tempdir().expect("tempdir");
        let bundle = dir.path().join("bundle.tar.gz");
        let report = Report {
            schema: 1,
            version: "0.99.9".to_string(),
            timestamp: "2026-04-20T00:00:00Z".to_string(),
            summary: Summary {
                pass: 1,
                warn: 0,
                fail: 0,
                skip: 0,
            },
            checks: vec![],
        };
        let opts = DoctorOptions {
            json: false,
            verbose: false,
            bundle_path: Some(bundle.clone()),
            include_identifiers: true,
            remote_checks: vec![],
            skip: vec![],
            only: vec![],
            use_color: false,
        };
        write_bundle(&bundle, &report, &opts).expect("bundle ok");
        let bytes = std::fs::read(&bundle).expect("read bundle");
        // Cheap sanity check: the gzip header magic should be present.
        assert!(bytes.len() > 2);
        assert_eq!(bytes[0], 0x1f);
        assert_eq!(bytes[1], 0x8b);
    }

    #[test]
    fn is_secret_env_name_matches_common_patterns() {
        assert!(is_secret_env_name("BACKENDAI_SECRET_KEY"));
        assert!(is_secret_env_name("BACKENDAI_ACCESS_KEY"));
        assert!(is_secret_env_name("AWS_SESSION_TOKEN"));
        assert!(is_secret_env_name("HUGGINGFACE_HUB_TOKEN"));
        assert!(is_secret_env_name("MY_API_KEY"));
        assert!(is_secret_env_name("github_client_secret"));
        assert!(is_secret_env_name("SERVICE_PASSWORD"));
        assert!(is_secret_env_name("BEARER_TOKEN_PROD"));

        assert!(!is_secret_env_name("NVIDIA_VISIBLE_DEVICES"));
        assert!(!is_secret_env_name("CUDA_VISIBLE_DEVICES"));
        assert!(!is_secret_env_name("HOME"));
        assert!(!is_secret_env_name("USER"));
        assert!(!is_secret_env_name("PATH"));
    }

    #[test]
    fn env_dump_redacts_secret_values_and_summarises_path() {
        let opts = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            scrub_kernel_pointers: false,
            enabled: true,
        };
        let dump = env_of(
            &[
                ("ALL_SMI_DOCTOR_TEST_TOKEN", "hunter2"),
                ("ALL_SMI_DOCTOR_TEST_PLAIN", "public-value"),
                ("PATH", "/a:/b:/c"),
            ],
            &opts,
        );

        // Secret value replaced with redaction marker.
        assert!(
            dump.contains("ALL_SMI_DOCTOR_TEST_TOKEN=<redacted:secret>"),
            "secret value must be redacted: {dump}"
        );
        assert!(
            !dump.contains("hunter2"),
            "raw secret must not appear in bundle: {dump}"
        );

        // Non-secret value preserved verbatim.
        assert!(
            dump.contains("ALL_SMI_DOCTOR_TEST_PLAIN=public-value"),
            "non-secret value must be preserved: {dump}"
        );

        // PATH entries replaced with a length-only summary.
        assert!(
            dump.contains("PATH=<redacted:path-list"),
            "PATH must be summarised: {dump}"
        );
        assert!(
            !dump.contains("/a:/b:/c"),
            "raw PATH contents must not leak: {dump}"
        );
    }

    fn env_of(vars: &[(&str, &str)], redact: &RedactOptions) -> String {
        env_dump_from(
            vars.iter().map(|(k, v)| (k.to_string(), v.to_string())),
            redact,
        )
    }

    /// Both redaction modes: the default one, and `--include-identifiers`.
    fn redact_modes() -> [RedactOptions; 2] {
        let scrubbing = RedactOptions {
            hostname: None,
            username: None,
            extra_usernames: Vec::new(),
            scrub_kernel_pointers: true,
            enabled: true,
        };
        [scrubbing, RedactOptions::passthrough()]
    }

    #[test]
    fn env_dump_redacts_the_settings_config_print_redacts() {
        for redact in redact_modes() {
            for name in SENSITIVE_ENV_VARS {
                let dump = env_of(&[(name, "https://hooks.example/path-value")], &redact);
                assert_eq!(dump, format!("{name}={REDACT_SECRET_VALUE}\n"));
            }
        }
    }

    /// The API token is not a setting, so `config print` never has it. The
    /// name alone has to be enough here (issue #563).
    #[test]
    fn env_dump_redacts_the_bearer_tokens() {
        for redact in redact_modes() {
            for name in ["ALL_SMI_API_AUTH_TOKEN", "ALL_SMI_AUTH_TOKEN"] {
                let dump = env_of(&[(name, "example-value")], &redact);
                assert_eq!(dump, format!("{name}={REDACT_SECRET_VALUE}\n"));
            }
        }
    }

    #[test]
    fn env_dump_drops_url_userinfo() {
        for redact in redact_modes() {
            for (name, value, expected) in [
                (
                    "ALL_SMI_VIEW_HOSTS",
                    "http://user:pass@node-a:9090,http://user:pass@node-b:9090",
                    "http://***@node-a:9090,http://***@node-b:9090",
                ),
                // Hosts may be written without a scheme, also in one list
                // with others that have one.
                (
                    "ALL_SMI_VIEW_HOSTS",
                    "http://user:pass@node-a:9090,user:pass@node-b:9090,node-c:9090",
                    "http://***@node-a:9090,***@node-b:9090,node-c:9090",
                ),
                (
                    "BACKENDAI_CLUSTER_HOSTS",
                    "user:pass@node-a,http://user:pa,ss@node-b",
                    "***@node-a,<redacted:host>,***@node-b",
                ),
                (
                    "BACKENDAI_ENDPOINT",
                    "https://user:pass@api.example/v1",
                    "https://***@api.example/v1",
                ),
            ] {
                assert_eq!(
                    env_of(&[(name, value)], &redact),
                    format!("{name}={expected}\n")
                );
            }
        }
    }

    /// Only Windows reports a file in use through these codes, and only for a
    /// moment. Everything else fails at once.
    #[test]
    fn a_rename_is_retried_only_while_a_windows_file_is_in_use() {
        for (code, retried) in [(32, cfg!(windows)), (5, cfg!(windows)), (2, false)] {
            let mut calls = 0;
            let result = retry_while_in_use(|| {
                calls += 1;
                if calls == 1 {
                    Err(std::io::Error::from_raw_os_error(code))
                } else {
                    Ok(())
                }
            });
            assert_eq!(
                (result.is_ok(), calls),
                if retried { (true, 2) } else { (false, 1) }
            );
        }
    }

    fn empty_report() -> Report {
        Report {
            schema: 1,
            version: "0.99.9".to_string(),
            timestamp: "2026-04-20T00:00:00Z".to_string(),
            summary: Summary::default(),
            checks: vec![],
        }
    }

    fn bundle_opts(path: &Path) -> DoctorOptions {
        DoctorOptions {
            json: false,
            verbose: false,
            bundle_path: Some(path.to_path_buf()),
            include_identifiers: true,
            remote_checks: vec![],
            skip: vec![],
            only: vec![],
            use_color: false,
        }
    }

    /// The names in `dir`, to show that no temporary file is left.
    fn names_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A second run with the same path replaces the file, and the mode of the
    /// file that was there does not carry over.
    #[test]
    fn bundle_replaces_an_existing_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bundle.tar.gz");
        std::fs::write(&path, b"old").expect("old file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
        }

        for _ in 0..2 {
            write_bundle(&path, &empty_report(), &bundle_opts(&path)).expect("bundle ok");
            let bytes = std::fs::read(&path).expect("read bundle");
            assert_eq!(bytes[..2], [0x1f, 0x8b], "gzip header");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(&path).expect("metadata").permissions();
                assert_eq!(mode.mode() & 0o777, 0o600, "owner read/write only");
            }
            assert_eq!(names_in(dir.path()), ["bundle.tar.gz"]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn bundle_replaces_a_symlink_and_leaves_its_target_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target");
        std::fs::write(&target, b"untouched").expect("target");
        let path = dir.path().join("bundle.tar.gz");
        std::os::unix::fs::symlink(&target, &path).expect("symlink");

        write_bundle(&path, &empty_report(), &bundle_opts(&path)).expect("bundle ok");

        let kind = std::fs::symlink_metadata(&path).expect("metadata");
        assert!(kind.file_type().is_file(), "the link itself is replaced");
        assert_eq!(std::fs::read(&target).expect("target"), b"untouched");
        assert_eq!(names_in(dir.path()), ["bundle.tar.gz", "target"]);
    }

    #[test]
    fn a_failed_write_leaves_the_old_bundle_and_no_temporary_file() {
        use std::io::Write;

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bundle.tar.gz");
        std::fs::write(&path, b"old").expect("old file");

        let result = write_via_temp_file(&path, |mut file| {
            file.write_all(b"partial")?;
            anyhow::bail!("injected")
        });

        assert!(result.is_err());
        assert_eq!(std::fs::read(&path).expect("old file"), b"old");
        assert_eq!(names_in(dir.path()), ["bundle.tar.gz"]);
    }

    /// A leftover from a killed run with the same PID is not opened and does
    /// not block the next bundle.
    #[test]
    fn a_leftover_temporary_file_is_skipped() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bundle.tar.gz");
        let leftover = format!("bundle.tar.gz.tmp.{}", std::process::id());
        std::fs::write(dir.path().join(&leftover), b"leftover").expect("leftover");

        write_bundle(&path, &empty_report(), &bundle_opts(&path)).expect("bundle ok");

        assert_eq!(
            std::fs::read(dir.path().join(&leftover)).expect("leftover"),
            b"leftover"
        );
        assert_eq!(names_in(dir.path()), ["bundle.tar.gz", leftover.as_str()]);
    }

    /// The rename would replace a device node or an empty directory.
    #[test]
    fn a_destination_that_is_not_a_regular_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("bundle.tar.gz");
        std::fs::create_dir(&path).expect("directory");
        assert!(write_bundle(&path, &empty_report(), &bundle_opts(&path)).is_err());
        assert!(path.is_dir());
        assert_eq!(names_in(dir.path()), ["bundle.tar.gz"]);
    }

    /// The effective Level Zero state is reported separately from the
    /// cargo-feature list, and tracks the `all_smi_level_zero` cfg rather
    /// than `--features level_zero`.
    ///
    /// The two no longer agree anywhere: `build.rs` turns the backend on
    /// for every Linux and Windows target regardless of the feature, so a
    /// default build on either reports `level_zero: compiled-in` while
    /// `features:` correctly omits it. That divergence is the whole reason
    /// this line exists.
    #[test]
    fn level_zero_effective_tracks_the_cfg_alias() {
        assert_eq!(
            level_zero_effective() == "compiled-in",
            cfg!(all_smi_level_zero)
        );

        // The rule build.rs implements. Only the positive direction is
        // asserted: the compiler enforces the other half, because a target
        // without the backend's `libloading` dependency does not build with
        // the cfg forced on, which is a louder failure than this test. A
        // scratch probe that widens the gate by hand is also allowed to
        // turn it on anywhere, and should not have to fail here to do it.
        if cfg!(target_os = "linux") || cfg!(target_os = "windows") {
            assert_eq!(level_zero_effective(), "compiled-in");
        }
    }

    /// The line has to be in version.txt itself, not merely computable: a
    /// support bundle is read by someone who does not have the build.
    #[test]
    fn version_dump_reports_the_level_zero_state() {
        let report = Report {
            schema: 1,
            version: "0.99.9".to_string(),
            timestamp: "2026-04-20T00:00:00Z".to_string(),
            summary: Summary {
                pass: 0,
                warn: 0,
                fail: 0,
                skip: 0,
            },
            checks: vec![],
        };
        let dump = version_dump(&report);
        assert!(
            dump.contains(&format!("level_zero: {}", level_zero_effective())),
            "version.txt must record the effective Level Zero state, got:\n{dump}"
        );
    }
}
