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

//! Unit tests for `common::config_file`. Kept in a sibling file so the
//! implementation stays under the 500-line soft limit.

use super::*;

fn clear_env() {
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
        "ALL_SMI_ALERTS_POWER_CRIT_W",
        "ALL_SMI_ALERT_TEMP",
        "ALL_SMI_ALERT_UTIL_LOW_MINS",
        "ALL_SMI_ENERGY_PRICE",
        "ALL_SMI_ENERGY_PRICE_PER_KWH",
        "ALL_SMI_ENERGY_CURRENCY",
        "ALL_SMI_ENERGY_NO_COST",
        "ALL_SMI_ENERGY_SHOW_COST",
        "ALL_SMI_ENERGY_WAL_PATH",
        "ALL_SMI_ENERGY_NO_WAL",
        "ALL_SMI_ENERGY_WAL_ENABLED",
        "ALL_SMI_ENERGY_GAP_SECONDS",
        "ALL_SMI_ENERGY_GAP_INTERPOLATE_SECONDS",
        "ALL_SMI_DISPLAY_COLOR_SCHEME",
        "ALL_SMI_DISPLAY_GAUGE_STYLE",
        "ALL_SMI_DISPLAY_SHOW_LED_GRID",
        "ALL_SMI_RECORD_OUTPUT_DIR",
        "ALL_SMI_RECORD_COMPRESS",
        "ALL_SMI_SNAPSHOT_DEFAULT_FORMAT",
        "ALL_SMI_SNAPSHOT_DEFAULT_PRETTY",
    ];
    unsafe {
        for k in keys {
            std::env::remove_var(k);
        }
    }
}

#[test]
fn settings_default_has_expected_values() {
    let s = Settings::default();
    assert_eq!(s.api.port, 9090);
    assert_eq!(s.api.interval_secs, 3);
    assert!(!s.api.processes);
    assert_eq!(s.general.default_mode, "local");
    assert_eq!(s.general.theme, "auto");
    assert_eq!(s.general.locale, "en");
    assert_eq!(s.display.color_scheme, "default");
    assert_eq!(s.snapshot.default_format, "json");
    assert!(s.snapshot.default_pretty);
}

#[test]
fn parse_toml_accepts_valid_schema() {
    let toml_str = r#"
schema_version = 1

[api]
port = 9091
processes = true

[alerts]
temp_warn_c = 75
temp_crit_c = 95
"#;
    let (raw, unknown) = parse_toml(toml_str).expect("valid toml must parse");
    assert_eq!(raw.schema_version, Some(1));
    assert_eq!(raw.api.as_ref().and_then(|a| a.port), Some(9091));
    assert_eq!(raw.alerts.as_ref().and_then(|a| a.temp_warn_c), Some(75));
    assert!(
        unknown.is_empty(),
        "no unknown keys in a valid doc, got: {unknown:?}"
    );
}

#[test]
fn parse_toml_reports_unknown_top_level_keys() {
    let toml_str = r#"
schema_version = 1
future_feature = "whatever"

[api]
port = 9091
"#;
    let (_raw, unknown) = parse_toml(toml_str).expect("must parse");
    assert!(unknown.iter().any(|k| k == "future_feature"));
}

#[test]
fn parse_toml_reports_unknown_section_subkeys() {
    let toml_str = r#"
[api]
port = 9091
mystery_key = 42
"#;
    let (_raw, unknown) = parse_toml(toml_str).expect("must parse");
    assert!(
        unknown.iter().any(|k| k == "api.mystery_key"),
        "unknown keys: {unknown:?}"
    );
}

#[test]
fn parse_toml_fails_on_invalid_syntax() {
    let bad = "this is [ not valid toml";
    let result = parse_toml(bad);
    assert!(
        matches!(result, Err(ConfigError::Parse(_))),
        "got {result:?}"
    );
}

#[test]
fn load_with_missing_path_returns_error() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let path = std::path::Path::new("/nonexistent/all-smi/fake-test-config.toml");
    let result = load(Some(path));
    assert!(
        matches!(result, Err(ConfigError::Io { .. })),
        "explicit missing path must fail, got {result:?}"
    );
}

