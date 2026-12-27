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

//! Windows-only tests for the service host (issue #311).
//!
//! The dispatcher, the control handler, and the status reporting all
//! need a live Service Control Manager, so what is asserted here is the
//! part that does not: the configuration-to-arguments mapping, which is
//! the only place the service can silently diverge from what
//! `all-smi api` would have done on the same host.

use super::*;

#[test]
fn every_api_argument_is_resolved_from_configuration() {
    // The SCM launches the binary with exactly `service run`, so a
    // `None` reaching `run_api_mode` would silently fall back to a
    // compiled default and ignore the operator's config file.
    let settings = Settings::default();
    let args = api_args(&settings);
    assert_eq!(args.bind, Some(settings.api.bind));
    assert_eq!(args.port, Some(settings.api.port));
    assert_eq!(args.interval, Some(settings.api.interval_secs));
    assert_eq!(args.processes, Some(settings.api.processes));
    assert_eq!(args.process_scope, Some(settings.api.process_scope));
    assert_eq!(args.process_command, Some(settings.api.process_command));
}

#[test]
fn a_configured_port_reaches_the_listener_arguments() {
    let mut settings = Settings::default();
    settings.api.bind = "127.0.0.1".parse().unwrap();
    settings.api.port = 19191;
    settings.api.interval_secs = 7;
    settings.api.processes = true;
    let args = api_args(&settings);
    assert_eq!(args.bind, Some(settings.api.bind));
    assert_eq!(args.port, Some(19191));
    assert_eq!(args.interval, Some(7));
    assert_eq!(args.processes, Some(true));
}

#[test]
fn configured_process_settings_reach_the_server_policy() {
    use crate::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};

    let mut settings = Settings::default();
    settings.api.processes = true;
    settings.api.process_scope = ProcessScope::All;
    settings.api.process_command = CommandPolicy::Argv0;
    assert_eq!(
        api_args(&settings).process_policy(),
        ProcessPolicy {
            enabled: true,
            scope: ProcessScope::All,
            command: CommandPolicy::Argv0,
        }
    );
}

#[test]
fn the_unexpected_stop_exit_code_is_non_zero() {
    // A zero exit tells the SCM the service stopped on purpose, and the
    // configured failure actions never fire.
    assert_ne!(EXIT_CODE_UNEXPECTED_STOP, 0);
}

#[test]
fn a_wal_path_in_a_missing_directory_is_dropped() {
    let tmp = tempfile::tempdir().unwrap();
    let mut settings = Settings::default();
    let path = tmp.path().join("missing").join("wal.bin");
    settings.energy.wal_path = Some(path.to_string_lossy().into_owned());
    confine_wal(&mut settings);
    assert_eq!(settings.energy.wal_path, None);
}

#[test]
fn a_file_in_use_is_retried_until_it_is_released() {
    let in_use = || std::io::Error::from_raw_os_error(ERROR_SHARING_VIOLATION.0 as i32);
    let mut attempts = 0;
    let result = retry_while_in_use(|| {
        attempts += 1;
        if attempts < 3 { Err(in_use()) } else { Ok(()) }
    });
    assert!(result.is_ok());
    assert_eq!(attempts, 3);

    // Any other error is final.
    let mut attempts = 0;
    let result: std::io::Result<()> = retry_while_in_use(|| {
        attempts += 1;
        Err(std::io::ErrorKind::NotFound.into())
    });
    assert!(result.is_err());
    assert_eq!(attempts, 1);
}
