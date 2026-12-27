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

use crate::utils::RuntimeEnvironment;

use super::{MetricBuilder, MetricExporter, escape_label_value};

pub struct RuntimeMetricExporter<'a> {
    runtime_env: &'a RuntimeEnvironment,
    hostname: String,
}

impl<'a> RuntimeMetricExporter<'a> {
    pub fn new(runtime_env: &'a RuntimeEnvironment) -> Self {
        Self {
            runtime_env,
            hostname: crate::utils::get_hostname(),
        }
    }
}

impl<'a> MetricExporter for RuntimeMetricExporter<'a> {
    fn export_into(&self, builder: &mut MetricBuilder) {
        // The label blocks below are written by hand (comma separated with
        // no space) to keep these families byte-identical to what this
        // exporter has always produced. Every value still goes through
        // `escape_label_value`: container, pod and hypervisor names come
        // from outside, and a quote or newline in one of them would make the
        // whole scrape unparseable (issue #566).
        let hostname = escape_label_value(&self.hostname);

        // Container environment metrics
        if self.runtime_env.container.is_containerized() {
            let runtime_name = escape_label_value(self.runtime_env.container.runtime.as_str());

            // Container runtime info metric
            let labels = format!(
                "hostname=\"{hostname}\",runtime=\"{runtime_name}\",container_id=\"{}\"",
                escape_label_value(
                    self.runtime_env
                        .container
                        .container_id
                        .as_deref()
                        .unwrap_or("unknown")
                )
            );
            builder
                .help(
                    "all_smi_container_runtime_info",
                    "Container runtime environment information",
                )
                .type_("all_smi_container_runtime_info", "gauge")
                .metric_with_rendered_labels("all_smi_container_runtime_info", &labels, 1);

            // Additional Kubernetes-specific metrics
            if let crate::utils::ContainerRuntime::Kubernetes = self.runtime_env.container.runtime
                && let Some(pod_name) = &self.runtime_env.container.pod_name
            {
                let labels = format!(
                    "hostname=\"{hostname}\",pod_name=\"{}\",namespace=\"{}\"",
                    escape_label_value(pod_name),
                    escape_label_value(
                        self.runtime_env
                            .container
                            .namespace
                            .as_deref()
                            .unwrap_or("default")
                    )
                );
                builder
                    .help("all_smi_kubernetes_pod_info", "Kubernetes pod information")
                    .type_("all_smi_kubernetes_pod_info", "gauge")
                    .metric_with_rendered_labels("all_smi_kubernetes_pod_info", &labels, 1);
            }
        }

        // Virtualization environment metrics
        if self.runtime_env.virtualization.is_virtual {
            let vm_type = self.runtime_env.virtualization.vm_type.as_str();

            let labels = format!(
                "hostname=\"{hostname}\",vm_type=\"{}\",hypervisor=\"{}\"",
                escape_label_value(vm_type),
                escape_label_value(
                    self.runtime_env
                        .virtualization
                        .hypervisor
                        .as_deref()
                        .unwrap_or(vm_type)
                )
            );
            builder
                .help(
                    "all_smi_virtualization_info",
                    "Virtualization environment information",
                )
                .type_("all_smi_virtualization_info", "gauge")
                .metric_with_rendered_labels("all_smi_virtualization_info", &labels, 1);
        }

        // Combined runtime environment metric (what would be displayed in UI)
        if let Some((name, _color)) = self.runtime_env.display_info() {
            let labels = format!(
                "hostname=\"{hostname}\",environment=\"{}\"",
                escape_label_value(name)
            );
            builder
                .help(
                    "all_smi_runtime_environment",
                    "Current runtime environment (container or VM)",
                )
                .type_("all_smi_runtime_environment", "gauge")
                .metric_with_rendered_labels("all_smi_runtime_environment", &labels, 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::runtime_environment::{ContainerRuntime, VirtualizationType};

    fn render(env: &RuntimeEnvironment) -> String {
        RuntimeMetricExporter {
            runtime_env: env,
            hostname: "node-1".to_string(),
        }
        .export_metrics()
    }

    /// Plain values render exactly as they did before escaping was added
    /// (issue #566), down to the separators.
    #[test]
    fn plain_values_render_byte_identically() {
        let mut env = RuntimeEnvironment::default();
        env.container.runtime = ContainerRuntime::Kubernetes;
        env.container.container_id = Some("abc123".to_string());
        env.container.pod_name = Some("pod-0".to_string());
        env.container.namespace = Some("team-a".to_string());
        env.virtualization.is_virtual = true;
        env.virtualization.vm_type = VirtualizationType::Kvm;
        env.virtualization.hypervisor = Some("QEMU 8".to_string());
        let runtime = env.container.runtime.as_str();
        let vm_type = env.virtualization.vm_type.as_str();
        assert_eq!(
            render(&env),
            format!(
                "# HELP all_smi_container_runtime_info Container runtime environment information\n\
                 # TYPE all_smi_container_runtime_info gauge\n\
                 all_smi_container_runtime_info{{hostname=\"node-1\",runtime=\"{runtime}\",container_id=\"abc123\"}} 1\n\
                 # HELP all_smi_kubernetes_pod_info Kubernetes pod information\n\
                 # TYPE all_smi_kubernetes_pod_info gauge\n\
                 all_smi_kubernetes_pod_info{{hostname=\"node-1\",pod_name=\"pod-0\",namespace=\"team-a\"}} 1\n\
                 # HELP all_smi_virtualization_info Virtualization environment information\n\
                 # TYPE all_smi_virtualization_info gauge\n\
                 all_smi_virtualization_info{{hostname=\"node-1\",vm_type=\"{vm_type}\",hypervisor=\"QEMU 8\"}} 1\n\
                 # HELP all_smi_runtime_environment Current runtime environment (container or VM)\n\
                 # TYPE all_smi_runtime_environment gauge\n\
                 all_smi_runtime_environment{{hostname=\"node-1\",environment=\"{runtime}\"}} 1\n"
            )
        );
    }
}
