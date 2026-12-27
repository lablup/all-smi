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

//! Finds the vGPU and MIG records of a GPU row. The renderer and the
//! row-height calculation share this, so they always agree on the sections a
//! row has.
//!
//! Records are matched within one host only: a UUID or a hostname is what the
//! host reports, and another host may report the same one (#576).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::hash::Hash;

use crate::device::{GpuInfo, MigGpuInfo, VgpuHostInfo};

/// `(host_id, gpu_uuid) -> index` into a slice of vGPU or MIG records. The
/// first record of a GPU wins. `S` is `String` for a map that is kept and
/// `&str` for one that is used at once.
#[derive(Debug)]
pub struct DeviceLookup<S>(HashMap<S, HashMap<S, usize>>);

impl<S: Borrow<str> + Eq + Hash> DeviceLookup<S> {
    fn build<'a>(rows: impl Iterator<Item = (&'a str, &'a str)>) -> Self
    where
        S: From<&'a str>,
    {
        let mut hosts: HashMap<S, HashMap<S, usize>> = HashMap::new();
        for (index, (host_id, gpu_uuid)) in rows.enumerate() {
            hosts
                .entry(host_id.into())
                .or_default()
                .entry(gpu_uuid.into())
                .or_insert(index);
        }
        Self(hosts)
    }

    /// Lookup map for `rows`.
    pub fn vgpu<'a>(rows: &'a [VgpuHostInfo]) -> Self
    where
        S: From<&'a str>,
    {
        Self::build(
            rows.iter()
                .map(|r| (r.host_id.as_str(), r.gpu_uuid.as_str())),
        )
    }

    /// Lookup map for `rows`.
    pub fn mig<'a>(rows: &'a [MigGpuInfo]) -> Self
    where
        S: From<&'a str>,
    {
        Self::build(
            rows.iter()
                .map(|r| (r.host_id.as_str(), r.gpu_uuid.as_str())),
        )
    }

    pub fn get(&self, host_id: &str, gpu_uuid: &str) -> Option<usize> {
        self.0.get(host_id)?.get(gpu_uuid).copied()
    }

    /// The record of `gpu` in `rows`: by UUID, or by device name when the
    /// UUID is missing from the metrics. `None` keeps the section from
    /// appearing under an unrelated GPU row.
    fn find<'a, T>(
        &self,
        rows: &'a [T],
        gpu: &GpuInfo,
        host_and_name: impl Fn(&T) -> (&str, &str),
    ) -> Option<&'a T> {
        self.get(&gpu.host_id, &gpu.uuid)
            .and_then(|index| rows.get(index))
            .or_else(|| {
                rows.iter()
                    .find(|row| host_and_name(row) == (gpu.host_id.as_str(), gpu.name.as_str()))
            })
    }

    /// The vGPU record of `gpu`. `self` was built from `rows`.
    pub fn find_vgpu<'a>(
        &self,
        rows: &'a [VgpuHostInfo],
        gpu: &GpuInfo,
    ) -> Option<&'a VgpuHostInfo> {
        self.find(rows, gpu, |r| (&r.host_id, &r.gpu_name))
    }

    /// The MIG record of `gpu`. `self` was built from `rows`.
    pub fn find_mig<'a>(&self, rows: &'a [MigGpuInfo], gpu: &GpuInfo) -> Option<&'a MigGpuInfo> {
        self.find(rows, gpu, |r| (&r.host_id, &r.gpu_name))
    }
}
