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

//! What `all-smi api` exports about processes (issue #566).
//!
//! The collection loop and the `/snapshot` fallback hold the same
//! [`ProcessPolicy`], so `/metrics`, `/snapshot` and `/events` agree on
//! whether processes are exported at all, which ones, and how much of their
//! command lines.

use std::fmt;
use std::str::FromStr;

use crate::device::types::ProcessInfo;
use crate::parsing::sanitize::MAX_COMMAND_BYTES;

/// Which processes are collected.
///
/// Whether a reader lists processes that use no accelerator is
/// [`crate::device::GpuReader::includes_system_processes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum ProcessScope {
    /// Only processes that use an accelerator.
    #[default]
    Gpu,
    /// Every process on the host, on readers that list them. Other readers
    /// return accelerator processes only.
    All,
}

impl ProcessScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gpu => "gpu",
            Self::All => "all",
        }
    }
}

impl fmt::Display for ProcessScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProcessScope {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "gpu" => Ok(Self::Gpu),
            "all" => Ok(Self::All),
            other => Err(format!(
                "must be gpu or all, got `{}`",
                other.escape_debug()
            )),
        }
    }
}

/// How much of a process's command line is exported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[cfg_attr(feature = "cli", derive(clap::ValueEnum))]
pub enum CommandPolicy {
    /// The full command line (length caps still apply).
    #[default]
    Full,
    /// The text up to the first ASCII whitespace.
    #[cfg_attr(feature = "cli", value(name = "argv0"))]
    Argv0,
    /// An empty string.
    Omit,
}

impl CommandPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Argv0 => "argv0",
            Self::Omit => "omit",
        }
    }
}

impl fmt::Display for CommandPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for CommandPolicy {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "full" => Ok(Self::Full),
            "argv0" => Ok(Self::Argv0),
            "omit" => Ok(Self::Omit),
            other => Err(format!(
                "must be full, argv0 or omit, got `{}`",
                other.escape_debug()
            )),
        }
    }
}

/// The process settings of one API server. The default exports nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ProcessPolicy {
    /// Whether process data is collected and exported at all.
    pub enabled: bool,
    pub scope: ProcessScope,
    pub command: CommandPolicy,
}

/// Apply the command policy to collected rows.
///
/// It runs on the rows rather than in an exporter, so every surface that
/// reads them carries the same text. The `command` field itself stays, which
/// keeps the label set of the `all_smi_process_*` families stable.
///
/// [`CommandPolicy::Full`] keeps [`MAX_COMMAND_BYTES`], far more than the
/// exporters put out. The rows are held for several collections and a process
/// may have a command line of megabytes, so the memory of the rest is freed.
pub fn apply_process_policy(rows: &mut [ProcessInfo], policy: &ProcessPolicy) {
    for ProcessInfo { command, .. } in rows {
        let end = match policy.command {
            CommandPolicy::Full => command.floor_char_boundary(MAX_COMMAND_BYTES),
            CommandPolicy::Argv0 => command
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(command.len())
                .min(command.floor_char_boundary(MAX_COMMAND_BYTES)),
            CommandPolicy::Omit => 0,
        };
        if end < command.len() {
            command.truncate(end);
            command.shrink_to_fit();
        }
    }
}
