//! Safe, strict transcribe.cpp engine wrapper adapted from
//! `hex-vrc/src/transcribe.rs`.
//!
//! Native logging is disabled at backend initialization so ggml and
//! transcribe.cpp never write prompts, tokens, or transcript text to stderr.
//! Native errors are reduced to fixed category messages: `transcribe_cpp::Error`
//! can carry local model paths or partial transcripts in its payload.

use std::path::Path;
use std::sync::OnceLock;

use transcribe_cpp::{
    Backend, BackendMask, CancelToken, DeviceType, ErrorKind, Feature, Model, ModelOptions, Role,
    RunOptions, Session, TimestampKind, devices, init_backends_with,
};

use crate::ports::{PCM_SAMPLE_RATE_HZ, PortError};
use crate::settings::{ComputeBackend, VulkanPciDevice};

/// Exact compute backend selection. CPU never touches Vulkan; Vulkan always
/// names an exact persistent PCI bus/device/function address.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum BackendSelection {
    Cpu,
    Vulkan { device_id: String },
}

impl BackendSelection {
    pub fn from_parts(
        backend: ComputeBackend,
        vulkan_device: Option<VulkanPciDevice>,
    ) -> Result<Self, PortError> {
        match (backend, vulkan_device) {
            (ComputeBackend::Cpu, _) => Ok(Self::Cpu),
            (ComputeBackend::Vulkan, Some(pci)) => Ok(Self::Vulkan {
                device_id: pci.to_string(),
            }),
            (ComputeBackend::Vulkan, None) => Err(PortError::InvalidConfiguration(
                "select an exact Vulkan PCI device or explicitly choose CPU before starting"
                    .to_owned(),
            )),
        }
    }
}

/// A registered compute device visible to transcribe.cpp.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComputeDeviceInfo {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_type: String,
    pub device_id: Option<String>,
    pub memory_total: u64,
    pub memory_free: u64,
}

/// Enumerate registered compute devices. On a host without a Vulkan ICD only
/// the CPU device is returned; this never falls back silently for a request
/// that explicitly selected Vulkan.
pub fn enumerate_devices() -> Result<Vec<ComputeDeviceInfo>, PortError> {
    ensure_backends()?;
    Ok(devices().into_iter().map(device_info).collect())
}

fn resolve_device_identity(mut device: transcribe_cpp::Device) -> transcribe_cpp::Device {
    if device.kind.eq_ignore_ascii_case("vulkan") && device.device_id.is_none() {
        device.device_id =
            crate::adapters::vulkan_identity::pci_bdf_for_description(&device.description);
    }
    device
}

fn device_info(device: transcribe_cpp::Device) -> ComputeDeviceInfo {
    let device = resolve_device_identity(device);
    let device_type = match device.device_type {
        DeviceType::Cpu => "cpu",
        DeviceType::Gpu => "gpu",
        DeviceType::Igpu => "igpu",
        DeviceType::Accel => "accel",
        DeviceType::Unknown => "unknown",
    };
    ComputeDeviceInfo {
        name: device.name,
        description: device.description,
        kind: device.kind,
        device_type: device_type.to_owned(),
        device_id: device.device_id,
        memory_total: device.memory_total,
        memory_free: device.memory_free,
    }
}

/// Testable inference seam: one loaded model + single-threaded session.
pub trait SttEngine: Send {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        cancelled: &CancelToken,
    ) -> Result<String, PortError>;
}

pub struct GgufModel {
    session: Session,
    selection: BackendSelection,
    max_samples: usize,
}

