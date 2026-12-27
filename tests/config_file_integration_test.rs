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

//! Integration tests for the TOML config file support added by issue
//! #192. Covers the full precedence chain (CLI > env > file > default),
//! malformed input, unknown-keys behaviour, and the backward-compat
//! aliases.
//!
//! The tests call the loader directly. Only the exit status for an invalid
//! listen address needs the compiled binary.

#![cfg(feature = "cli")]

use all_smi::common::config_file::{self, ConfigError};
use all_smi::utils::command::new_command;

/// Shared mutex to serialise env-var mutation across tests. Cargo runs
/// test functions on multiple threads by default; without this lock,
/// `set_var`/`remove_var` calls race each other and produce flaky
/// failures that are hard to triage.
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn clear_all_env() {
    let keys = [
        "ALL_SMI_GENERAL_DEFAULT_MODE",
        "ALL_SMI_GENERAL_THEME",
        "ALL_SMI_GENERAL_LOCALE",
        "ALL_SMI_LOCAL_INTERVAL_SECS",
        "ALL_SMI_VIEW_HOSTFILE",
        "ALL_SMI_VIEW_HOSTS",
        "ALL_SMI_VIEW_INTERVAL_SECS",
        "ALL_SMI_API_BIND",
        "ALL_SMI_API_PORT",
        "ALL_SMI_API_SOCKET",
        "ALL_SMI_API_PROCESSES",
        "ALL_SMI_API_PROCESS_SCOPE",
        "ALL_SMI_API_PROCESS_COMMAND",
        "ALL_SMI_API_INTERVAL_SECS",
        "ALL_SMI_API_AUTH_TOKEN_FILE",
        "ALL_SMI_ALERTS_TEMP_WARN_C",
        "ALL_SMI_ALERTS_TEMP_CRIT_C",
        "ALL_SMI_ALERTS_UTIL_IDLE_PCT",
        "ALL_SMI_ALERTS_UTIL_IDLE_WARN_MINS",
        "ALL_SMI_ALERTS_HYSTERESIS_C",
        "ALL_SMI_ALERTS_BELL_ON_CRITICAL",
        "ALL_SMI_ALERTS_WEBHOOK_URL",
        "ALL_SMI_ALERT_TEMP",
        "ALL_SMI_ALERT_UTIL_LOW_MINS",
        "ALL_SMI_ENERGY_PRICE",
        "ALL_SMI_ENERGY_PRICE_PER_KWH",
        "ALL_SMI_ENERGY_CURRENCY",
        "ALL_SMI_ENERGY_NO_COST",
        "ALL_SMI_ENERGY_WAL_PATH",
        "ALL_SMI_ENERGY_NO_WAL",
        "ALL_SMI_ENERGY_GAP_SECONDS",
    ];
    unsafe {
        for k in keys {
            std::env::remove_var(k);
        }
    }
}

/// Case 1: env > file > default. With no CLI layer above this module,
/// the loader honours env on top of file, and the remaining fields come
/// from compiled defaults. This is the core precedence guarantee.
#[test]
fn env_overrides_file_value() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
[api]
port = 9100

[alerts]
temp_warn_c = 70
"#,
    )
    .unwrap();

    unsafe {
        std::env::set_var("ALL_SMI_API_PORT", "9200");
    }
    let outcome = config_file::load(Some(&path)).expect("must load");
    assert_eq!(outcome.settings.api.port, 9200, "env must override file");
    // File value preserved for fields env didn't touch.
    assert_eq!(outcome.settings.alerts.temp_warn_c, 70);
    unsafe {
        std::env::remove_var("ALL_SMI_API_PORT");
    }
}

/// Case 2: file > default. With no env set the file wins over compiled
/// defaults.
#[test]
fn file_overrides_default_when_no_env() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[api]\nport = 9500\n").unwrap();

    let outcome = config_file::load(Some(&path)).expect("must load");
    assert_eq!(outcome.settings.api.port, 9500);
    // Untouched field returns compiled default.
    assert_eq!(outcome.settings.api.interval_secs, 3);
}

/// Case 3: default when no file and no env. No explicit path, no env
/// set — the only guaranteed outcome is that the loader does not crash
/// and returns a valid Settings.
#[test]
fn defaults_apply_when_no_file_no_env() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let outcome = config_file::load(None).expect("must not crash");
    // The compiled default is 9090. If a config file happens to exist
    // on the host (e.g., the dev's own config), we can still assert
    // the port is within a reasonable range to catch wild misreads.
    assert!(
        (1..=u16::MAX).contains(&outcome.settings.api.port),
        "loaded port {} looks wrong",
        outcome.settings.api.port
    );
}

