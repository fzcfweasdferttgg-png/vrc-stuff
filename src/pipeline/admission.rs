//! Bounded resource admission for one selected Vulkan GPU or explicit CPU.
//!
//! Admission is a single shared gate for diarization, STT, and embedding
//! runtimes on the exact same backend/device key. Once admitted, STT and
//! embedding jobs run in parallel with no sequential stage between them. A
//! Vulkan failure is never retried on CPU.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::adapters::stt::BackendSelection;
use crate::ports::PortError;
use crate::settings::{AppSettings, ComputeBackend, ModelRole, VulkanPciDevice};

pub const DEFAULT_MAX_IN_FLIGHT: usize = 4;
pub const DEFAULT_MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AdmissionConfig {
    /// Maximum utterances with an admitted STT/embedding job pair.
    pub max_in_flight: usize,
    /// Upper bound on the sum of the three verified model artifact sizes.
    pub max_memory_bytes: u64,
}

impl Default for AdmissionConfig {
    fn default() -> Self {
        Self {
            max_in_flight: DEFAULT_MAX_IN_FLIGHT,
            max_memory_bytes: DEFAULT_MAX_MEMORY_BYTES,
        }
    }
}

/// Shared admission gate bound to one exact backend/device selection.
#[derive(Debug)]
pub struct ResourceAdmission {
    backend: ComputeBackend,
    vulkan_device: Option<VulkanPciDevice>,
    max_in_flight: usize,
    active: AtomicUsize,
}

impl ResourceAdmission {
    pub fn new(settings: &AppSettings, config: AdmissionConfig) -> Result<Arc<Self>, PortError> {
        settings
            .validate_for_pipeline_start()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        if config.max_in_flight == 0 {
            return Err(PortError::InvalidConfiguration(
                "admission max_in_flight must be at least one".to_owned(),
            ));
        }
        let models = settings.models.validate().map(|()| &settings.models);
        let models = models.map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        let diarization = models.diarization.as_ref().ok_or_else(|| {
            PortError::InvalidConfiguration("missing diarization model".to_owned())
        })?;
        let stt = models
            .stt
            .as_ref()
            .ok_or_else(|| PortError::InvalidConfiguration("missing STT model".to_owned()))?;
        let embeddings = models.embeddings.as_ref().ok_or_else(|| {
            PortError::InvalidConfiguration("missing embeddings model".to_owned())
        })?;
        if diarization.role != ModelRole::Diarization
            || stt.role != ModelRole::SpeechToText
            || embeddings.role != ModelRole::Embeddings
        {
            return Err(PortError::InvalidConfiguration(
                "configured model roles do not match the pipeline stages".to_owned(),
            ));
        }
        if embeddings.encoder_family.is_none() {
            return Err(PortError::InvalidConfiguration(
                "embedding model lacks an exact encoder_family".to_owned(),
            ));
        }
        let model_bytes = diarization
            .byte_size
            .saturating_add(stt.byte_size)
            .saturating_add(embeddings.byte_size);
        if model_bytes > config.max_memory_bytes {
            return Err(PortError::Unavailable(format!(
                "the three pipeline artifacts require {model_bytes} bytes, exceeding the {}-byte admission cap",
                config.max_memory_bytes
            )));
        }
        BackendSelection::from_parts(settings.native.backend, settings.native.vulkan_device)?;
        Ok(Arc::new(Self {
            backend: settings.native.backend,
            vulkan_device: settings.native.vulkan_device,
            max_in_flight: config.max_in_flight,
            active: AtomicUsize::new(0),
        }))
    }

    pub fn backend(&self) -> ComputeBackend {
        self.backend
    }

    pub fn vulkan_device(&self) -> Option<VulkanPciDevice> {
        self.vulkan_device
    }

    #[cfg(test)]
    pub fn active_jobs(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn max_in_flight(&self) -> usize {
        self.max_in_flight
    }

    /// Non-blocking admission used when a caller must apply backpressure.
    pub fn try_acquire(self: &Arc<Self>) -> Result<AdmissionPermit, PortError> {
        let mut current = self.active.load(Ordering::Acquire);
        loop {
            if current >= self.max_in_flight {
                return Err(PortError::Unavailable(format!(
                    "resource admission is full ({} jobs in flight; backpressure)",
                    self.max_in_flight
                )));
            }
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Ok(AdmissionPermit {
                        admission: Arc::clone(self),
                    });
                }
                Err(actual) => current = actual,
            }
        }
    }
}

/// RAII permit released once both STT and embedding jobs for an utterance end.
#[derive(Debug)]
pub struct AdmissionPermit {
    admission: Arc<ResourceAdmission>,
}

impl Drop for AdmissionPermit {
    fn drop(&mut self) {
        self.admission.active.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::domain::EncoderFamily;
    use crate::settings::{ModelArtifactSpec, VulkanPciDevice};

    fn spec(role: ModelRole) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: format!("adm-{role:?}"),
            role,
            repository: "owner/models".to_owned(),
            revision: "a".repeat(40),
            remote_path: "model.gguf".to_owned(),
            local_filename: format!("{role:?}.gguf"),
            byte_size: 1_000,
            sha256: "b".repeat(64),
            encoder_family: (role == ModelRole::Embeddings)
                .then(|| EncoderFamily::new("family-a").unwrap()),
        }
    }

    fn settings(backend: ComputeBackend) -> AppSettings {
        let mut settings = AppSettings::default();
        settings.native.backend = backend;
        settings.models.diarization = Some(spec(ModelRole::Diarization));
        settings.models.stt = Some(spec(ModelRole::SpeechToText));
        settings.models.embeddings = Some(spec(ModelRole::Embeddings));
        settings
    }

    #[test]
    fn admission_requires_exact_device_and_bounds_concurrency() {
        assert!(
            ResourceAdmission::new(
                &settings(ComputeBackend::Vulkan),
                AdmissionConfig::default()
            )
            .is_err()
        );
        let mut vulkan = settings(ComputeBackend::Vulkan);
        vulkan.native.vulkan_device = Some(VulkanPciDevice::from_bdf("0000:03:00.0").unwrap());
        let gate = ResourceAdmission::new(&vulkan, AdmissionConfig::default()).unwrap();
        assert_eq!(gate.backend(), ComputeBackend::Vulkan);
        assert_eq!(gate.vulkan_device(), vulkan.native.vulkan_device);

        let cpu = settings(ComputeBackend::Cpu);
        let gate = ResourceAdmission::new(
            &cpu,
            AdmissionConfig {
                max_in_flight: 1,
                max_memory_bytes: 10_000,
            },
        )
        .unwrap();
        assert_eq!(gate.max_in_flight(), 1);
        let permit = gate.try_acquire().unwrap();
        assert_eq!(gate.active_jobs(), 1);
        assert!(gate.try_acquire().is_err());
        drop(permit);
        assert!(gate.try_acquire().is_ok());

        let tight = ResourceAdmission::new(
            &cpu,
            AdmissionConfig {
                max_in_flight: 1,
                max_memory_bytes: 2_999,
            },
        );
        assert!(tight.is_err());
    }
}
