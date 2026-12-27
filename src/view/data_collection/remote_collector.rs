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

use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::app_state::{AppState, ConnectionStatus};
use crate::common::config::AppConfig;
use crate::network::NetworkClient;
use crate::network::client::ClientOptions;
use crate::network::host_backoff::ScrapeTimeouts;
use crate::storage::info::StorageInfo;
use crate::utils::fd_limit::scrape_connections;

use super::aggregator::DataAggregator;
use super::strategy::{
    CollectionConfig, CollectionData, CollectionError, CollectionResult, DataCollectionStrategy,
};

/// Extract the full host:port combination as unique identifier
fn extract_host_identifier(url: &str) -> String {
    crate::common::http_hosts::http_host_identifier(url)
}

pub struct RemoteCollector {
    network_client: NetworkClient,
    semaphore: Arc<tokio::sync::Semaphore>,
    aggregator: DataAggregator,
    startup_warnings: Vec<String>,
}

impl RemoteCollector {
    /// What the operator should know before the first scrape. The caller
    /// prints it to stderr, before the TUI starts.
    pub(crate) fn startup_warnings(&self) -> &[String] {
        &self.startup_warnings
    }

    #[cfg(test)]
    pub(crate) fn keeps_idle_connections(&self) -> bool {
        self.network_client.keep_idle
    }

    /// Number of `hosts` that are never contacted because the token would
    /// cross the network in cleartext.
    pub(crate) fn refused_hosts(&self, hosts: &[String]) -> usize {
        self.network_client.refused_hosts(hosts)
    }

    /// `max_connections` caps concurrent scrapes. Each tick spawns one task
    /// per configured host, so the effective concurrency is
    /// `min(current host count, max_connections)` and follows hostfile
    /// reloads without rebuilding the semaphore.
    pub(crate) fn with_network_client(
        network_client: NetworkClient,
        max_connections: usize,
    ) -> Self {
        Self {
            network_client,
            semaphore: Arc::new(tokio::sync::Semaphore::new(max_connections.max(1))),
            aggregator: DataAggregator::new(),
            startup_warnings: Vec::new(),
        }
    }

    fn deduplicate_storage_info(storage_info: Vec<StorageInfo>) -> Vec<StorageInfo> {
        // By configured host: two hosts may report the same hostname (#576).
        let mut deduplicated: HashMap<(String, String), StorageInfo> = HashMap::new();
        for storage in storage_info {
            let key = (storage.host_id.clone(), storage.mount_point.clone());
            deduplicated.insert(key, storage);
        }
        let mut final_storage_info: Vec<StorageInfo> = deduplicated.into_values().collect();
        final_storage_info
            .sort_by(|a, b| (&a.host_id, &a.mount_point).cmp(&(&b.host_id, &b.mount_point)));
        final_storage_info
    }

    fn update_connection_status(
        state: &mut AppState,
        connection_statuses: Vec<ConnectionStatus>,
        hosts: &[String],
    ) {
        // Follow the configured host list: a hostfile reload can add or
        // remove hosts between ticks, and tabs, the Users coverage count,
        // and the status map are all keyed off `known_hosts` (issue #500).
        let mut configured: Vec<String> = Vec::with_capacity(hosts.len());
        let mut configured_set: HashSet<String> = HashSet::with_capacity(hosts.len());
        for host in hosts {
            let host_id = extract_host_identifier(host);
            if configured_set.insert(host_id.clone()) {
                configured.push(host_id);
            }
        }
        if state.known_hosts != configured {
            state.known_hosts = configured;
        }
        state
            .connection_status
            .retain(|host_id, _| configured_set.contains(host_id));

        let mut reported: HashSet<String> = HashSet::with_capacity(connection_statuses.len());

        // Update connection status for each received status
        for mut status in connection_statuses {
            if !configured_set.contains(&status.host_id) {
                continue;
            }
            // Preserve actual_hostname from previous successful connection if current doesn't have it
            if status.actual_hostname.is_none()
                && let Some(existing_status) = state.connection_status.get(&status.host_id)
                && let Some(existing_hostname) = &existing_status.actual_hostname
            {
                status.actual_hostname = Some(existing_hostname.clone());
            }
            reported.insert(status.host_id.clone());
            state
                .connection_status
                .insert(status.host_id.clone(), status);
        }

        // A configured host without a status this tick did not answer. Mark
        // it failed even when the previous tick saw it connected, so a host
        // that goes dark cannot keep a stale "connected" entry.
        for host in hosts {
            let host_id = extract_host_identifier(host);
            if reported.contains(&host_id) {
                continue;
            }
            let status = state
                .connection_status
                .entry(host_id.clone())
                .or_insert_with(|| ConnectionStatus::new(host_id, host.clone()));
            status.mark_failure("No response received".to_string());
            reported.insert(status.host_id.clone());
        }

        // Rebuild the reverse lookup from the retained statuses.
        state.hostname_to_host_id.clear();
        for status in state.connection_status.values() {
            if let Some(actual_hostname) = &status.actual_hostname {
                state
                    .hostname_to_host_id
                    .insert(actual_hostname.clone(), status.host_id.clone());
            }
        }
    }