/// Malformed TOML must produce a clear `Parse` error, not silently
/// apply partial values.
#[test]
fn malformed_toml_is_clean_error() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "this is = not valid [[[ toml\n[api]\nport = 9090").unwrap();
    let result = config_file::load(Some(&path));
    assert!(
        matches!(result, Err(ConfigError::Parse(_))),
        "expected ConfigError::Parse, got {result:?}"
    );
}

/// Unknown keys survive normal `load` and are retained in
/// `settings.unknown_keys` so `config print` can warn. `validate`
/// without `--strict` accepts them for forward compatibility.
#[test]
fn unknown_keys_preserved_in_settings() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "future_feature = true\n[api]\nunknown_sub = 42\nport = 9090\n",
    )
    .unwrap();
    let outcome = config_file::load(Some(&path)).expect("must load");
    assert!(
        outcome
            .settings
            .unknown_keys
            .contains(&"future_feature".to_string())
    );
    assert!(
        outcome
            .settings
            .unknown_keys
            .contains(&"api.unknown_sub".to_string())
    );
    // validate without strict accepts them.
    let valid = config_file::validate_file(&path, false);
    assert!(valid.is_ok(), "validate without strict must accept");
}

/// `validate --strict` rejects unknown keys with UnknownKey error.
#[test]
fn validate_strict_rejects_unknown() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "mystery = 1\n[api]\nport = 9090\n").unwrap();
    let result = config_file::validate_file(&path, true);
    assert!(
        matches!(result, Err(ConfigError::UnknownKey(_))),
        "strict must reject, got {result:?}"
    );
}

/// Schema version 2 (not yet supported) must produce a clean error.
#[test]
fn future_schema_version_rejected() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "schema_version = 2\n").unwrap();
    let result = config_file::load(Some(&path));
    assert!(
        matches!(
            result,
            Err(ConfigError::SchemaVersion {
                found: 2,
                supported: 1
            })
        ),
        "expected SchemaVersion error, got {result:?}"
    );
}

/// Backward compat: the legacy `ALL_SMI_ENERGY_PRICE` env var still
/// drives `energy.price_per_kwh`.
#[test]
fn legacy_energy_price_env_backcompat() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    unsafe {
        std::env::set_var("ALL_SMI_ENERGY_PRICE", "0.42");
    }
    let outcome = config_file::load(None).expect("must load");
    assert!((outcome.settings.energy.price_per_kwh - 0.42).abs() < 1e-9);
    unsafe {
        std::env::remove_var("ALL_SMI_ENERGY_PRICE");
    }
}

/// Backward compat: legacy `ALL_SMI_ALERT_TEMP` still sets temp_warn_c.
#[test]
fn legacy_alert_temp_env_backcompat() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    unsafe {
        std::env::set_var("ALL_SMI_ALERT_TEMP", "68");
    }
    let outcome = config_file::load(None).expect("must load");
    assert_eq!(outcome.settings.alerts.temp_warn_c, 68);
    // Auto-bumped crit per the original alias contract.
    assert!(outcome.settings.alerts.temp_crit_c >= 73);
    unsafe {
        std::env::remove_var("ALL_SMI_ALERT_TEMP");
    }
}

/// Canonical `ALL_SMI_ALERTS_TEMP_WARN_C` wins over legacy
/// `ALL_SMI_ALERT_TEMP` when both are set. Mirrors the energy pattern;
/// the reverse ordering (legacy wins) was the prior release's accidental
/// behaviour and contradicts the documented canonical naming.
#[test]
fn canonical_alerts_env_beats_legacy() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    unsafe {
        std::env::set_var("ALL_SMI_ALERT_TEMP", "60");
        std::env::set_var("ALL_SMI_ALERTS_TEMP_WARN_C", "75");
    }
    let outcome = config_file::load(None).expect("must load");
    assert_eq!(
        outcome.settings.alerts.temp_warn_c, 75,
        "canonical ALL_SMI_ALERTS_TEMP_WARN_C must override legacy ALL_SMI_ALERT_TEMP"
    );
    unsafe {
        std::env::remove_var("ALL_SMI_ALERT_TEMP");
        std::env::remove_var("ALL_SMI_ALERTS_TEMP_WARN_C");
    }
}

