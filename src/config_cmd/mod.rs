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

//! Runtime glue for the `all-smi config` subcommand (issue #192).
//!
//! Entrypoints:
//! - [`run`] dispatches on [`ConfigAction`] and returns a process exit
//!   code (0 on success, 2 on validation failure, 1 on unexpected
//!   runtime error).
//!
//! Keeping the implementation out of `cli.rs` keeps the clap-facing
//! surface a pure data declaration and lets the main binary import the
//! action handlers without a long switch statement inline.

use std::path::{Path, PathBuf};

use all_smi::cli::{ConfigAction, ConfigPrintArgs, ConfigPrintFormat, ConfigValidateArgs};
use all_smi::common::config_file::{self, ConfigError, escape_printable};
use all_smi::common::paths;
use all_smi::common::secure_write;
use all_smi::utils::path_trust::running_as_root;

mod example;
mod path;
mod render;

pub use example::EXAMPLE_TOML;
pub use render::{render_json, render_toml};

/// Dispatch a `config` subcommand. Returns a process exit code.
pub fn run(explicit_config_path: Option<&Path>, action: &ConfigAction) -> i32 {
    match action {
        // `--config <path>` propagates to every sub-subcommand: `init`
        // writes there (instead of the platform-canonical path), and
        // `validate` treats it as the default target when the
        // positional argument is omitted. Without this thread the
        // global flag silently did nothing for `init`/`validate`,
        // contradicting its "global" clap attribute.
        ConfigAction::Init(args) => run_init(explicit_config_path, args.force),
        ConfigAction::Print(args) => run_print(explicit_config_path, args),
        ConfigAction::Validate(args) => run_validate(explicit_config_path, args),
        // `config path` is read-only and never writes to disk; it
        // honours `--config <path>` by reporting that override as the
        // active path. (Issue #213.)
        ConfigAction::Path(args) => path::run_path(explicit_config_path, args),
    }
}

/// `target` in its directory with links resolved, created if necessary. Fails
/// if another user controls the directory.
fn in_directory_of_root(target: &Path) -> std::io::Result<PathBuf> {
    let (Some(parent), Some(name)) = (target.parent(), target.file_name()) else {
        return Ok(target.to_path_buf());
    };
    // The loader follows a link here too. What it points to gets checked.
    let parent = parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf());
    Ok(secure_write::create_trusted_dir(&parent)?.join(name))
}

/// The macOS path has a space in it.
fn shell_quoted(path: &Path) -> String {
    let path = path.display().to_string();
    if path.contains(' ') {
        format!("\"{path}\"")
    } else {
        path
    }
}

fn run_init(explicit: Option<&Path>, force: bool) -> i32 {
    let Some(target) = explicit
        .map(Path::to_path_buf)
        .or_else(paths::default_config_path)
    else {
        eprintln!("error: could not determine a config directory for this platform");
        return 1;
    };

    // Root must not create files for whoever controls the directory. A path
    // given with `--config` is the operator's own choice.
    let target = if explicit.is_none() && running_as_root() {
        match in_directory_of_root(&target) {
            Ok(target) => target,
            Err(e) => {
                eprintln!("error: not creating a config at {}: {e}", target.display());
                if let Some(system) = paths::candidate_config_paths().last() {
                    eprintln!(
                        "hint: run `sudo -H all-smi config init` for root's own config, or pass \
                         `--config <path>`, for example `--config {}` for the machine-wide one",
                        shell_quoted(system)
                    );
                }
                return 1;
            }
        }
    } else {
        target
    };

    if let Err(e) = paths::ensure_parent_dir(&target) {
        eprintln!(
            "error: could not create config directory {}: {e}",
            target.parent().unwrap_or(Path::new("")).display()
        );
        return 1;
    }

    let already_exists = target.exists();
    if already_exists && !force {
        eprintln!(
            "error: config file already exists at {} — pass --force to overwrite",
            target.display()
        );
        return 1;
    }

    let result = if already_exists {
        // Force mode: atomic replace with hardening.
        secure_write::write_atomic_secure(&target, EXAMPLE_TOML.as_bytes())
    } else {
        // Fresh creation: refuse to follow symlinks, refuse to clobber.
        use std::io::Write;
        match secure_write::create_new_secure(&target) {
            Ok(mut f) => f
                .write_all(EXAMPLE_TOML.as_bytes())
                .and_then(|()| f.sync_all()),
            Err(e) => Err(e),
        }
    };

    match result {
        Ok(()) => {
            println!("wrote example config to {}", target.display());
            0
        }
        Err(e) => {
            eprintln!("error: failed to write config at {}: {e}", target.display());
            1
        }
    }
}