    fn update_remote_tabs(state: &mut AppState) {
        // Tab layout (issues #189, #190):
        //   [All, Users, Topology, <host1>, <host2>, ...]
        //
        // Cluster-level tabs cluster together at the left edge of the
        // row. Inserting them there adjusts the indices but the
        // subsequent `current_tab` snap-back guards against the previous
        // index being out of range after tabs shrink (e.g. all hosts
        // disconnected).
        let mut tabs = vec![
            "All".to_string(),
            crate::ui::tabs::USERS_TAB_NAME.to_string(),
            crate::ui::tabs::TOPOLOGY_TAB_NAME.to_string(),
        ];
        tabs.extend(state.known_hosts.clone());

        // Preserve the operator's current selection where possible:
        // if the tab name at `current_tab` still exists in the new
        // layout, jump to its new index. Otherwise clamp to 0 ("All").
        let previous_name = state.tabs.get(state.current_tab).cloned();
        state.tabs = tabs;
        if let Some(name) = previous_name
            && let Some(idx) = state.tabs.iter().position(|t| *t == name)
        {
            state.current_tab = idx;
        } else if state.current_tab >= state.tabs.len() {
            state.current_tab = 0;
        }

        // Invalidate the Topology tab's remembered host when the stashed
        // name is no longer present in the tab strip (e.g. the host
        // disconnected). The renderer will fall back to the first host
        // tab until the operator picks a new one.
        if let Some(last) = state.topology_last_host_tab.as_ref()
            && !state.tabs.iter().any(|t| t == last)
        {
            state.topology_last_host_tab = None;
        }
    }
}

#[async_trait]
impl DataCollectionStrategy for RemoteCollector {
    async fn collect(&self, config: &CollectionConfig) -> CollectionResult {
        if config.hosts.is_empty() {
            return Err(CollectionError::Other("No hosts configured".to_string()));
        }

        let remote = self
            .network_client
            .fetch_remote_metrics(&config.hosts, &self.semaphore)
            .await;

        let deduplicated_storage = Self::deduplicate_storage_info(remote.storage_info);

        Ok(CollectionData {
            gpu_info: remote.gpu_info,
            cpu_info: remote.cpu_info,
            memory_info: remote.memory_info,
            // Local `ProcessInfo` is only populated in local mode — the
            // remote path feeds `remote_process_info` instead (see
            // CollectionData docs).
            process_info: Vec::new(),
            storage_info: deduplicated_storage,
            chassis_info: remote.chassis_info,
            vgpu_info: remote.vgpu_info,
            mig_info: remote.mig_info,
            connection_statuses: remote.connection_statuses,
            remote_process_info: remote.process_info,
        })
    }

    async fn update_state(
        &self,
        app_state: Arc<Mutex<AppState>>,
        data: CollectionData,
        config: &CollectionConfig,
    ) {
        let mut state = app_state.lock().await;

        // Only update GPU info if we have valid data (not empty and has memory info)
        if !data.gpu_info.is_empty() && data.gpu_info.iter().any(|gpu| gpu.total_memory > 0) {
            state.gpu_info = data.gpu_info;
        } else if state.gpu_info.is_empty() {
            // If we don't have any existing GPU info and the new data is invalid,
            // still update to show something (but history won't be updated due to the check)
            state.gpu_info = data.gpu_info;
        }

        state.cpu_info = data.cpu_info;
        state.memory_info = data.memory_info;
        state.storage_info = data.storage_info;
        state.chassis_info = data.chassis_info;
        state.vgpu_info = data.vgpu_info;
        state.mig_info = data.mig_info;
        state.remote_process_info = data.remote_process_info;

        // Update connection status and maintain known hosts
        Self::update_connection_status(&mut state, data.connection_statuses, &config.hosts);

        // Update utilization history
        self.aggregator.update_utilization_history(&mut state);

        // Feed power samples into the energy integrator (issue #191).
        // In remote mode this exercises the same code path as local
        // mode — each host's energy accumulates under its own key.
        self.aggregator.update_energy_counters(&mut state);

        // Update tabs from all device hostnames (including disconnected ones)
        Self::update_remote_tabs(&mut state);

        state.process_info = Vec::new(); // No process info in remote mode
        state.loading = false;

        // Mark data as changed to trigger UI update AND invalidate
        // collector-keyed caches (e.g. Users-tab aggregation).
        state.mark_collector_data_changed();
    }
}

pub struct RemoteCollectorBuilder {
    hosts: Vec<String>,
    max_connections: Option<usize>,
    timeouts: Option<ScrapeTimeouts>,
    descriptor_limit: Option<u64>,
    /// Hosts the list may grow to while the collector runs.
    host_capacity: usize,
}