/// Canonical `ALL_SMI_ENERGY_PRICE_PER_KWH` wins over legacy
/// `ALL_SMI_ENERGY_PRICE` when both are set.
#[test]
fn canonical_energy_env_beats_legacy() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    unsafe {
        std::env::set_var("ALL_SMI_ENERGY_PRICE", "0.10");
        std::env::set_var("ALL_SMI_ENERGY_PRICE_PER_KWH", "0.50");
    }
    let outcome = config_file::load(None).expect("must load");
    assert!((outcome.settings.energy.price_per_kwh - 0.50).abs() < 1e-9);
    unsafe {
        std::env::remove_var("ALL_SMI_ENERGY_PRICE");
        std::env::remove_var("ALL_SMI_ENERGY_PRICE_PER_KWH");
    }
}

/// Webhook URL must be loaded verbatim by the loader — redaction is a
/// render-time concern tested separately in the `config_cmd` renderer.
#[test]
fn webhook_url_loaded_verbatim() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[alerts]\nwebhook_url = \"https://hooks.example/bot-secret\"\n",
    )
    .unwrap();
    let outcome = config_file::load(Some(&path)).expect("must load");
    assert_eq!(
        outcome.settings.alerts.webhook_url,
        "https://hooks.example/bot-secret"
    );
}

/// Oversized config files produce a clean `Io` error with an
/// `InvalidData` kind, rather than OOM-ing the process on startup.
/// Exercises the 1-MiB cap added to the loader as DoS mitigation.
#[test]
fn oversized_config_file_rejected_cleanly() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    // Build a 2 MiB blob of TOML comments — syntactically valid TOML
    // but over the cap. Comments are cheap to generate and the parser
    // does not reject them on the byte budget alone, so this exercises
    // the size gate rather than the parse gate.
    let padding = "# a".repeat(700_000); // ~2.1 MiB
    let contents = format!("schema_version = 1\n{padding}\n[api]\nport = 9090\n");
    std::fs::write(&path, contents).unwrap();

    let result = config_file::load(Some(&path));
    match result {
        Err(ConfigError::Io { source, .. }) => {
            assert_eq!(
                source.kind(),
                std::io::ErrorKind::InvalidData,
                "oversized config must surface as InvalidData IO, got {source:?}"
            );
        }
        other => panic!("expected ConfigError::Io{{InvalidData}}, got {other:?}"),
    }
}

/// A whitespace-only `energy.wal_path` or `record.output_dir` in the TOML
/// must be treated as "not set" — storing the raw whitespace-only string
/// would produce a nonsensical path like `"   /energy-wal.bin"`. The loader
/// must trim and reject such values, leaving the field `None` so the platform
/// cache helper fills it at resolve time. This matches the behaviour of the
/// env-var layer (`apply_env_record` already calls `trim().is_empty()`).
#[test]
fn whitespace_only_wal_path_and_output_dir_treated_as_unset() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[energy]\nwal_path = \"   \"\n[record]\noutput_dir = \"   \"\n",
    )
    .unwrap();
    let outcome = config_file::load(Some(&path)).expect("must load");
    assert_eq!(
        outcome.settings.energy.wal_path, None,
        "whitespace-only wal_path must be treated as unset (None)"
    );
    assert_eq!(
        outcome.settings.record.output_dir, None,
        "whitespace-only output_dir must be treated as unset (None)"
    );
}

/// `~` expansion is done by per-feature consumers (energy WAL,
/// hostfile, etc.) — the loader stores paths verbatim so downstream
/// code can decide when to expand.
#[test]
fn tilde_paths_stored_verbatim_by_loader() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[view]\nhostfile = \"~/all-smi-hosts.csv\"\n[energy]\nwal_path = \"~/my-wal.bin\"\n",
    )
    .unwrap();
    let outcome = config_file::load(Some(&path)).expect("must load");
    assert_eq!(
        outcome.settings.view.hostfile.as_deref(),
        Some("~/all-smi-hosts.csv"),
        "loader preserves leading tilde verbatim"
    );
    assert_eq!(
        outcome.settings.energy.wal_path.as_deref(),
        Some("~/my-wal.bin"),
        "loader preserves leading tilde verbatim"
    );
}

