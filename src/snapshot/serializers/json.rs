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

//! JSON snapshot serializer.
//!
//! Output shape:
//!
//! * Single sample -> one top-level JSON object, schema-pinned as
//!   `{ "schema": 1, "timestamp": "...", "hostname": "...", "gpus": [...], ... }`.
//! * Multi-sample -> JSON array of the same object shape.
//!
//! Missing sections (not requested via `--include`) are omitted entirely
//! rather than serialized as empty arrays, per the issue spec.
//!
//! Non-finite `f64` values (`NaN`, `±Inf`) are replaced with `null` via
//! [`crate::snapshot::sanitize_json_floats`] before the final
//! stringification pass. Raw `serde_json::to_string(&Snapshot)` fails with
//! "f64 is not JSON serializable" for the whole snapshot as soon as any
//! device carries a non-finite number — flaky NVML drivers and TPU reader
//! failures have both been observed to emit such values.

use std::fmt::Write as _;
use std::io::{self, Write};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::parsing::sanitize::is_terminal_unsafe;
use crate::snapshot::{Snapshot, sanitize_json_floats};

/// Convert a snapshot slice into a sanitized `serde_json::Value` tree.
/// Centralised so the single-sample and multi-sample branches share the
/// same sanitization logic.
fn snapshots_to_sanitized_value(snapshots: &[Snapshot]) -> Result<Value> {
    let mut value = if snapshots.len() == 1 {
        serde_json::to_value(&snapshots[0]).context("failed to serialize snapshot to JSON value")?
    } else {
        serde_json::to_value(snapshots).context("failed to serialize snapshots to JSON value")?
    };
    sanitize_json_floats(&mut value);
    Ok(value)
}