impl RemoteCollectorBuilder {
    pub fn new() -> Self {
        Self {
            hosts: Vec::new(),
            max_connections: None,
            timeouts: None,
            descriptor_limit: None,
            host_capacity: 0,
        }
    }

    /// Hosts known at startup. The host list itself travels in
    /// `CollectionConfig` on every tick; this one sizes the connections and
    /// selects the startup warnings.
    pub fn with_hosts(mut self, hosts: Vec<String>) -> Self {
        self.hosts = hosts;
        self
    }

    /// Open files this process may have, as returned by
    /// [`raise_nofile_soft_limit`](crate::utils::fd_limit::raise_nofile_soft_limit).
    /// `None` means no limit.
    pub fn with_descriptor_limit(mut self, limit: Option<u64>) -> Self {
        self.descriptor_limit = limit;
        self
    }

    /// Size the connections for a host list that may grow to `hosts`, as a
    /// watched hostfile can.
    pub fn with_host_capacity(mut self, hosts: usize) -> Self {
        self.host_capacity = hosts;
        self
    }

    #[cfg(test)]
    pub fn with_max_connections(mut self, max_connections: usize) -> Self {
        self.max_connections = Some(max_connections);
        self
    }

    /// Override the scrape time bounds (tests use short ones).
    #[cfg(test)]
    pub(crate) fn with_timeouts(mut self, timeouts: ScrapeTimeouts) -> Self {
        self.timeouts = Some(timeouts);
        self
    }

    pub fn build(self) -> RemoteCollector {
        let max_connections = self
            .max_connections
            .unwrap_or(AppConfig::MAX_CONCURRENT_CONNECTIONS);
        let known_hosts = self.hosts.len();
        let connections = scrape_connections(
            self.descriptor_limit,
            known_hosts.max(self.host_capacity),
            max_connections,
        );
        // Tests that set time bounds must not depend on the environment.
        let mut options = match self.timeouts {
            Some(timeouts) => ClientOptions {
                timeouts,
                ..ClientOptions::default()
            },
            None => ClientOptions::from_env(),
        };
        options.keep_idle = connections.keep_idle;
        let client = NetworkClient::with_options(options);

        let mut warnings = client.startup_notices(&self.hosts);
        if let Some(limit) = self.descriptor_limit
            && !scrape_connections(self.descriptor_limit, known_hosts, max_connections).keep_idle
        {
            warnings.push(format!(
                "{known_hosts} hosts do not fit in this process's limit of {limit} open files. Connections \
                 are closed after each request, and at most {} hosts are contacted at once. \
                 Raise the limit with `ulimit -n`",
                connections.max_concurrent
            ));
        }

        let mut collector =
            RemoteCollector::with_network_client(client, connections.max_concurrent);
        collector.startup_warnings = warnings;
        collector
    }
}

impl Default for RemoteCollectorBuilder {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(hosts: usize, limit: Option<u64>) -> RemoteCollector {
        RemoteCollectorBuilder::new()
            .with_hosts((0..hosts).map(|i| format!("n{i}:9090")).collect())
            .with_descriptor_limit(limit)
            .with_timeouts(ScrapeTimeouts::default())
            .build()
    }

    #[test]
    fn a_low_descriptor_limit_caps_concurrency_and_warns() {
        let collector = build(300, Some(100));
        assert_eq!(collector.semaphore.available_permits(), 36);
        let [warning] = collector.startup_warnings() else {
            panic!("{:?}", collector.startup_warnings());
        };
        for part in ["300 hosts", "100 open files", "at most 36", "ulimit -n"] {
            assert!(warning.contains(part), "{warning}");
        }

        for limit in [Some(1024), None] {
            let collector = build(300, limit);
            assert_eq!(collector.semaphore.available_permits(), 128);
            assert!(collector.startup_warnings().is_empty());
        }
    }

    /// Issue #576: names are what the hosts report, and may repeat.
    #[test]
    fn storage_rows_of_hosts_with_the_same_hostname_are_all_kept() {
        let row = |host_id: &str, mount_point: &str, total_bytes| StorageInfo {
            host_id: host_id.to_string(),
            hostname: "reported".to_string(),
            mount_point: mount_point.to_string(),
            total_bytes,
            available_bytes: 0,
            index: 0,
        };
        let rows = RemoteCollector::deduplicate_storage_info(vec![
            row("b:9090", "/", 1),
            row("a:9090", "/data", 2),
            row("a:9090", "/", 3),
            row("a:9090", "/", 4),
        ]);
        let shown: Vec<_> = rows
            .iter()
            .map(|r| (r.host_id.as_str(), r.mount_point.as_str(), r.total_bytes))
            .collect();
        assert_eq!(
            shown,
            [
                ("a:9090", "/", 4),
                ("a:9090", "/data", 2),
                ("b:9090", "/", 1)
            ]
        );
    }
}