/// The process scope and command settings resolve default < file < env < CLI
/// (issue #566).
#[test]
fn process_settings_resolve_from_every_source() {
    use all_smi::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};
    use clap::Parser;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    std::fs::write(&path, "[api]\nport = 9090\n").unwrap();
    let api = config_file::load(Some(&path)).unwrap().settings.api;
    assert_eq!(api.process_scope, ProcessScope::Gpu);
    assert_eq!(api.process_command, CommandPolicy::Full);

    std::fs::write(
        &path,
        "[api]\nprocess_scope = \"all\"\nprocess_command = \"omit\"\n",
    )
    .unwrap();
    let settings = config_file::load(Some(&path)).unwrap().settings;
    assert_eq!(settings.api.process_scope, ProcessScope::All);
    assert_eq!(settings.api.process_command, CommandPolicy::Omit);
    assert!(settings.unknown_keys.is_empty());
    assert!(config_file::validate_file(&path, true).is_ok());

    unsafe {
        std::env::set_var("ALL_SMI_API_PROCESS_SCOPE", "gpu");
        std::env::set_var("ALL_SMI_API_PROCESS_COMMAND", "argv0");
    }
    let api = config_file::load(Some(&path)).unwrap().settings.api;
    assert_eq!(api.process_scope, ProcessScope::Gpu);
    assert_eq!(api.process_command, CommandPolicy::Argv0);

    // An empty variable is not a value.
    unsafe {
        std::env::set_var("ALL_SMI_API_PROCESS_SCOPE", "");
        std::env::set_var("ALL_SMI_API_PROCESS_COMMAND", "");
    }
    let api = config_file::load(Some(&path)).unwrap().settings.api;
    assert_eq!(api.process_scope, ProcessScope::All);
    clear_all_env();

    let cli = all_smi::cli::Cli::try_parse_from([
        "all-smi",
        "api",
        "--processes",
        "--process-scope",
        "all",
        "--process-command",
        "argv0",
    ])
    .unwrap();
    let Some(all_smi::cli::Commands::Api(args)) = cli.command else {
        panic!("expected the api subcommand");
    };
    assert_eq!(
        args.process_policy(),
        ProcessPolicy {
            enabled: true,
            scope: ProcessScope::All,
            command: CommandPolicy::Argv0,
        }
    );
}

/// An unknown value is an error in every source rather than a silent return
/// to a default that may export more.
#[test]
fn unknown_process_settings_are_rejected() {
    use clap::Parser;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");

    for (key, var, flag) in [
        (
            "process_scope",
            "ALL_SMI_API_PROCESS_SCOPE",
            "--process-scope",
        ),
        (
            "process_command",
            "ALL_SMI_API_PROCESS_COMMAND",
            "--process-command",
        ),
    ] {
        std::fs::write(&path, format!("[api]\n{key} = \"bogus\"\n")).unwrap();
        for result in [
            config_file::load(Some(&path)).map(|_| ()),
            config_file::validate_file(&path, false).map(|_| ()),
        ] {
            let error = result.unwrap_err();
            assert!(matches!(error, ConfigError::Semantic(_)), "{error}");
            assert!(error.to_string().contains(key), "{error}");
        }

        std::fs::write(&path, "[api]\n").unwrap();
        unsafe {
            std::env::set_var(var, "bogus");
        }
        let error = config_file::load(Some(&path)).map(|_| ()).unwrap_err();
        assert!(matches!(error, ConfigError::Env(_)), "{error}");
        assert!(
            error
                .to_string()
                .starts_with(&format!("environment variable {var} must be")),
            "{error}"
        );
        clear_all_env();

        assert!(all_smi::cli::Cli::try_parse_from(["all-smi", "api", flag, "bogus"]).is_err());
    }
}