/// Escape what `serde_json` leaves raw inside strings but a terminal may act
/// on: DEL, the C1 controls, and the bidirectional and invisible format
/// characters. A parser reads the same values as before.
fn escape_terminal_unsafe(json: String) -> String {
    // The line breaks of pretty-printed output are outside of strings, where
    // they have to stay. Those inside are escaped already.
    let unsafe_char = |c: char| c != '\n' && is_terminal_unsafe(c);
    if !json.contains(unsafe_char) {
        return json;
    }
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        if unsafe_char(c) {
            for unit in c.encode_utf16(&mut [0; 2]) {
                let _ = write!(out, "\\u{unit:04x}");
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Write a single snapshot as one compact JSON line (newline-terminated).
///
/// This is the shared writer used by both:
///
/// * the `record` subcommand, which writes one frame per collection cycle
///   (NDJSON) so that `view --replay` can later reconstruct the same
///   `RenderSnapshot` the operator would have seen live, and
/// * future consumers (e.g., the SSE streaming endpoint from issue #193)
///   that need the identical per-frame shape.
///
/// The output is compact (no pretty-printing) and has non-finite `f64`
/// numbers replaced with `null`, matching the rules the batch renderer
/// applies. Appends exactly one `'\n'` so the file is a valid NDJSON
/// stream that can be `tail -f`'d.
///
/// Errors from the writer surface as `io::Error`; serialization failures
/// (extremely rare — would require a custom `Serialize` impl to fail) are
/// reported as `io::Error::other`.
pub fn write_frame_json<W: Write>(w: &mut W, snapshot: &Snapshot) -> io::Result<()> {
    let mut value = serde_json::to_value(snapshot)
        .map_err(|e| io::Error::other(format!("failed to serialize snapshot frame: {e}")))?;
    sanitize_json_floats(&mut value);
    let line = serde_json::to_string(&value)
        .map_err(|e| io::Error::other(format!("failed to serialize snapshot frame: {e}")))?;
    w.write_all(line.as_bytes())?;
    w.write_all(b"\n")?;
    Ok(())
}

/// Render a slice of snapshots to JSON.
///
/// When `snapshots.len() == 1`, the output is a single JSON object. When
/// greater, it is a JSON array so `--samples > 1` can be fed directly to
/// `jq -c '.[]'`. A newline is appended so piped output does not leave the
/// terminal prompt glued to the last `}`.
pub fn render(snapshots: &[Snapshot], pretty: bool) -> Result<String> {
    let value = snapshots_to_sanitized_value(snapshots)?;
    let out = if pretty {
        serde_json::to_string_pretty(&value).context("failed to serialize snapshot to JSON")?
    } else {
        serde_json::to_string(&value).context("failed to serialize snapshot to JSON")?
    };
    let mut out = escape_terminal_unsafe(out);
    out.push('\n');
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::Snapshot;
    use serde_json::Value;

    #[test]
    fn terminal_control_characters_are_escaped_without_changing_the_value() {
        let mut snapshot = minimal_snapshot();
        snapshot.hostname = "a\u{1b}\n\u{7f}\u{9b}\u{202e}\u{e0041}한".to_string();
        for pretty in [false, true] {
            let rendered = render(std::slice::from_ref(&snapshot), pretty).unwrap();
            assert!(
                !rendered.contains(|c| c != '\n' && is_terminal_unsafe(c)),
                "{rendered:?}"
            );
            assert!(rendered.contains('한'));
            let parsed: Value = serde_json::from_str(&rendered).unwrap();
            assert_eq!(parsed["hostname"], snapshot.hostname.as_str());
        }
    }

    fn minimal_snapshot() -> Snapshot {
        Snapshot {
            schema: 1,
            timestamp: "2026-04-20T00:00:00Z".to_string(),
            hostname: "testhost".to_string(),
            gpus: None,
            cpus: Some(Vec::new()),
            memory: Some(Vec::new()),
            chassis: None,
            processes: None,
            storage: None,
            errors: Vec::new(),
        }
    }

    #[test]
    fn single_sample_is_object() {
        let snap = minimal_snapshot();
        let rendered = render(std::slice::from_ref(&snap), false).unwrap();
        let parsed: Value = serde_json::from_str(rendered.trim()).unwrap();
        assert!(parsed.is_object());
        assert_eq!(parsed["schema"], Value::from(1));
        assert_eq!(parsed["timestamp"], "2026-04-20T00:00:00Z");
        // Missing includes absent (not empty arrays).
        assert!(parsed.get("gpus").is_none());
        assert!(parsed.get("chassis").is_none());
        // Requested but empty sections still serialize as empty arrays.
        assert!(parsed.get("cpus").unwrap().is_array());
    }

    #[test]
    fn multi_sample_is_array() {
        let snaps = vec![minimal_snapshot(), minimal_snapshot()];
        let rendered = render(&snaps, false).unwrap();
        let parsed: Value = serde_json::from_str(rendered.trim()).unwrap();
        assert!(parsed.is_array());
        assert_eq!(parsed.as_array().unwrap().len(), 2);
    }

    #[test]
    fn pretty_output_has_newlines() {
        let snap = minimal_snapshot();
        let rendered = render(std::slice::from_ref(&snap), true).unwrap();
        assert!(rendered.contains('\n'));
        assert!(rendered.ends_with('\n'));
    }

    /// Issue #536: per-PE Furiosa readings reach `all-smi snapshot` JSON
    /// under `detail`, with the keys and two-decimal values the reader
    /// writes, and stay off the identity fields.
    #[test]
    fn furiosa_pe_utilization_keys_serialize_under_detail() {
        use crate::device::GpuInfo;
        use std::collections::HashMap;

        let gpu = GpuInfo {
            uuid: "NPU-1".to_string(),
            time: "2026-12-02 10:00:00".to_string(),
            name: "Furiosa RNGD".to_string(),
            device_type: "NPU".to_string(),
            host_id: "rngd".to_string(),
            hostname: "rngd".to_string(),
            instance: "rngd".to_string(),
            utilization: 17.8,
            ane_utilization: 0.0,
            dla_utilization: None,
            tensorcore_utilization: None,
            temperature: 40,
            used_memory: 0,
            total_memory: 4096,
            frequency: 500,
            power_consumption: 38.0,
            gpu_core_count: None,
            temperature_threshold_slowdown: None,
            temperature_threshold_shutdown: None,
            temperature_threshold_max_operating: None,
            temperature_threshold_acoustic: None,
            performance_state: None,
            fan_speed_rpm: None,
            numa_node_id: None,
            gsp_firmware_mode: None,
            gsp_firmware_version: None,
            nvlink_remote_devices: Vec::new(),
            gpm_metrics: None,
            detail: HashMap::from([
                ("pe_utilization_0".to_string(), "25.59".to_string()),
                ("pe_utilization_1".to_string(), "10.00".to_string()),
            ]),
        };
        let mut snap = minimal_snapshot();
        snap.gpus = Some(vec![gpu]);

        let rendered = render(std::slice::from_ref(&snap), false).unwrap();
        let parsed: Value = serde_json::from_str(rendered.trim()).unwrap();
        let detail = &parsed["gpus"][0]["detail"];
        assert_eq!(detail["pe_utilization_0"], "25.59");
        assert_eq!(detail["pe_utilization_1"], "10.00");
        assert!(parsed["gpus"][0].get("pe_utilization_0").is_none());
    }

    #[test]
    fn compact_output_ends_with_newline() {
        let snap = minimal_snapshot();
        let rendered = render(std::slice::from_ref(&snap), false).unwrap();
        assert!(rendered.ends_with('\n'));
    }
}
