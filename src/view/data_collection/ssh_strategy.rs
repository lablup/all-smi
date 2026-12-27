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

//! SSH-backed data-collection strategy for `view --ssh` (issue #194).
//!
//! Parallel to [`crate::view::data_collection::LocalCollector`] and
//! [`crate::view::data_collection::RemoteCollectorBuilder`] but sources
//! every frame over SSH. Per host, the strategy:
//!
//! 1. Opens a long-lived [`SshSession`] on the first tick.
//! 2. Probes `all-smi --version`, `nvidia-smi --version`, and
//!    `rocm-smi --version` to choose the transport. A host without a usable
//!    tool, or with a probe that timed out, is probed again every minute.
//! 3. Every subsequent tick runs the chosen command and parses the output
//!    into [`GpuInfo`] records.
//!
//! A tick waits for its host tasks up to a budget and then publishes the
//! most recent sample of every host. A late task is not aborted: an SSH
//! connect may take longer than a tick, and aborting it each time would
//! mean that a slow host never connects. A host that keeps failing to
//! connect is skipped for a growing time. The per-host state is in
//! `ssh_host`, and the task that connects and collects in `ssh_collect`.
//!
//! Connection errors downgrade a host's status to `disconnected` /
//! `auth-failed` / `host-key-rejected` / `timeout` / `backing-off` but
//! never crash the view loop — the per-host state is the only casualty.
//!
//! [`SshSession`]: crate::network::ssh_client::SshSession
//! [`GpuInfo`]: crate::device::GpuInfo

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::future::join_all;
use tokio::sync::Mutex;

use crate::app_state::AppState;
use crate::network::ssh_host_key::build_verifier;
use crate::network::ssh_target::SshTarget;
use crate::network::ssh_transport::{SshFallbackPolicy, StrictHostKey};

use super::aggregator::DataAggregator;
use super::ssh_collect::run_host_task;
use super::ssh_host::{Claim, SshShared, SshTiming};
use super::strategy::{
    CollectionConfig, CollectionData, CollectionError, CollectionResult, DataCollectionStrategy,
};

/// Configuration a caller feeds the SSH strategy once, at startup.
#[derive(Clone)]
pub struct SshStrategyConfig {
    pub targets: Vec<SshTarget>,
    pub explicit_key: Option<PathBuf>,
    pub strict_host_key: StrictHostKey,
    pub known_hosts: Option<PathBuf>,
    /// Limit for TCP connect, key exchange, and authentication together.
    pub connect_timeout: Duration,
    pub fallback_policy: SshFallbackPolicy,
    pub concurrency: usize,
}

/// SSH-backed strategy implementing [`DataCollectionStrategy`].
pub struct SshStrategy {
    shared: Arc<SshShared>,
    aggregator: DataAggregator,
}

impl SshStrategy {
    pub fn new(config: SshStrategyConfig) -> Self {
        Self::with_timing(config, SshTiming::default())
    }

    fn with_timing(mut config: SshStrategyConfig, timing: SshTiming) -> Self {
        // One host, one task, one tab: a target given twice counts once.
        let mut seen = HashSet::new();
        config.targets.retain(|t| seen.insert(t.host_id()));
        let verifier = build_verifier(config.strict_host_key, config.known_hosts.clone());
        Self {
            shared: Arc::new(SshShared::new(config, timing, verifier)),
            aggregator: DataAggregator::new(),
        }
    }

    fn targets(&self) -> &[SshTarget] {
        &self.shared.config.targets
    }

    /// Total target count — exposed for the runner to size the adaptive
    /// interval against.
    pub fn target_count(&self) -> usize {
        self.targets().len()
    }