/// `ApiArgs::merge_settings` fills what the command line left out and keeps
/// what it set, over both the environment and the file (issue #566).
#[test]
fn api_options_on_the_command_line_win_over_env_and_file() {
    use all_smi::cli::{ApiArgs, Cli, Commands};
    use all_smi::device::process_list::{CommandPolicy, ProcessPolicy, ProcessScope};
    use clap::Parser;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "[api]\nport = 9100\ninterval_secs = 7\nprocesses = true\nprocess_command = \"omit\"\n",
    )
    .unwrap();
    unsafe {
        std::env::set_var("ALL_SMI_API_PROCESS_SCOPE", "all");
    }
    let settings = config_file::load(Some(&path)).unwrap().settings;
    clear_all_env();

    let mut args = ApiArgs::empty();
    args.merge_settings(&settings);
    assert_eq!((args.port, args.interval), (Some(9100), Some(7)));
    assert_eq!(
        args.process_policy(),
        ProcessPolicy {
            enabled: true,
            scope: ProcessScope::All,
            command: CommandPolicy::Omit,
        }
    );

    let cli = Cli::try_parse_from([
        "all-smi",
        "api",
        "--port",
        "9200",
        "--processes=false",
        "--process-scope",
        "gpu",
        "--process-command",
        "full",
    ])
    .unwrap();
    let Some(Commands::Api(mut args)) = cli.command else {
        panic!("expected the api subcommand");
    };
    args.merge_settings(&settings);
    assert_eq!((args.port, args.interval), (Some(9200), Some(7)));
    assert_eq!(args.process_policy(), ProcessPolicy::default());
}

/// The listen address resolves default < file < env < CLI (issue #563).
#[test]
fn the_bind_address_resolves_from_every_source() {
    use all_smi::cli::{Cli, Commands};
    use clap::Parser;
    use std::net::IpAddr;

    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    // What `all-smi api [--bind ADDR]` listens on.
    let resolve = |bind: Option<&str>| -> IpAddr {
        let arguments = ["all-smi", "api"].into_iter();
        let bind = bind.into_iter().flat_map(|address| ["--bind", address]);
        let cli = Cli::try_parse_from(arguments.chain(bind)).unwrap();
        let Some(Commands::Api(mut args)) = cli.command else {
            panic!("expected the api subcommand");
        };
        args.merge_settings(&config_file::load(Some(&path)).unwrap().settings);
        args.bind.unwrap()
    };
    let address = |value: &str| value.parse::<IpAddr>().unwrap();

    std::fs::write(&path, "[api]\n").unwrap();
    assert_eq!(resolve(None), address("0.0.0.0"));
    std::fs::write(&path, "[api]\nbind = \"127.0.0.2\"\n").unwrap();
    assert_eq!(resolve(None), address("127.0.0.2"));
    unsafe {
        std::env::set_var("ALL_SMI_API_BIND", "::1");
    }
    assert_eq!(resolve(None), address("::1"));
    assert_eq!(resolve(Some("127.0.0.1")), address("127.0.0.1"));
    // An empty variable is not a value.
    unsafe {
        std::env::set_var("ALL_SMI_API_BIND", "");
    }
    assert_eq!(resolve(None), address("127.0.0.2"));
    clear_all_env();
    assert!(config_file::validate_file(&path, true).is_ok());
}

/// Falling back to the default would listen on more than was asked for.
#[test]
fn an_invalid_bind_address_stops_all_smi() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let run = |config: &str, variable: Option<&str>, arguments: &[&str]| {
        std::fs::write(&path, config).unwrap();
        let mut command = new_command(env!("CARGO_BIN_EXE_all-smi"));
        command
            .args(["--config", path.to_str().unwrap(), "api"])
            .args(arguments)
            // Nothing may touch the state of the user who runs the tests.
            .env("HOME", dir.path())
            .env("XDG_CACHE_HOME", dir.path())
            .env("XDG_CONFIG_HOME", dir.path());
        if let Some(value) = variable {
            command.env("ALL_SMI_API_BIND", value);
        }
        command.output().unwrap()
    };
    for output in [
        run("[api]\nbind = \"localhost\"\n", None, &[]),
        run("", Some("localhost"), &[]),
        run("", None, &["--bind", "localhost"]),
    ] {
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{stderr}");
        assert!(stderr.contains("localhost"), "{stderr}");
    }
}

/// These keys look like settings. Ignoring them would leave the API open to
/// everyone although the file seems to restrict it.
#[test]
fn a_token_or_host_list_in_the_config_file_is_an_error() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let token = ["auth_token_file", "ALL_SMI_API_AUTH_TOKEN"].as_slice();
    let hosts = ["ALL_SMI_API_ALLOWED_HOSTS"].as_slice();
    for (config, named) in [
        ("[api]\nauth_token = \"example-value\"\n", token),
        ("[api]\nauth_token = 12345\n", token),
        ("[api]\nallowed_hosts = [\"example-value\"]\n", hosts),
        // Not even TOML, and the parser quotes the line it stops at.
        ("[api]\nauth_token = example-value\n", &["line 2"]),
    ] {
        std::fs::write(&path, config).unwrap();
        let validated = new_command(env!("CARGO_BIN_EXE_all-smi"))
            .args(["config", "validate", path.to_str().unwrap()])
            .output()
            .unwrap();
        assert_eq!(validated.status.code(), Some(2), "{config}");
        for error in [
            config_file::load(Some(&path)).unwrap_err().to_string(),
            String::from_utf8_lossy(&validated.stderr).into_owned(),
        ] {
            for name in named {
                assert!(error.contains(name), "{error}");
            }
            assert!(!error.contains("example-value"), "{error}");
            assert!(!error.contains("12345"), "{error}");
        }
    }
}