impl GgufModel {
    pub fn load(
        path: &Path,
        selection: BackendSelection,
        max_samples: usize,
    ) -> Result<Self, PortError> {
        ensure_backends()?;
        if !path.is_file() {
            return Err(PortError::Unavailable(
                "the STT model artifact is not prepared; prepare it explicitly before starting"
                    .to_owned(),
            ));
        }
        let backend = match selection {
            BackendSelection::Cpu => Backend::Cpu,
            BackendSelection::Vulkan { .. } => Backend::Vulkan,
        };
        let device = match &selection {
            BackendSelection::Cpu => None,
            BackendSelection::Vulkan { device_id } => Some(
                devices()
                    .into_iter()
                    .map(resolve_device_identity)
                    .find(|device| {
                        device.kind.eq_ignore_ascii_case("vulkan")
                            && device.device_id.as_deref() == Some(device_id.as_str())
                    })
                    .ok_or_else(|| {
                        PortError::Unavailable(format!(
                            "selected Vulkan PCI device {device_id} is unavailable"
                        ))
                    })?,
            ),
        };
        let model = Model::load_with(
            path,
            &ModelOptions {
                backend,
                device,
                ..ModelOptions::default()
            },
        )
        .map_err(|error| sanitize_native_error(&error))?;
        if !model.roles().contains(Role::Asr) {
            return Err(PortError::InvalidConfiguration(
                "the selected GGUF does not serve the speech-to-text role".to_owned(),
            ));
        }
        let actual_backend = model.backend().to_ascii_lowercase();
        match &selection {
            BackendSelection::Cpu if actual_backend != "cpu" => {
                return Err(PortError::Backend(
                    "strict CPU model loading selected another backend".to_owned(),
                ));
            }
            BackendSelection::Vulkan { device_id } => {
                if !actual_backend.starts_with("vulkan") {
                    return Err(PortError::Backend(
                        "strict Vulkan model loading selected another backend".to_owned(),
                    ));
                }
                let resolved = resolve_device_identity(
                    model
                        .device()
                        .map_err(|error| sanitize_native_error(&error))?,
                );
                if resolved.device_id.as_deref() != Some(device_id.as_str()) {
                    return Err(PortError::Backend(
                        "strict Vulkan model loading resolved a different PCI device".to_owned(),
                    ));
                }
                if !model.supports(Feature::Cancellation) {
                    return Err(PortError::Backend(
                        "Vulkan STT requires native cancellation support".to_owned(),
                    ));
                }
            }
            BackendSelection::Cpu => {}
        }
        let session = model
            .session()
            .map_err(|error| sanitize_native_error(&error))?;
        Ok(Self {
            session,
            selection,
            max_samples,
        })
    }

    pub fn selection(&self) -> &BackendSelection {
        &self.selection
    }
}

impl SttEngine for GgufModel {
    fn transcribe(
        &mut self,
        samples: &[f32],
        language: Option<&str>,
        cancelled: &CancelToken,
    ) -> Result<String, PortError> {
        validate_samples(samples, self.max_samples)?;
        if cancelled.is_cancelled() {
            return Err(PortError::Cancelled);
        }
        self.session.set_cancel_token(cancelled);
        let options = RunOptions {
            language: language.map(str::to_owned),
            timestamps: TimestampKind::None,
            ..RunOptions::default()
        };
        let transcript = self
            .session
            .run(samples, &options)
            .map_err(|error| sanitize_native_error(&error))?;
        if cancelled.is_cancelled() {
            return Err(PortError::Cancelled);
        }
        Ok(transcript.text)
    }
}

pub fn validate_samples(samples: &[f32], max_samples: usize) -> Result<(), PortError> {
    if samples.is_empty() {
        return Err(PortError::InvalidConfiguration(
            "cannot transcribe empty audio".to_owned(),
        ));
    }
    if samples.len() > max_samples {
        return Err(PortError::InvalidConfiguration(format!(
            "utterance audio of {} samples exceeds the {max_samples}-sample STT bound",
            samples.len()
        )));
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err(PortError::InvalidConfiguration(
            "cannot transcribe non-finite audio".to_owned(),
        ));
    }
    Ok(())
}

fn ensure_backends() -> Result<(), PortError> {
    static INITIALIZED: OnceLock<Result<(), PortError>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| {
            // Keep native library/ggml diagnostics off stderr: native debug or
            // vocabulary paths can include prompt or transcript fragments.
            transcribe_cpp::disable_logging();
            let mask = BackendMask::CPU.union(BackendMask::VULKAN);
            init_backends_with(None::<&Path>, mask).map_err(|error| sanitize_native_error(&error))
        })
        .clone()
}

