//! Minimal safe transcribe.cpp adapter for normalized 16 kHz mono audio.

use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

use transcribe_cpp::{
    Backend, BackendMask, CancelToken, DeviceType, Feature, Model, ModelOptions, RunOptions,
    Session, TimestampKind, devices, init_backends_with,
};

use crate::resample::TARGET_SAMPLE_RATE;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BackendSelection {
    Cpu,
    Vulkan { device_id: Option<String> },
}

/// One enumerated compute device, for diagnostics and status reporting.
/// Registry indices are deliberately omitted: they are not stable across
/// processes, and [`DeviceSummary::device_id`] is the persistent identity.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSummary {
    pub name: String,
    pub description: String,
    pub kind: String,
    pub device_type: String,
    pub device_id: Option<String>,
    pub memory_total: u64,
    pub memory_free: u64,
}

/// Enumerate the registered compute devices (CPU and, when a driver is
/// present, Vulkan) through the safe transcribe.cpp device API. Backend
/// registration completes once before enumeration; a machine without a
/// Vulkan driver simply reports no Vulkan devices.
pub fn enumerate_devices() -> Result<Vec<DeviceSummary>, String> {
    ensure_backends()?;
    Ok(devices().into_iter().map(device_summary).collect())
}

fn device_summary(device: transcribe_cpp::Device) -> DeviceSummary {
    let device_type = match device.device_type {
        DeviceType::Cpu => "cpu",
        DeviceType::Gpu => "gpu",
        DeviceType::Igpu => "igpu",
        DeviceType::Accel => "accel",
        DeviceType::Unknown => "unknown",
    };
    DeviceSummary {
        name: device.name,
        description: device.description,
        kind: device.kind,
        device_type: device_type.into(),
        device_id: device.device_id,
        memory_total: device.memory_total,
        memory_free: device.memory_free,
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TranscriptionReport {
    pub text: String,
    pub detected_language: Option<String>,
    pub audio_seconds: f64,
    pub decode_seconds: f64,
    pub real_time_factor: f64,
}

pub struct GgufModel {
    model: Model,
    session: Session,
    selection: BackendSelection,
}

impl GgufModel {
    pub fn load(path: &Path, selection: BackendSelection) -> Result<Self, String> {
        let model = load_gguf_model(path, &selection)?;
        if matches!(selection, BackendSelection::Vulkan { .. })
            && !model.supports(Feature::Cancellation)
        {
            return Err("Vulkan ASR requires native cancellation support".into());
        }
        let session = model
            .session()
            .map_err(|error| format!("could not create ASR session: {error}"))?;
        Ok(Self {
            model,
            session,
            selection,
        })
    }

    pub fn selection(&self) -> &BackendSelection {
        &self.selection
    }

    pub fn model_description(&self) -> String {
        self.model
            .device()
            .map(|device| device.description)
            .unwrap_or_else(|_| "unknown device".into())
    }

    pub fn transcribe(
        &mut self,
        samples: &[f32],
        language: &str,
        cancelled: &CancelToken,
    ) -> Result<TranscriptionReport, String> {
        validate_samples(samples)?;
        self.session.set_cancel_token(cancelled);
        let options = RunOptions {
            language: Some(language.into()),
            timestamps: TimestampKind::None,
            ..RunOptions::default()
        };
        let started = Instant::now();
        let transcript = self
            .session
            .run(samples, &options)
            .map_err(|error| format!("ASR inference failed: {error}"))?;
        if cancelled.is_cancelled() {
            return Err("ASR inference was cancelled".into());
        }
        let audio_seconds = samples.len() as f64 / f64::from(TARGET_SAMPLE_RATE);
        let decode_seconds = started.elapsed().as_secs_f64();
        Ok(TranscriptionReport {
            text: transcript.text,
            detected_language: transcript.language,
            audio_seconds,
            decode_seconds,
            real_time_factor: decode_seconds / audio_seconds,
        })
    }
}

/// Load a GGUF model on the selected backend with the strict CPU/Vulkan
/// contract shared by ASR and VAD. Role-specific checks (ASR cancellation
/// support, VAD role info) stay with the caller.
pub(crate) fn load_gguf_model(path: &Path, selection: &BackendSelection) -> Result<Model, String> {
    ensure_backends()?;
    if !path.is_file() {
        return Err(format!("GGUF model is unavailable: {}", path.display()));
    }
    let backend = match selection {
        BackendSelection::Cpu => Backend::Cpu,
        BackendSelection::Vulkan { .. } => Backend::Vulkan,
    };
    let device = match selection {
        BackendSelection::Cpu => None,
        BackendSelection::Vulkan {
            device_id: Some(device_id),
        } => Some(
            devices()
                .into_iter()
                .find(|device| {
                    device.kind.eq_ignore_ascii_case("vulkan")
                        && device.device_id.as_deref() == Some(device_id.as_str())
                })
                .ok_or_else(|| format!("selected Vulkan device is unavailable: {device_id}"))?,
        ),
        BackendSelection::Vulkan { device_id: None } => None,
    };
    let model = Model::load_with(
        path,
        &ModelOptions {
            backend,
            device,
            ..ModelOptions::default()
        },
    )
    .map_err(|error| format!("could not load GGUF model: {error}"))?;
    match selection {
        BackendSelection::Cpu if !model.backend().eq_ignore_ascii_case("cpu") => {
            return Err("strict CPU model loading selected another backend".into());
        }
        BackendSelection::Vulkan { .. }
            if !model.backend().to_ascii_lowercase().starts_with("vulkan") =>
        {
            return Err("strict Vulkan model loading selected another backend".into());
        }
        _ => {}
    }
    Ok(model)
}

fn ensure_backends() -> Result<(), String> {
    static INITIALIZED: OnceLock<Result<(), String>> = OnceLock::new();
    INITIALIZED
        .get_or_init(|| {
            let mask = BackendMask::CPU.union(BackendMask::VULKAN);
            init_backends_with(None::<&Path>, mask)
                .map_err(|error| format!("could not initialize CPU/Vulkan backends: {error}"))
        })
        .clone()
}

fn validate_samples(samples: &[f32]) -> Result<(), String> {
    if samples.is_empty() {
        return Err("cannot transcribe empty audio".into());
    }
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err("cannot transcribe non-finite audio".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inference_input_rejects_empty_and_non_finite_audio() {
        assert!(validate_samples(&[]).is_err());
        assert!(validate_samples(&[0.0, f32::INFINITY]).is_err());
        assert!(validate_samples(&[0.0, 0.1]).is_ok());
    }

    #[test]
    fn device_enumeration_reports_at_least_one_cpu_device() {
        // CPU backend modules ship with every build posture, so backend
        // initialization and CPU enumeration must succeed on any host; only
        // Vulkan devices are driver-dependent.
        let devices = enumerate_devices()
            .unwrap_or_else(|error| panic!("CPU/Vulkan backend initialization failed: {error}"));
        assert!(
            devices.iter().any(|device| device.device_type == "cpu"),
            "expected at least one CPU device, got {devices:?}"
        );
        for device in &devices {
            assert!(!device.name.is_empty());
            assert!(!device.kind.is_empty());
            assert!(!device.device_type.is_empty());
        }
    }
}
