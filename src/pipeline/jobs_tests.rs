#![allow(clippy::unwrap_used)]

use std::sync::{Condvar, Mutex};

use super::*;
use crate::domain::{EncoderFamily, SpeakerAttribution, SpeakerSlot, TimeSpan};
use crate::ports::{EmbeddingRequest, SttRequest, SttResult, VoiceEmbedding};
use crate::settings::{AppSettings, ComputeBackend, ModelArtifactSpec};

struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}

impl Gate {
    fn wait(&self) {
        let open = self.open.lock().unwrap();
        let _ = self
            .changed
            .wait_timeout_while(open, Duration::from_secs(5), |open| !*open)
            .unwrap();
    }

    fn open(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }
}

struct GatedStt(Arc<Gate>);
struct GatedEmbeddings(Arc<Gate>);

impl SpeechToTextPort for GatedStt {
    fn transcribe(
        &self,
        request: SttRequest,
        _cancellation: CancellationToken,
    ) -> Result<SttResult, PortError> {
        self.0.wait();
        Ok(SttResult {
            utterance_id: request.utterance_id,
            text: "done".to_owned(),
        })
    }
}

impl EmbeddingPort for GatedEmbeddings {
    fn embed(
        &self,
        request: EmbeddingRequest,
        _cancellation: CancellationToken,
    ) -> Result<VoiceEmbedding, PortError> {
        self.0.wait();
        Ok(VoiceEmbedding {
            utterance_id: request.utterance_id,
            encoder_family: EncoderFamily::new("test:family").unwrap(),
            vector: vec![1.0],
        })
    }
}

fn model(role: crate::settings::ModelRole) -> ModelArtifactSpec {
    ModelArtifactSpec {
        id: format!("test-{role:?}"),
        role,
        repository: "owner/models".to_owned(),
        revision: "a".repeat(40),
        remote_path: "model.gguf".to_owned(),
        local_filename: format!("{role:?}.gguf"),
        byte_size: 64,
        sha256: "b".repeat(64),
        encoder_family: (role == crate::settings::ModelRole::Embeddings)
            .then(|| EncoderFamily::new("test:family").unwrap()),
    }
}

#[test]
fn idle_supervisor_still_drains_results_from_just_reaped_workers() {
    let gate = Arc::new(Gate {
        open: Mutex::new(false),
        changed: Condvar::new(),
    });
    let stt: Arc<dyn SpeechToTextPort> = Arc::new(GatedStt(Arc::clone(&gate)));
    let embeddings: Arc<dyn EmbeddingPort> = Arc::new(GatedEmbeddings(Arc::clone(&gate)));
    let stt_model = model(crate::settings::ModelRole::SpeechToText);
    let embedding_model = model(crate::settings::ModelRole::Embeddings);
    let mut settings = AppSettings::default();
    settings.native.backend = ComputeBackend::Cpu;
    settings.models.diarization = Some(model(crate::settings::ModelRole::Diarization));
    settings.models.stt = Some(stt_model.clone());
    settings.models.embeddings = Some(embedding_model.clone());
    let admission = ResourceAdmission::new(&settings, AdmissionConfig::default()).unwrap();
    let permit = admission.try_acquire().unwrap();
    let ready = ReadyUtterance {
        id: UtteranceId(1),
        span: TimeSpan::new(0, 100).unwrap(),
        attribution: SpeakerAttribution::SlotOnly {
            slot: SpeakerSlot::new(0).unwrap(),
        },
    };
    let mut supervisor = JobSupervisor::new(4);
    supervisor
        .dispatch(
            &ready,
            vec![0.0; 1_600],
            DispatchPorts {
                stt_model: &stt_model,
                embedding_model: &embedding_model,
                source_language: None,
                permit,
                admission: &admission,
                stt: &stt,
                embeddings: &embeddings,
                cancelled: &CancellationToken::new(),
            },
        )
        .unwrap();
    gate.open();

    let deadline = Instant::now() + Duration::from_secs(5);
    while !supervisor.is_idle() && Instant::now() < deadline {
        supervisor.reap_finished();
        thread::yield_now();
    }
    assert!(supervisor.is_idle(), "gated workers did not finish");

    // Both sends precede the remaining=0 transition. The supervisor is
    // already empty on entry, but both queued completions must still drain.
    let mut messages = Vec::new();
    assert!(
        supervisor.wait_idle_until(Instant::now() + Duration::from_secs(5), |message| {
            messages.push(message);
        })
    );
    assert_eq!(messages.len(), 2, "queued completions were stranded");
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, JobMessage::Stt { .. }))
    );
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, JobMessage::Embedding { .. }))
    );
    assert!(supervisor.drain().is_empty());
}
