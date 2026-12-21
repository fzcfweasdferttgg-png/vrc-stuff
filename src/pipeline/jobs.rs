//! Independent bounded STT and embedding job execution per [`UtteranceId`].
//!
//! Once an utterance passes resource admission, its STT and embedding calls
//! start on separate worker threads with no sequential barrier between them.
//! Overlapping segments run STT on the mixed audio without identity guessing.
//! Every result is tagged by exact `UtteranceId`; duplicates and late results
//! are discarded, and shutdown never waits past its deadline.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::domain::UtteranceId;
use crate::ports::{
    CancellationToken, EmbeddingPort, EmbeddingRequest, PortError, SpeechToTextPort, SttRequest,
    SttResult, VoiceEmbedding,
};
use crate::settings::ModelArtifactSpec;

use super::admission::{AdmissionPermit, ResourceAdmission};
use super::assembler::ReadyUtterance;

#[derive(Debug)]
pub enum JobMessage {
    Stt {
        utterance_id: UtteranceId,
        result: Result<SttResult, PortError>,
    },
    Embedding {
        utterance_id: UtteranceId,
        result: Result<VoiceEmbedding, PortError>,
    },
}

impl JobMessage {
    pub fn utterance_id(&self) -> UtteranceId {
        match self {
            Self::Stt { utterance_id, .. } | Self::Embedding { utterance_id, .. } => *utterance_id,
        }
    }
}

#[derive(Debug)]
struct InFlightJob {
    started: Instant,
    cancel: CancellationToken,
    remaining: Arc<AtomicUsize>,
    handles: Vec<JoinHandle<()>>,
    _permit: AdmissionPermit,
}

/// Ports, models, and admission context for dispatching one utterance's jobs.
pub struct DispatchPorts<'a> {
    pub stt_model: &'a ModelArtifactSpec,
    pub embedding_model: &'a ModelArtifactSpec,
    pub source_language: Option<String>,
    pub permit: AdmissionPermit,
    pub admission: &'a Arc<ResourceAdmission>,
    pub stt: &'a Arc<dyn SpeechToTextPort>,
    pub embeddings: &'a Arc<dyn EmbeddingPort>,
    pub cancelled: &'a CancellationToken,
}

/// Tracks in-flight STT/embedding jobs and deduplicates terminal results.
#[derive(Debug)]
pub struct JobSupervisor {
    result_tx: SyncSender<JobMessage>,
    result_rx: Receiver<JobMessage>,
    in_flight: BTreeMap<UtteranceId, InFlightJob>,
    finished_stt: BTreeSet<UtteranceId>,
    finished_embedding: BTreeSet<UtteranceId>,
}

impl JobSupervisor {
    pub fn new(queue_capacity: usize) -> Self {
        let (result_tx, result_rx) = mpsc::sync_channel(queue_capacity.max(4));
        Self {
            result_tx,
            result_rx,
            in_flight: BTreeMap::new(),
            finished_stt: BTreeSet::new(),
            finished_embedding: BTreeSet::new(),
        }
    }

    pub fn is_idle(&self) -> bool {
        self.in_flight.is_empty()
    }

    pub fn dispatch(
        &mut self,
        ready: &ReadyUtterance,
        pcm: Vec<f32>,
        ports: DispatchPorts<'_>,
    ) -> Result<(), PortError> {
        if self.in_flight.contains_key(&ready.id) {
            return Err(PortError::Backend(format!(
                "duplicate dispatch for utterance {}",
                ready.id
            )));
        }
        ports.cancelled.check()?;
        let job_cancel = CancellationToken::new();
        let remaining = Arc::new(AtomicUsize::new(if ready.attribution.is_overlapping() {
            1
        } else {
            2
        }));
        let mut handles = Vec::with_capacity(2);

        let stt_handle = spawn_stt_worker(
            ready.id,
            ready.span,
            pcm.clone(),
            ports.stt_model,
            ports.admission,
            ports.source_language,
            ports.stt,
            &job_cancel,
            &self.result_tx,
            &remaining,
        );
        match stt_handle {
            Ok(handle) => handles.push(handle),
            Err(error) => {
                job_cancel.cancel();
                return Err(error);
            }
        }

        if !ready.attribution.is_overlapping() {
            let embedding_handle = spawn_embedding_worker(
                ready.id,
                ready.span,
                pcm,
                ports.embedding_model,
                ports.admission,
                ports.embeddings,
                &job_cancel,
                &self.result_tx,
                &remaining,
            );
            match embedding_handle {
                Ok(handle) => handles.push(handle),
                Err(error) => {
                    remaining.fetch_sub(1, Ordering::AcqRel);
                    job_cancel.cancel();
                    self.in_flight.insert(
                        ready.id,
                        InFlightJob {
                            started: Instant::now(),
                            cancel: job_cancel,
                            remaining,
                            handles,
                            _permit: ports.permit,
                        },
                    );
                    return Err(error);
                }
            }
        }

        self.in_flight.insert(
            ready.id,
            InFlightJob {
                started: Instant::now(),
                cancel: job_cancel,
                remaining,
                handles,
                _permit: ports.permit,
            },
        );
        Ok(())
    }

