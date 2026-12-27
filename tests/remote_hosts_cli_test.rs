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

//! Host lists and limits that `view` and `record` check before they start.
//!
//! Needs the binary, which a build without `cli` does not produce: the tests
//! would run whatever an earlier build left in the target directory.

#![cfg(feature = "cli")]

use std::path::Path;
use std::process::{Command, Output};

use all_smi::utils::command::new_command;

fn all_smi_command(home: &Path) -> Command {
    let mut command = new_command(env!("CARGO_BIN_EXE_all-smi"));
    command
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env_remove("ALL_SMI_VIEW_HOSTS");
    command
}

fn run_all_smi(home: &Path, args: &[&str]) -> Output {
    all_smi_command(home)
        .args(args)
        .output()
        .expect("run all-smi")
}

fn entered_alternate_screen(output: &Output) -> bool {
    const ENTER_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
    output
        .stdout
        .windows(ENTER_ALTERNATE_SCREEN.len())
        .any(|bytes| bytes == ENTER_ALTERNATE_SCREEN)
}

#[test]
fn view_rejects_invalid_host_before_entering_the_tui() {
    let home = tempfile::tempdir().expect("create isolated home");
    let output = run_all_smi(
        home.path(),
        &["view", "--hosts", "host-a:9090,host-b:not-a-port"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(stderr.contains("host-b:not-a-port"), "{stderr}");
    assert!(stderr.contains("invalid port"), "{stderr}");
    assert!(
        !entered_alternate_screen(&output),
        "invalid host must be rejected before alternate-screen output"
    );
}

#[test]
fn view_validates_config_and_environment_hosts_before_entering_the_tui() {
    let home = tempfile::tempdir().expect("create isolated home");
    let config = home.path().join("config.toml");
    std::fs::write(&config, "[view]\nhosts = [\"host-a:9090\", \"http://\"]\n")
        .expect("write config");
    let config_arg = config.to_string_lossy().into_owned();
    let from_config = run_all_smi(home.path(), &["--config", &config_arg, "view"]);
    let config_stderr = String::from_utf8_lossy(&from_config.stderr);
    assert!(!from_config.status.success());
    assert!(config_stderr.contains("http://"), "{config_stderr}");
    assert!(config_stderr.contains("missing host"), "{config_stderr}");
    assert!(!entered_alternate_screen(&from_config));

    let from_env = all_smi_command(home.path())
        .env("ALL_SMI_VIEW_HOSTS", "host-a:9090,,https://host-b:9443")
        .arg("view")
        .output()
        .expect("run all-smi with environment hosts");
    let env_stderr = String::from_utf8_lossy(&from_env.stderr);
    assert!(!from_env.status.success());
    assert!(env_stderr.contains("empty entry"), "{env_stderr}");
    assert!(!entered_alternate_screen(&from_env));
}

#[test]
fn remote_record_rejects_invalid_host_before_creating_output() {
    let home = tempfile::tempdir().expect("create isolated home");
    let recording = home.path().join("must-not-exist.ndjson");
    let recording_arg = recording.to_string_lossy().into_owned();
    let output = run_all_smi(
        home.path(),
        &[
            "record",
            "--source=remote",
            "--hosts",
            "host-a:9090,ftp://host-b:9090",
            "--output",
            &recording_arg,
        ],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(stderr.contains("ftp://host-b:9090"), "{stderr}");
    assert!(stderr.contains("unsupported scheme"), "{stderr}");
    assert!(
        !recording.exists(),
        "invalid host must be rejected before output creation"
    );
}

#[test]
fn more_than_a_thousand_hosts_are_rejected() {
    let home = tempfile::tempdir().expect("create isolated home");
    let hosts: Vec<String> = (0..1001).map(|i| format!("n{i}:9090")).collect();
    let output = run_all_smi(home.path(), &["view", "--hosts", &hosts.join(",")]);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert_eq!(output.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("more than 1000 entries"), "{stderr}");
    assert!(!entered_alternate_screen(&output));
}

#[test]
fn view_reports_an_unreadable_hostfile_before_entering_the_tui() {
    let home = tempfile::tempdir().expect("create isolated home");
    let hostfile = home.path().join("missing.txt");
    let output = run_all_smi(
        home.path(),
        &["view", "--hostfile", &hostfile.to_string_lossy()],
    );
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(stderr.contains("missing.txt"), "{stderr}");
    assert!(!entered_alternate_screen(&output));
}

/// Issue #576: a recording in which no host may be contacted is an error, not
/// a file of empty frames.
#[test]
fn remote_record_refuses_to_send_the_token_over_cleartext_http() {
    let home = tempfile::tempdir().expect("create isolated home");
    let recording = home.path().join("must-not-exist.ndjson");
    let output = all_smi_command(home.path())
        .env("ALL_SMI_AUTH_TOKEN", "test-token-value")
        .env_remove("ALL_SMI_ALLOW_INSECURE_AUTH")
        .args(["record", "--source=remote", "--hosts", "192.0.2.1:9090"])
        .arg("--output")
        .arg(&recording)
        .output()
        .expect("run all-smi with a token");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(stderr.contains("1 of 1 hosts will not be"), "{stderr}");
    assert!(stderr.contains("ALL_SMI_ALLOW_INSECURE_AUTH"), "{stderr}");
    assert!(!stderr.contains("test-token-value"), "{stderr}");
    assert!(!recording.exists());
}

/// The low limit applies to the child process only.
#[cfg(unix)]
#[test]
fn ssh_view_refuses_more_targets_than_the_descriptor_limit_allows() {
    let home = tempfile::tempdir().expect("create isolated home");
    let targets: Vec<String> = (0..100).map(|i| format!("u@192.0.2.{i}")).collect();
    let output = new_command("sh")
        .env("HOME", home.path())
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_CONFIG_HOME", home.path().join("config"))
        .args(["-c", "ulimit -n 128 && exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_all-smi"))
        .args(["view", "--ssh", &targets.join(",")])
        .arg("--ssh-known-hosts")
        .arg(home.path().join("known_hosts"))
        .output()
        .expect("run all-smi with a low descriptor limit");
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(!output.status.success());
    assert!(stderr.contains("100 SSH targets need 164"), "{stderr}");
    assert!(stderr.contains("is 128"), "{stderr}");
    assert!(stderr.contains("ulimit -n"), "{stderr}");
    assert!(!entered_alternate_screen(&output));
}