#[test]
fn load_without_path_uses_defaults_when_no_file() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    // We pass `None` to `load`. If no candidate file exists we get
    // compiled defaults; if one happens to exist on the test host we
    // still get a valid outcome (just not the exact default).
    let outcome = load(None).expect("load without explicit must succeed");
    // The loader never crashes even if no file is present. That is
    // the only guarantee this test can make without a filesystem
    // fixture because candidate_config_paths is host-dependent.
    assert!(outcome.settings.api.port >= 1);
}

#[test]
fn load_with_explicit_file_applies_values() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        r#"
schema_version = 1

[api]
port = 9191
processes = true
interval_secs = 7

[alerts]
temp_warn_c = 70
temp_crit_c = 95
util_idle_warn_mins = 20

[energy]
price_per_kwh = 0.18
currency = "EUR"
"#,
    )
    .unwrap();

    let outcome = load(Some(&path)).expect("must load");
    let s = outcome.settings;
    assert_eq!(s.api.port, 9191);
    assert!(s.api.processes);
    assert_eq!(s.api.interval_secs, 7);
    assert_eq!(s.alerts.temp_warn_c, 70);
    assert_eq!(s.alerts.temp_crit_c, 95);
    assert_eq!(s.alerts.util_idle_warn_mins, 20);
    assert!((s.energy.price_per_kwh - 0.18).abs() < 1e-9);
    assert_eq!(s.energy.currency, "EUR");
    assert_eq!(s.source_path.as_ref(), Some(&path));
}

#[test]
fn schema_version_mismatch_rejected() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "schema_version = 2\n").unwrap();
    let result = load(Some(&path));
    assert!(
        matches!(
            result,
            Err(ConfigError::SchemaVersion {
                found: 2,
                supported: 1
            })
        ),
        "schema_version=2 must be rejected, got {result:?}"
    );
}

#[test]
fn semantic_error_on_invalid_theme() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[general]\ntheme = \"rainbow\"\n").unwrap();
    let result = load(Some(&path));
    assert!(
        matches!(result, Err(ConfigError::Semantic(_))),
        "invalid theme must fail, got {result:?}"
    );
}

#[test]
fn semantic_error_on_negative_price() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[energy]\nprice_per_kwh = -5.0\n").unwrap();
    let result = load(Some(&path));
    assert!(matches!(result, Err(ConfigError::Semantic(_))));
}

#[test]
fn validate_file_strict_rejects_unknown() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "future_field = true\n[api]\nport = 9090\n").unwrap();
    let strict = validate_file(&path, true);
    assert!(matches!(strict, Err(ConfigError::UnknownKey(_))));
    let lenient = validate_file(&path, false);
    assert!(lenient.is_ok(), "non-strict must accept unknown keys");
}

#[test]
fn env_override_wins_over_file() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[api]\nport = 9090\n").unwrap();
    unsafe {
        std::env::set_var("ALL_SMI_API_PORT", "9191");
    }
    let outcome = load(Some(&path)).expect("must load");
    assert_eq!(
        outcome.settings.api.port, 9191,
        "env var must override file value"
    );
    unsafe {
        std::env::remove_var("ALL_SMI_API_PORT");
    }
}

#[test]
fn legacy_alert_env_alias_still_works() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    unsafe {
        std::env::set_var("ALL_SMI_ALERT_TEMP", "77");
        std::env::set_var("ALL_SMI_ALERT_UTIL_LOW_MINS", "25");
    }
    let outcome = load(None).expect("must load");
    assert_eq!(outcome.settings.alerts.temp_warn_c, 77);
    assert_eq!(outcome.settings.alerts.util_idle_warn_mins, 25);
    // Auto-bumped crit: preserved backward-compat semantics.
    assert!(outcome.settings.alerts.temp_crit_c >= outcome.settings.alerts.temp_warn_c + 5);
    unsafe {
        std::env::remove_var("ALL_SMI_ALERT_TEMP");
        std::env::remove_var("ALL_SMI_ALERT_UTIL_LOW_MINS");
    }
}

#[test]
fn legacy_energy_env_alias_still_works() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    unsafe {
        std::env::set_var("ALL_SMI_ENERGY_PRICE", "0.25");
        std::env::set_var("ALL_SMI_ENERGY_CURRENCY", "KRW");
    }
    let outcome = load(None).expect("must load");
    assert!((outcome.settings.energy.price_per_kwh - 0.25).abs() < 1e-9);
    assert_eq!(outcome.settings.energy.currency, "KRW");
    unsafe {
        std::env::remove_var("ALL_SMI_ENERGY_PRICE");
        std::env::remove_var("ALL_SMI_ENERGY_CURRENCY");
    }
}