/// Map native failures to fixed messages without paths or partial transcripts.
fn sanitize_native_error(error: &transcribe_cpp::Error) -> PortError {
    match error.kind() {
        ErrorKind::Aborted => PortError::Cancelled,
        ErrorKind::ModelFileNotFound => {
            PortError::Unavailable("the STT model artifact is unavailable".to_owned())
        }
        ErrorKind::InputTooLong => PortError::InvalidConfiguration(
            "audio exceeds the model's maximum input length".to_owned(),
        ),
        ErrorKind::InputTooShort => {
            PortError::InvalidConfiguration("audio is too short for the model".to_owned())
        }
        ErrorKind::InvalidArgument | ErrorKind::Nul => {
            PortError::InvalidConfiguration("invalid STT request parameters".to_owned())
        }
        ErrorKind::OutOfMemory => {
            PortError::Backend("STT engine ran out of memory on the selected device".to_owned())
        }
        ErrorKind::Unsupported | ErrorKind::NotImplemented | ErrorKind::UnsupportedRole => {
            PortError::Backend(
                "the loaded model does not support the requested STT operation".to_owned(),
            )
        }
        ErrorKind::VersionMismatch | ErrorKind::BadStructSize => {
            PortError::Backend("transcribe.cpp ABI version mismatch".to_owned())
        }
        ErrorKind::OutputTruncated | ErrorKind::OutputRepetition => {
            PortError::Backend("STT decode stopped before completing the utterance".to_owned())
        }
        ErrorKind::Busy => PortError::Backend("STT model is busy".to_owned()),
        ErrorKind::Backend => {
            PortError::Backend("STT backend failed on the selected device".to_owned())
        }
        ErrorKind::ModelLoad | ErrorKind::Other => {
            PortError::Backend("could not load or run the STT model".to_owned())
        }
        _ => PortError::Backend("STT native engine error".to_owned()),
    }
}

/// Whisper's encoder window in samples at 16 kHz (30 seconds).
pub const WHISPER_WINDOW_SAMPLES: usize = 30 * PCM_SAMPLE_RATE_HZ as usize;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;

    #[test]
    fn cpu_selection_never_requires_a_vulkan_device() {
        assert_eq!(
            BackendSelection::from_parts(ComputeBackend::Cpu, None).unwrap(),
            BackendSelection::Cpu
        );
        let pci = VulkanPciDevice::from_bdf("0000:03:00.0").unwrap();
        assert_eq!(
            BackendSelection::from_parts(ComputeBackend::Cpu, Some(pci)).unwrap(),
            BackendSelection::Cpu
        );
        assert_eq!(
            BackendSelection::from_parts(ComputeBackend::Vulkan, None).unwrap_err(),
            PortError::InvalidConfiguration(
                "select an exact Vulkan PCI device or explicitly choose CPU before starting"
                    .to_owned()
            )
        );
        assert_eq!(
            BackendSelection::from_parts(ComputeBackend::Vulkan, Some(pci)).unwrap(),
            BackendSelection::Vulkan {
                device_id: "0000:03:00.0".to_owned()
            }
        );
    }

    #[test]
    fn inference_input_rejects_empty_oversized_and_non_finite_audio() {
        assert!(validate_samples(&[], 16).is_err());
        assert!(validate_samples(&[0.0; 17], 16).is_err());
        assert!(validate_samples(&[0.0, f32::INFINITY], 16).is_err());
        assert!(validate_samples(&[0.0; 16], 16).is_ok());
    }

    #[test]
    fn native_error_sanitization_strips_paths_and_transcript_payloads() {
        let path_error = transcribe_cpp::Error::ModelLoad(
            "C:\\Users\\alice\\private\\model.gguf: invalid magic".to_owned(),
        );
        let sanitized = sanitize_native_error(&path_error);
        assert_eq!(
            sanitized.to_string(),
            "backend error: could not load or run the STT model"
        );
        assert!(!sanitized.to_string().contains("alice"));

        let aborted = transcribe_cpp::Error::Aborted {
            message: "aborted while decoding secret words".to_owned(),
            partial: None,
        };
        assert_eq!(sanitize_native_error(&aborted), PortError::Cancelled);
    }

    #[test]
    fn cpu_backend_initializes_without_a_vulkan_icd() {
        let devices = enumerate_devices().unwrap();
        assert!(devices.iter().any(|device| device.device_type == "cpu"));
        let pci = VulkanPciDevice::from_bdf("0000:03:00.0").unwrap();
        let missing = Path::new("definitely-missing-stt-model.gguf");
        let Err(error) = GgufModel::load(missing, BackendSelection::Cpu, 16) else {
            panic!("missing model must fail");
        };
        assert!(matches!(error, PortError::Unavailable(_)));

        let dir = tempfile::tempdir().unwrap();
        let dummy = dir.path().join("dummy.gguf");
        std::fs::write(&dummy, b"not-a-real-gguf").unwrap();
        let Err(vulkan_error) = GgufModel::load(
            &dummy,
            BackendSelection::Vulkan {
                device_id: pci.to_string(),
            },
            16,
        ) else {
            panic!("invalid GGUF must never load");
        };
        // On an ICD-less host the exact PCI device lookup fails as Unavailable;
        // on a host with that GPU it fails sanitized model loading. Neither
        // ever falls back to CPU.
        assert!(matches!(
            vulkan_error,
            PortError::Unavailable(_) | PortError::Backend(_)
        ));
    }
}