    /// Drive one collection tick across every configured SSH target:
    /// start a task for each host that is free and due, wait for them up to
    /// the budget, and publish one status per host in target order.
    async fn collect_all(&self, interval: Duration) -> CollectionData {
        let timing = self.shared.timing;
        let now = Instant::now();
        let mut tasks = Vec::new();
        let mut backing_off = Vec::with_capacity(self.targets().len());
        for target in self.targets() {
            backing_off.push(match self.shared.claim(target, now) {
                Claim::Collect(guard) => {
                    tasks.push(tokio::spawn(run_host_task(guard)));
                    None
                }
                Claim::Busy => None,
                Claim::BackingOff { retry_at, failures } => Some((retry_at, failures)),
            });
        }
        // On a timeout this drops the join handles, which detaches the tasks
        // that are still running.
        let _ = tokio::time::timeout(timing.tick_budget, join_all(tasks)).await;

        // With an interval above half the limit, the sample of a late host
        // would be stale before the next tick could show it.
        let stale_after = timing.stale_after.max(interval.saturating_mul(2));
        let mut data = CollectionData::new();
        for (target, backing_off) in self.targets().iter().zip(backing_off) {
            let status = match backing_off {
                Some((retry_at, failures)) => {
                    self.shared.backing_off_status(target, retry_at, failures)
                }
                None => {
                    let (gpus, status) = self.shared.latest(target, stale_after);
                    data.gpu_info.extend(gpus);
                    status
                }
            };
            data.connection_statuses.push(status);
        }
        data
    }
}

impl Drop for SshStrategy {
    fn drop(&mut self) {
        // Hosts still waiting for their turn to connect give up.
        self.shared.semaphore.close();
    }
}

#[async_trait]
impl DataCollectionStrategy for SshStrategy {
    async fn collect(&self, config: &CollectionConfig) -> CollectionResult {
        if self.targets().is_empty() {
            return Err(CollectionError::Other("No SSH targets configured".into()));
        }
        Ok(self.collect_all(Duration::from_secs(config.interval)).await)
    }

    async fn update_state(
        &self,
        app_state: Arc<Mutex<AppState>>,
        data: CollectionData,
        _config: &CollectionConfig,
    ) {
        let mut state = app_state.lock().await;

        // Refresh tabs / known_hosts from the current SSH targets so
        // the UI always shows every configured host even when one of
        // them has not yet connected.
        if state.known_hosts.is_empty() {
            state.known_hosts = self.targets().iter().map(|t| t.host_id()).collect();
        }

        // Replace GPU info wholesale: each tick carries the latest sample of
        // every host. A sample shown again on the next tick holds its last
        // power reading for that time. Energy is integrated over the time
        // between updates, so repeating a sample does not count it twice.
        state.gpu_info = data.gpu_info;
        state.cpu_info = data.cpu_info;
        state.memory_info = data.memory_info;
        state.chassis_info = data.chassis_info;
        state.vgpu_info = data.vgpu_info;
        state.mig_info = data.mig_info;
        state.storage_info = data.storage_info;
        state.remote_process_info = Vec::new();
        state.process_info = Vec::new();

        // Update connection status per host.
        state.hostname_to_host_id.clear();
        for status in &data.connection_statuses {
            if let Some(actual_hostname) = &status.actual_hostname {
                state
                    .hostname_to_host_id
                    .insert(actual_hostname.clone(), status.host_id.clone());
            }
        }
        for status in data.connection_statuses {
            state
                .connection_status
                .insert(status.host_id.clone(), status);
        }

        // Rebuild the tab strip to match the current target list, using
        // the same layout the RemoteCollector produces so the renderer
        // need not special-case SSH mode.
        let mut tabs = vec![
            "All".to_string(),
            crate::ui::tabs::USERS_TAB_NAME.to_string(),
            crate::ui::tabs::TOPOLOGY_TAB_NAME.to_string(),
        ];
        tabs.extend(state.known_hosts.clone());
        let previous_name = state.tabs.get(state.current_tab).cloned();
        state.tabs = tabs;
        if let Some(name) = previous_name
            && let Some(idx) = state.tabs.iter().position(|t| *t == name)
        {
            state.current_tab = idx;
        } else if state.current_tab >= state.tabs.len() {
            state.current_tab = 0;
        }

        self.aggregator.update_utilization_history(&mut state);
        self.aggregator.update_energy_counters(&mut state);

        state.loading = false;
        state.mark_collector_data_changed();
    }
}

#[cfg(test)]
#[path = "ssh_strategy_tests.rs"]
mod tests;