    /// Drain all currently queued job completions without blocking.
    pub fn drain(&self) -> Vec<JobMessage> {
        let mut messages = Vec::new();
        while let Ok(message) = self.result_rx.try_recv() {
            messages.push(message);
        }
        messages
    }

    /// Filter out duplicate or already-terminal completions for an utterance.
    pub fn accept_fresh(&mut self, message: &JobMessage) -> bool {
        match message {
            JobMessage::Stt { utterance_id, .. } => self.finished_stt.insert(*utterance_id),
            JobMessage::Embedding { utterance_id, .. } => {
                self.finished_embedding.insert(*utterance_id)
            }
        }
    }

    /// Cancel any job exceeding `timeout` and return the timed-out IDs.
    pub fn expire(&mut self, timeout: Duration) -> Vec<UtteranceId> {
        let mut expired = Vec::new();
        for (id, job) in &mut self.in_flight {
            if job.started.elapsed() > timeout && !job.cancel.is_cancelled() {
                job.cancel.cancel();
                expired.push(*id);
            }
        }
        expired
    }

    pub fn cancel_all(&mut self) {
        for job in self.in_flight.values() {
            job.cancel.cancel();
        }
    }

    /// Join worker threads that have fully finished; never blocks on a hung
    /// native call. Permits are released only once both stage threads exit.
    pub fn reap_finished(&mut self) {
        let finished: Vec<UtteranceId> = self
            .in_flight
            .iter()
            .filter(|(_, job)| job.remaining.load(Ordering::Acquire) == 0)
            .map(|(id, _)| *id)
            .collect();
        for id in finished {
            if let Some(mut job) = self.in_flight.remove(&id) {
                for handle in job.handles.drain(..) {
                    if handle.is_finished() {
                        let _ = handle.join();
                    } else {
                        drop(handle);
                    }
                }
            }
        }
    }

    /// Wait for all in-flight jobs until `deadline`, draining completions via
    /// `on_message`. Returns `false` if the deadline expired with work left.
    pub fn wait_idle_until(
        &mut self,
        deadline: Instant,
        mut on_message: impl FnMut(JobMessage),
    ) -> bool {
        loop {
            for message in self.drain() {
                on_message(message);
            }
            self.reap_finished();
            if self.in_flight.is_empty() {
                // A worker sends before decrementing `remaining`. If that send
                // lands between the drain above and reap_finished, the job has
                // just disappeared while its result remains queued. Drain once
                // more before declaring the supervisor idle.
                for message in self.drain() {
                    on_message(message);
                }
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(2).min(deadline.saturating_duration_since(now)));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_stt_worker(
    utterance_id: UtteranceId,
    span: crate::domain::TimeSpan,
    pcm: Vec<f32>,
    model: &ModelArtifactSpec,
    admission: &Arc<ResourceAdmission>,
    source_language: Option<String>,
    stt: &Arc<dyn SpeechToTextPort>,
    cancel: &CancellationToken,
    result_tx: &SyncSender<JobMessage>,
    remaining: &Arc<AtomicUsize>,
) -> Result<JoinHandle<()>, PortError> {
    let request = SttRequest {
        utterance_id,
        span,
        pcm,
        model: model.clone(),
        backend: admission.backend(),
        vulkan_device: admission.vulkan_device(),
        source_language,
    };
    let worker_stt = Arc::clone(stt);
    let worker_cancel = cancel.clone();
    let worker_tx = result_tx.clone();
    let worker_remaining = Arc::clone(remaining);
    thread::Builder::new()
        .name(format!("p1-stt-{}", utterance_id.0))
        .spawn(move || {
            let result = worker_stt.transcribe(request, worker_cancel);
            let _ = worker_tx.send(JobMessage::Stt {
                utterance_id,
                result,
            });
            worker_remaining.fetch_sub(1, Ordering::AcqRel);
        })
        .map_err(|error| PortError::Backend(format!("could not spawn STT job: {error}")))
}

#[allow(clippy::too_many_arguments)]
fn spawn_embedding_worker(
    utterance_id: UtteranceId,
    span: crate::domain::TimeSpan,
    pcm: Vec<f32>,
    model: &ModelArtifactSpec,
    admission: &Arc<ResourceAdmission>,
    embeddings: &Arc<dyn EmbeddingPort>,
    cancel: &CancellationToken,
    result_tx: &SyncSender<JobMessage>,
    remaining: &Arc<AtomicUsize>,
) -> Result<JoinHandle<()>, PortError> {
    let request = EmbeddingRequest {
        utterance_id,
        span,
        pcm,
        model: model.clone(),
        backend: admission.backend(),
        vulkan_device: admission.vulkan_device(),
    };
    let worker_embeddings = Arc::clone(embeddings);
    let worker_cancel = cancel.clone();
    let worker_tx = result_tx.clone();
    let worker_remaining = Arc::clone(remaining);
    thread::Builder::new()
        .name(format!("p1-embed-{}", utterance_id.0))
        .spawn(move || {
            let result = worker_embeddings.embed(request, worker_cancel);
            let _ = worker_tx.send(JobMessage::Embedding {
                utterance_id,
                result,
            });
            worker_remaining.fetch_sub(1, Ordering::AcqRel);
        })
        .map_err(|error| PortError::Backend(format!("could not spawn embedding job: {error}")))
}