fn run_print(explicit: Option<&Path>, args: &ConfigPrintArgs) -> i32 {
    let outcome = match config_file::load(explicit) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("error: {e}");
            return exit_code_for(&e);
        }
    };

    // Surface load-time warnings so operators can see why their env
    // values got dropped, why a file failed the pre-parse, etc.
    for w in &outcome.warnings {
        eprintln!("warning: {w}");
    }
    // Unknown keys are already sanitised at parse time (see
    // `config_file::parse_toml` -> `escape_printable`), but re-apply
    // the escape defensively so a future code path that stores a raw
    // key into `unknown_keys` cannot regress the terminal-injection
    // guarantee.
    for k in &outcome.settings.unknown_keys {
        eprintln!(
            "warning: unknown config key `{}` (forward-compat — preserved)",
            escape_printable(k)
        );
    }

    let rendered = match args.format {
        ConfigPrintFormat::Toml => render_toml(&outcome.settings, args.show_secrets),
        ConfigPrintFormat::Json => render_json(&outcome.settings, args.show_secrets),
    };
    match rendered {
        Ok(s) => {
            print!("{s}");
            if !s.ends_with('\n') {
                println!();
            }
            0
        }
        Err(e) => {
            eprintln!("error: failed to render settings: {e}");
            1
        }
    }
}

fn run_validate(explicit: Option<&Path>, args: &ConfigValidateArgs) -> i32 {
    // Resolution order mirrors the operator's expectation for a
    // "global" `--config`: positional `validate <path>` wins first,
    // then the global `--config`, then the file the loader would use.
    let path: PathBuf = if let Some(p) = &args.path {
        p.clone()
    } else if let Some(p) = explicit {
        p.to_path_buf()
    } else if let Some(p) = paths::active_config_path() {
        for skipped in paths::candidate_config_paths() {
            if let Some(reason) = paths::ignored_config_reason(&skipped) {
                eprintln!(
                    "warning: {}{}: {reason}",
                    config_file::IGNORED_CANDIDATE_PREFIX,
                    skipped.display()
                );
            }
        }
        p
    } else {
        eprintln!("error: could not determine default config path; pass an explicit path");
        return 2;
    };

    if !path.exists() {
        eprintln!("error: config file not found at {}", path.display());
        return 2;
    }

    match config_file::validate_file_with_warnings(&path, args.strict) {
        Ok(outcome) => {
            for w in &outcome.warnings {
                eprintln!("warning: {w}");
            }
            let unknown_keys = &outcome.settings.unknown_keys;
            if !unknown_keys.is_empty() {
                eprintln!("warnings:");
                for k in unknown_keys {
                    eprintln!("  - unknown key `{}`", escape_printable(k));
                }
            }
            println!("config OK: {}", path.display());
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            2
        }
    }
}

fn exit_code_for(err: &ConfigError) -> i32 {
    match err {
        ConfigError::Io { .. } => 2,
        ConfigError::Parse(_) => 2,
        ConfigError::SchemaVersion { .. } => 2,
        ConfigError::Semantic(_) => 2,
        ConfigError::Env(_) => 2,
        ConfigError::UnknownKey(_) => 2,
    }
}