#[test]
fn canonical_energy_env_wins_over_legacy() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    unsafe {
        std::env::set_var("ALL_SMI_ENERGY_PRICE", "0.10"); // legacy
        std::env::set_var("ALL_SMI_ENERGY_PRICE_PER_KWH", "0.30"); // canonical
    }
    let outcome = load(None).expect("must load");
    assert!((outcome.settings.energy.price_per_kwh - 0.30).abs() < 1e-9);
    unsafe {
        std::env::remove_var("ALL_SMI_ENERGY_PRICE");
        std::env::remove_var("ALL_SMI_ENERGY_PRICE_PER_KWH");
    }
}

#[test]
fn unknown_keys_captured_in_settings() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(
        &path,
        "mystery_top = 1\n[api]\nport = 9090\nmystery_sub = 2\n",
    )
    .unwrap();
    let outcome = load(Some(&path)).expect("must load");
    assert!(
        outcome
            .settings
            .unknown_keys
            .iter()
            .any(|k| k == "mystery_top")
    );
    assert!(
        outcome
            .settings
            .unknown_keys
            .iter()
            .any(|k| k == "api.mystery_sub")
    );
}

#[test]
fn api_socket_as_bool_and_path() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[api]\nsocket = true\n").unwrap();
    let outcome = load(Some(&path)).expect("must load");
    assert!(matches!(
        outcome.settings.api.socket,
        SocketSetting::Bool(true)
    ));

    std::fs::write(&path, "[api]\nsocket = \"/tmp/test.sock\"\n").unwrap();
    let outcome = load(Some(&path)).expect("must load");
    match &outcome.settings.api.socket {
        SocketSetting::Path(p) => assert_eq!(p, "/tmp/test.sock"),
        other => panic!("expected Path, got {other:?}"),
    }
}

#[test]
fn malformed_toml_returns_parse_error() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "this is not = valid = toml\n[[[").unwrap();
    let result = load(Some(&path));
    assert!(
        matches!(result, Err(ConfigError::Parse(_))),
        "malformed TOML must return ConfigError::Parse, got {result:?}"
    );
}

#[test]
fn load_with_skips_untrusted_candidates_and_warns() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();
    // `trust` gets resolved paths, and macOS has its temporary directory
    // behind a link.
    let tmp = tmp.path().canonicalize().unwrap();
    let missing = tmp.join("missing.toml");
    let rejected = tmp.join("rejected.toml");
    let accepted = tmp.join("accepted.toml");
    std::fs::write(&rejected, "[api]\nport = 19191\n").unwrap();
    std::fs::write(&accepted, "[api]\nport = 19292\n").unwrap();
    let trust = |path: &Path| {
        assert_ne!(path, missing, "only existing candidates are checked");
        if path == rejected {
            Err("not yours".to_string())
        } else {
            Ok(())
        }
    };
    let expected = format!(
        "{IGNORED_CANDIDATE_PREFIX}{}: not yours",
        rejected.display()
    );

    // The search goes on to the next candidate.
    let candidates = vec![missing.clone(), rejected.clone(), accepted.clone()];
    let outcome = load_from(None, candidates, &trust).unwrap();
    assert_eq!(outcome.settings.api.port, 19292);
    assert_eq!(outcome.settings.source_path, Some(accepted));
    assert_eq!(outcome.warnings, std::slice::from_ref(&expected));

    // With nothing left, the defaults apply.
    let outcome = load_from(None, vec![missing.clone(), rejected.clone()], &trust).unwrap();
    assert_eq!(outcome.settings.api.port, Settings::default().api.port);
    assert_eq!(outcome.settings.source_path, None);
    assert_eq!(outcome.warnings, [expected]);
}

