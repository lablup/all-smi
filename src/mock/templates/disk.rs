//! Disk metrics mock template generator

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

//! The family set, label keys and label order follow
//! `src/api/metrics/disk.rs` (`DiskMetricExporter`): total and available
//! bytes per mount, labelled `instance, mount_point, index`. The exporter
//! writes nothing else for storage.

use crate::mock::constants::{PLACEHOLDER_DISK_AVAIL, PLACEHOLDER_DISK_TOTAL};

/// Add the disk families for the root filesystem to the template.
pub fn add_disk_metrics(template: &mut String, instance_name: &str) {
    let disk_labels = format!("instance=\"{instance_name}\", mount_point=\"/\", index=\"0\"");

    template.push_str("# HELP all_smi_disk_total_bytes Total disk space in bytes\n");
    template.push_str("# TYPE all_smi_disk_total_bytes gauge\n");
    template.push_str(&format!(
        "all_smi_disk_total_bytes{{{disk_labels}}} {PLACEHOLDER_DISK_TOTAL}\n"
    ));

    template.push_str("# HELP all_smi_disk_available_bytes Available disk space in bytes\n");
    template.push_str("# TYPE all_smi_disk_available_bytes gauge\n");
    template.push_str(&format!(
        "all_smi_disk_available_bytes{{{disk_labels}}} {PLACEHOLDER_DISK_AVAIL}\n"
    ));
}

/// Fill the disk placeholders. Available space never exceeds the total.
pub fn render_disk_metrics(response: String, available_bytes: u64, total_bytes: u64) -> String {
    response
        .replace(PLACEHOLDER_DISK_TOTAL, &total_bytes.to_string())
        .replace(
            PLACEHOLDER_DISK_AVAIL,
            &available_bytes.min(total_bytes).to_string(),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_family_matches_the_disk_exporter() {
        let mut t = String::new();
        add_disk_metrics(&mut t, "node-0001");
        let out = render_disk_metrics(t, 5_000, 4_000);
        assert_eq!(
            out,
            "# HELP all_smi_disk_total_bytes Total disk space in bytes\n\
             # TYPE all_smi_disk_total_bytes gauge\n\
             all_smi_disk_total_bytes{instance=\"node-0001\", mount_point=\"/\", index=\"0\"} 4000\n\
             # HELP all_smi_disk_available_bytes Available disk space in bytes\n\
             # TYPE all_smi_disk_available_bytes gauge\n\
             all_smi_disk_available_bytes{instance=\"node-0001\", mount_point=\"/\", index=\"0\"} 4000\n"
        );
    }
}
