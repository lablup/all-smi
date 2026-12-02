//! Template engine for coordinating platform-specific mock generators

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

use crate::mock::metrics::{CpuMetrics, GpuMetrics, MemoryMetrics, PlatformType};
use crate::mock::templates::disk::{add_disk_metrics, render_disk_metrics};
use crate::mock::templates::exposition::{
    BuildTarget, add_linux_chassis_metrics, add_status_metrics, order_families,
    render_linux_chassis_power,
};
use crate::mock::templates::host_metrics::{add_linux_host_metrics, render_linux_host_metrics};
use crate::mock::templates::{
    amd_gpu::AmdGpuMockGenerator, apple_silicon::AppleSiliconMockGenerator,
    furiosa::FuriosaMockGenerator, gaudi::GaudiMockGenerator, intel_gpu::IntelGpuMockGenerator,
    jetson::JetsonMockGenerator, neuron::NeuronMockGenerator, nvidia::NvidiaMockGenerator,
    rebellions::RebellionsMockGenerator, tenstorrent::TenstorrentMockGenerator,
};
use all_smi::traits::mock_generator::{MockConfig, MockGenerator, MockPlatform};

/// Build response template based on platform type (backward compatibility wrapper)
pub fn build_response_template(
    instance_name: &str,
    gpu_name: &str,
    gpus: &[GpuMetrics],
    cpu: &CpuMetrics,
    memory: &MemoryMetrics,
    platform: &PlatformType,
) -> String {
    // Convert PlatformType to MockConfig
    let _config = MockConfig {
        platform: platform_type_to_mock_platform(platform),
        device_count: gpus.len(),
        node_name: instance_name.to_string(),
        gpu_name: Some(gpu_name.to_string()),
        ..MockConfig::default()
    };

    // Create appropriate generator
    let _generator = create_generator(platform, gpu_name.to_string(), instance_name.to_string());

    // The platform's own families: GPU/NPU, process, CPU and memory.
    let mut template = match platform {
        PlatformType::Nvidia => {
            let generator =
                NvidiaMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_nvidia_template(gpus, cpu, memory)
        }
        PlatformType::Apple => {
            let generator = AppleSiliconMockGenerator::new(
                Some(gpu_name.to_string()),
                instance_name.to_string(),
            );
            generator.build_apple_template(gpus, cpu, memory)
        }
        PlatformType::Jetson => {
            let generator =
                JetsonMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_jetson_template(gpus, cpu)
        }
        PlatformType::Tenstorrent => {
            let generator = TenstorrentMockGenerator::new(
                Some(gpu_name.to_string()),
                instance_name.to_string(),
            );
            generator.build_tenstorrent_template(gpus)
        }
        PlatformType::Neuron => {
            let generator =
                NeuronMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_neuron_template(gpus)
        }
        PlatformType::Rebellions => {
            let generator =
                RebellionsMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_rebellions_template(gpus)
        }
        PlatformType::Furiosa => {
            let generator =
                FuriosaMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_furiosa_template(gpus)
        }
        PlatformType::Gaudi => {
            let generator =
                GaudiMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_gaudi_template(gpus)
        }
        PlatformType::AmdGpu => {
            let generator =
                AmdGpuMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_amd_template(gpus, cpu, memory)
        }
        PlatformType::Intel => {
            let generator =
                IntelGpuMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_intel_template(gpus, cpu, memory)
        }
        _ => {
            // Default to NVIDIA for unsupported platforms
            let generator =
                NvidiaMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string());
            generator.build_nvidia_template(gpus, cpu, memory)
        }
    };

    if uses_shared_linux_host(platform) {
        add_linux_host_metrics(&mut template, instance_name, cpu, memory);
    }

    // Host-level families every real exporter adds: storage, then the
    // chassis reader of the host's OS.
    add_disk_metrics(&mut template, instance_name);
    let macos = *platform == PlatformType::Apple;
    if macos {
        AppleSiliconMockGenerator::new(Some(gpu_name.to_string()), instance_name.to_string())
            .add_chassis_metrics(&mut template);
    } else {
        add_linux_chassis_metrics(&mut template, instance_name);
    }

    // The status baseline leads the body; then every family goes where the
    // real render chain puts it.
    let mut exposition = String::with_capacity(template.len() + 512);
    add_status_metrics(
        &mut exposition,
        instance_name,
        BuildTarget::from_template(&template, macos),
    );
    exposition.push_str(&template);
    order_families(&exposition)
}

/// Platforms whose template carries no CPU or memory families of its own:
/// their hosts run the Linux CPU and memory readers, added here.
fn uses_shared_linux_host(platform: &PlatformType) -> bool {
    matches!(
        platform,
        PlatformType::Tenstorrent
            | PlatformType::Neuron
            | PlatformType::Rebellions
            | PlatformType::Furiosa
            | PlatformType::Gaudi
    )
}

