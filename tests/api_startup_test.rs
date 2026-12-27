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

//! `all-smi api` has to exit with a failure status when it cannot serve, or
//! cannot serve as restricted as it was told to (issue #563).

#![cfg(feature = "cli")]

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Output, Stdio};
use std::time::{Duration, Instant};

use all_smi::utils::command::new_command;

/// Kills the server when a test fails because it started after all.
struct Running(Option<Child>);

impl Drop for Running {
    fn drop(&mut self) {
        if let Some(child) = &mut self.0 {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Run all-smi with nothing from the user who runs the tests: `home` replaces
/// the directories, and no `ALL_SMI_*` variable is passed on.
fn run(home: &Path, arguments: &[&str], variables: &[(&str, &str)]) -> Output {
    let mut command = new_command(env!("CARGO_BIN_EXE_all-smi"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("ALL_SMI_") {
            command.env_remove(name);
        }
    }
    command
        .args(arguments)
        .env("HOME", home)
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_CONFIG_HOME", home.join("config"))
        // Windows does not take the cache directory from the environment.
        .env("ALL_SMI_ENERGY_NO_WAL", "1")
        .envs(variables.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut running = Running(Some(command.spawn().unwrap()));
    let deadline = Instant::now() + Duration::from_secs(60);
    while running.0.as_mut().unwrap().try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline, "the server started and runs");
        std::thread::sleep(Duration::from_millis(50));
    }
    running.0.take().unwrap().wait_with_output().unwrap()
}

fn assert_fails(output: &Output, reason: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains(reason), "{stderr}");
}

#[test]
fn a_port_in_use_is_a_failure_in_every_way_to_start_the_server() {
    let home = tempfile::tempdir().unwrap();
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();

    let output = run(
        home.path(),
        &["api", "--bind", "127.0.0.1", "--port", &port.to_string()],
        &[],
    );
    assert_fails(&output, "Failed to bind TCP listener");

    let config = home.path().join("explicit.toml");
    let text =
        format!("[general]\ndefault_mode = \"api\"\n[api]\nbind = \"127.0.0.1\"\nport = {port}\n");
    std::fs::write(&config, text).unwrap();
    let output = run(home.path(), &["--config", config.to_str().unwrap()], &[]);
    assert_fails(&output, "Failed to bind TCP listener");
}

#[cfg(unix)]
#[test]
fn a_token_file_that_others_can_read_is_a_failure() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let token = home.path().join("token");
    std::fs::write(&token, "example-token").unwrap();
    std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o644)).unwrap();
    let output = run(
        home.path(),
        &["api", "--bind", "127.0.0.1"],
        &[("ALL_SMI_API_AUTH_TOKEN_FILE", token.to_str().unwrap())],
    );
    assert_fails(&output, "mode 0644");
}

/// The settings in such a file are lost, and it may have restricted access.
#[cfg(target_os = "linux")]
#[test]
fn a_config_file_that_cannot_be_read_does_not_open_the_api() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join("config/all-smi");
    std::fs::create_dir_all(&directory).unwrap();
    let elsewhere = home.path().join("elsewhere.toml");
    std::fs::write(&elsewhere, "[api]\nbind = \"127.0.0.1\"\n").unwrap();
    std::os::unix::fs::symlink(&elsewhere, directory.join("config.toml")).unwrap();

    for variables in [&[][..], &[("ALL_SMI_GENERAL_DEFAULT_MODE", "api")]] {
        let arguments: &[&str] = if variables.is_empty() { &["api"] } else { &[] };
        let output = run(home.path(), arguments, variables);
        // Root skips a file that another user could have written, and the
        // directory of this test is below `/tmp`.
        if String::from_utf8_lossy(&output.stderr).contains("config: ignoring") {
            return;
        }
        assert_fails(&output, "could not be read");
    }
}