/// Someone who can change a link above the file must not be able to swap the
/// file between the check and the read.
#[cfg(unix)]
#[test]
fn the_file_that_was_checked_is_the_one_that_is_read() {
    use std::os::unix::fs::symlink;
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    for (dir, port) in [("checked", 19191), ("swapped", 19292)] {
        std::fs::create_dir(base.join(dir)).unwrap();
        let text = format!("[api]\nport = {port}\n");
        std::fs::write(base.join(dir).join("config.toml"), text).unwrap();
    }
    let link = base.join("link");
    symlink(base.join("checked"), &link).unwrap();
    let candidate = link.join("config.toml");

    let outcome = load_from(None, vec![candidate.clone()], &|path| {
        assert_eq!(path, base.join("checked").join("config.toml"));
        std::fs::remove_file(&link).unwrap();
        symlink(base.join("swapped"), &link).unwrap();
        Ok(())
    })
    .unwrap();

    assert_eq!(outcome.settings.api.port, 19191);
    assert_eq!(outcome.settings.source_path, Some(candidate));
}

#[test]
fn load_with_never_filters_an_explicit_path() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("explicit.toml");
    std::fs::write(&path, "[api]\nport = 19191\n").unwrap();

    let outcome = load_with(Some(&path), &|_| Err("rejected".to_string())).unwrap();

    assert_eq!(outcome.settings.api.port, 19191);
    assert_eq!(outcome.settings.source_path, Some(path));
    assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
}

#[test]
fn an_unreadable_file_is_told_apart_from_one_that_vanished() {
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();

    // Not UTF-8, so it exists but cannot be read as a config.
    let unreadable = tmp.path().join("unreadable.toml");
    std::fs::write(&unreadable, [0xff, 0xfe]).unwrap();
    let outcome = load_from(None, vec![unreadable], &|_| Ok(())).unwrap();
    assert_eq!(outcome.settings.source_path, None);
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].starts_with(UNREADABLE_PREFIX));

    let vanishing = tmp.path().join("vanishing.toml");
    std::fs::write(&vanishing, "").unwrap();
    let outcome = load_from(None, vec![vanishing], &|path| {
        std::fs::remove_file(path).map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(outcome.settings.source_path, None);
    assert_eq!(outcome.warnings.len(), 1);
    assert!(outcome.warnings[0].contains("disappeared"));
}

/// Issue #563: the settings of such a file are missing, so the API server has
/// to know about it.
#[cfg(unix)]
#[test]
fn a_discovered_file_that_cannot_be_read_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("config.toml");
    std::fs::write(&file, "[api]\nbind = \"127.0.0.1\"\n").unwrap();
    let load = |path: &Path| {
        load_from(None, vec![path.to_path_buf()], &|_| Ok(()))
            .unwrap()
            .settings
    };
    assert_eq!(load(&file).unreadable_file, None);

    let link = tmp.path().join("link.toml");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let unreadable = load(&link).unreadable_file.expect("a symlink is refused");
    assert_eq!(unreadable.path, link);
    assert!(unreadable.reason.contains("symlink"), "{unreadable:?}");

    if crate::utils::path_trust::running_as_root() {
        return;
    }
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable = load(&file).unreadable_file.expect("no read permission");
    assert_eq!(unreadable.path, file);
}

/// A sandboxed service cannot look into the home directory. That is no reason
/// to stop, and the search goes on.
#[cfg(unix)]
#[test]
fn a_directory_that_cannot_be_searched_is_only_a_warning() {
    use std::os::unix::fs::PermissionsExt;
    if crate::utils::path_trust::running_as_root() {
        return;
    }
    let _guard = crate::common::test_env::lock_env();
    clear_env();
    let tmp = tempfile::tempdir().unwrap();
    let hidden = tmp.path().join("hidden");
    std::fs::create_dir(&hidden).unwrap();
    std::fs::write(hidden.join("config.toml"), "").unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o000)).unwrap();
    let dangling = tmp.path().join("dangling.toml");
    std::os::unix::fs::symlink(tmp.path().join("nowhere"), &dangling).unwrap();
    let next = tmp.path().join("next.toml");
    std::fs::write(&next, "[api]\nport = 19191\n").unwrap();

    let candidates = vec![hidden.join("config.toml"), dangling.clone(), next.clone()];
    let outcome = load_from(None, candidates, &|_| Ok(())).unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700)).unwrap();

    assert_eq!(outcome.settings.unreadable_file, None);
    assert_eq!(outcome.settings.source_path, Some(next));
    assert_eq!(outcome.warnings.len(), 2, "{:?}", outcome.warnings);
    for (warning, path) in outcome.warnings.iter().zip([&hidden, &dangling]) {
        assert!(warning.contains(path.to_str().unwrap()), "{warning}");
    }
}