/// Render response with dynamic values (backward compatibility wrapper)
pub fn render_response(
    template: &str,
    gpus: &[GpuMetrics],
    cpu: &CpuMetrics,
    memory: &MemoryMetrics,
    disk_available_bytes: u64,
    disk_total_bytes: u64,
    platform: &PlatformType,
) -> String {
    let mut response = match platform {
        // `--platform amd` (an NVIDIA GPU host with an AMD CPU) is built
        // from the NVIDIA template by the fallback arm of
        // `build_response_template`, so it must be rendered by the NVIDIA
        // renderer too. It used to fall through to a catch-all that
        // returned the template with every placeholder still in it.
        PlatformType::Nvidia | PlatformType::Amd => {
            let generator = NvidiaMockGenerator::new(None, "".to_string());
            generator.render_nvidia_response(template, gpus, cpu, memory)
        }
        PlatformType::Apple => {
            let generator = AppleSiliconMockGenerator::new(None, "".to_string());
            generator.render_apple_response(template, gpus, cpu, memory)
        }
        PlatformType::Jetson => {
            let generator = JetsonMockGenerator::new(None, "".to_string());
            generator.render_jetson_response(template, gpus, cpu)
        }
        PlatformType::Tenstorrent => {
            let generator = TenstorrentMockGenerator::new(None, "".to_string());
            generator.render_tenstorrent_response(template, gpus)
        }
        PlatformType::Neuron => {
            let generator = NeuronMockGenerator::new(None, "".to_string());
            generator.render_neuron_response(template, gpus)
        }
        PlatformType::Rebellions => {
            let generator = RebellionsMockGenerator::new(None, "".to_string());
            generator.render_rebellions_response(template, gpus)
        }
        PlatformType::Furiosa => {
            let generator = FuriosaMockGenerator::new(None, "".to_string());
            generator.render_furiosa_response(template, gpus)
        }
        PlatformType::Gaudi => {
            let generator = GaudiMockGenerator::new(None, "".to_string());
            generator.render_gaudi_response(template, gpus)
        }
        PlatformType::AmdGpu => {
            let generator = AmdGpuMockGenerator::new(None, "".to_string());
            generator.render_amd_response(template, gpus, cpu, memory)
        }
        PlatformType::Intel => {
            let generator = IntelGpuMockGenerator::new(None, "".to_string());
            generator.render_intel_response(template, gpus, cpu, memory)
        }
    };

    if uses_shared_linux_host(platform) {
        response = render_linux_host_metrics(response, cpu, memory);
    }
    response = render_disk_metrics(response, disk_available_bytes, disk_total_bytes);
    render_linux_chassis_power(response)
}

/// Create a generator for the given platform
fn create_generator(
    platform: &PlatformType,
    gpu_name: String,
    instance_name: String,
) -> Box<dyn MockGenerator> {
    match platform {
        PlatformType::Nvidia => Box::new(NvidiaMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::Apple => Box::new(AppleSiliconMockGenerator::new(
            Some(gpu_name),
            instance_name,
        )),
        PlatformType::Jetson => Box::new(JetsonMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::Tenstorrent => {
            Box::new(TenstorrentMockGenerator::new(Some(gpu_name), instance_name))
        }
        PlatformType::Neuron => Box::new(NeuronMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::Rebellions => {
            Box::new(RebellionsMockGenerator::new(Some(gpu_name), instance_name))
        }
        PlatformType::Furiosa => Box::new(FuriosaMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::Gaudi => Box::new(GaudiMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::AmdGpu => Box::new(AmdGpuMockGenerator::new(Some(gpu_name), instance_name)),
        PlatformType::Intel => Box::new(IntelGpuMockGenerator::new(Some(gpu_name), instance_name)),
        _ => Box::new(NvidiaMockGenerator::new(Some(gpu_name), instance_name)),
    }
}

/// Convert PlatformType to MockPlatform
fn platform_type_to_mock_platform(platform: &PlatformType) -> MockPlatform {
    match platform {
        PlatformType::Nvidia => MockPlatform::Nvidia,
        PlatformType::Apple => MockPlatform::AppleSilicon,
        PlatformType::Jetson => MockPlatform::Jetson,
        PlatformType::Tenstorrent => MockPlatform::Custom("Tenstorrent".to_string()),
        PlatformType::Neuron => MockPlatform::Custom("AWS Neuron".to_string()),
        PlatformType::Rebellions => MockPlatform::Custom("Rebellions".to_string()),
        PlatformType::Furiosa => MockPlatform::Custom("Furiosa".to_string()),
        PlatformType::Gaudi => MockPlatform::Custom("Intel Gaudi".to_string()),
        PlatformType::AmdGpu => MockPlatform::AmdGpu,
        PlatformType::Intel => MockPlatform::IntelGpu,
        _ => MockPlatform::Nvidia,
    }
}