/// An empty path from the environment has to reach the API server, which
/// refuses it. Dropping it here would start the server without a token.
#[test]
fn the_token_file_resolves_from_file_and_env() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    clear_all_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let resolve = || config_file::load(Some(&path)).unwrap().settings;
    std::fs::write(&path, "").unwrap();
    assert_eq!(resolve().api.auth_token_file, None);
    std::fs::write(&path, "[api]\nauth_token_file = \"/from/file\"\n").unwrap();
    assert!(resolve().unknown_keys.is_empty());
    assert_eq!(resolve().api.auth_token_file.as_deref(), Some("/from/file"));
    for value in ["/from/env", ""] {
        unsafe {
            std::env::set_var("ALL_SMI_API_AUTH_TOKEN_FILE", value);
        }
        assert_eq!(resolve().api.auth_token_file.as_deref(), Some(value));
    }
    clear_all_env();
}

#[cfg(unix)]
#[test]
fn the_socket_setting_fills_only_an_absent_option() {
    use all_smi::cli::ApiArgs;
    use all_smi::common::config_file::{Settings, SocketSetting};

    for (setting, expected) in [
        (SocketSetting::Unset, None),
        (SocketSetting::Bool(false), None),
        (SocketSetting::Bool(true), Some("")),
        (
            SocketSetting::Path("/run/x.sock".into()),
            Some("/run/x.sock"),
        ),
    ] {
        let mut settings = Settings::default();
        settings.api.socket = setting;
        let mut args = ApiArgs::empty();
        args.merge_settings(&settings);
        assert_eq!(args.socket.as_deref(), expected);

        args.socket = Some("/cli.sock".to_string());
        args.merge_settings(&settings);
        assert_eq!(args.socket.as_deref(), Some("/cli.sock"));
    }
}

/// Issue #572: an interval of 0 or far above an hour is brought into range,
/// with one warning that names where it came from.
#[test]
fn intervals_out_of_range_are_clamped_from_every_source() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let resolved = |settings: &config_file::Settings| {
        [
            settings.local.interval_secs,
            settings.view.interval_secs,
            Some(settings.api.interval_secs),
        ]
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    for (value, expected) in [("0", 1), ("999999", 3600)] {
        clear_all_env();
        let sections = ["local", "view", "api"];
        let toml: String = sections
            .iter()
            .map(|section| format!("[{section}]\ninterval_secs = {value}\n"))
            .collect();
        std::fs::write(&path, toml).unwrap();
        let outcome = config_file::load(Some(&path)).expect("must load");
        assert_eq!(resolved(&outcome.settings), [Some(expected); 3]);
        for section in sections {
            let named = format!("{section}.interval_secs: {value} ");
            let count = outcome.warnings.iter().filter(|w| w.starts_with(&named));
            assert_eq!(count.count(), 1, "{named}: {:?}", outcome.warnings);
        }
        let validated = config_file::validate_file_with_warnings(&path, true).unwrap();
        assert_eq!(validated.warnings.len(), 3, "{:?}", validated.warnings);

        std::fs::write(&path, "").unwrap();
        for section in ["LOCAL", "VIEW", "API"] {
            unsafe {
                std::env::set_var(format!("ALL_SMI_{section}_INTERVAL_SECS"), value);
            }
        }
        let outcome = config_file::load(Some(&path)).expect("must load");
        clear_all_env();
        assert_eq!(resolved(&outcome.settings), [Some(expected); 3]);
        assert_eq!(outcome.warnings.len(), 3, "{:?}", outcome.warnings);
        for section in ["LOCAL", "VIEW", "API"] {
            let named = format!("env ALL_SMI_{section}_INTERVAL_SECS: {value} ");
            assert!(
                outcome.warnings.iter().any(|w| w.starts_with(&named)),
                "{named}: {:?}",
                outcome.warnings
            );
        }
    }
}
