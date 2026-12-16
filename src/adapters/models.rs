//! Explicit, verified model catalog and downloader, adapted from
//! `hex-vrc/src/model_catalog.rs` and `hex-vrc/src/model_download.rs`.
//!
//! Models are never bundled and never fetched implicitly by inference. A
//! caller must invoke [`ModelCatalogPort::prepare`] explicitly; downloads
//! stream into a unique `.partial` staging file, enforce the pinned byte cap
//! before writing past it, fsync, verify exact size + SHA-256, and only then
//! atomically promote over `var/models/<local_filename>`.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::durable::rename_atomic;
use crate::ports::{
    CancellationToken, ModelArtifactStatus, ModelCatalogPort, ModelInstallState, PortError,
};
use crate::settings::{ModelArtifactSpec, ModelRole, ModelSourceHost};

use super::verify::{VerifyError, verify_file_with_progress};

pub const WHISPER_LARGE_V3_TURBO_ID: &str = "whisper-large-v3-turbo";
pub const WHISPER_LARGE_V3_TURBO_Q8_0_FILE: &str = "whisper-large-v3-turbo-Q8_0.gguf";
pub const WHISPER_LARGE_V3_TURBO_Q8_0_BYTES: u64 = 886_381_824;
pub const WHISPER_LARGE_V3_TURBO_Q8_0_SHA256: &str =
    "d5e65f2b0828802ae2c231673d31982cebe3a778c95d9494a9f3efee6bd17448";

const WHISPER_HF_REPOSITORY: &str = "handy-computer/whisper-large-v3-turbo-gguf";
const WHISPER_HF_REVISION: &str = "d222c9f621c1128299248f2ded4d8a1820519780";
const WHISPER_MODELSCOPE_REPOSITORY: &str = "fzcfweasdferttggpng/speech-models";
const WHISPER_MODELSCOPE_REVISION: &str = "1d64ce142a05e1a8046ef9e155cdad28cd4ccf99";
const WHISPER_MODELSCOPE_REMOTE_PATH: &str =
    "whisper/whisper-large-v3-turbo/gguf/Q8_0/whisper-large-v3-turbo-Q8_0.gguf";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const MAX_STAGING_ATTEMPTS: u32 = 16;
const STALE_STAGING_AGE: Duration = Duration::from_hours(24);

/// Default speech-to-text artifact (`whisper-large-v3-turbo` `Q8_0`) pinned to
/// the verified Hugging Face or `ModelScope` mirror. Both mirrors carry the
/// exact same [`WHISPER_LARGE_V3_TURBO_Q8_0_BYTES`] and SHA-256.
pub fn whisper_large_v3_turbo_q8_0(host: ModelSourceHost) -> ModelArtifactSpec {
    let (repository, revision, remote_path) = match host {
        ModelSourceHost::HuggingFace => (
            WHISPER_HF_REPOSITORY,
            WHISPER_HF_REVISION,
            WHISPER_LARGE_V3_TURBO_Q8_0_FILE,
        ),
        ModelSourceHost::ModelScope => (
            WHISPER_MODELSCOPE_REPOSITORY,
            WHISPER_MODELSCOPE_REVISION,
            WHISPER_MODELSCOPE_REMOTE_PATH,
        ),
    };
    ModelArtifactSpec {
        id: WHISPER_LARGE_V3_TURBO_ID.to_owned(),
        role: ModelRole::SpeechToText,
        repository: repository.to_owned(),
        revision: revision.to_owned(),
        remote_path: remote_path.to_owned(),
        local_filename: WHISPER_LARGE_V3_TURBO_Q8_0_FILE.to_owned(),
        byte_size: WHISPER_LARGE_V3_TURBO_Q8_0_BYTES,
        sha256: WHISPER_LARGE_V3_TURBO_Q8_0_SHA256.to_owned(),
        encoder_family: None,
    }
}

/// Streaming downloader seam so catalog tests run against local fixtures
/// without external network access.
pub trait ModelDownloader: Send + Sync {
    fn download(
        &self,
        url: &str,
        spec: &ModelArtifactSpec,
        destination: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), PortError>;
}

/// Explicit catalog of verified artifacts rooted directly in `var/models`.
pub struct ModelCatalog {
    models_dir: PathBuf,
    known: Vec<ModelArtifactSpec>,
    downloader: Arc<dyn ModelDownloader>,
}

impl ModelCatalog {
    pub fn new(models_dir: impl Into<PathBuf>, known: Vec<ModelArtifactSpec>) -> Self {
        Self::with_downloader(models_dir, known, Arc::new(UreqModelDownloader))
    }

    pub fn with_default_stt(models_dir: impl Into<PathBuf>) -> Self {
        Self::new(
            models_dir,
            vec![whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace)],
        )
    }

    pub fn with_default_diarization(models_dir: impl Into<PathBuf>) -> Self {
        Self::new(
            models_dir,
            vec![
                crate::adapters::sortformer::model::nemotron_3_diarization_q8_0(
                    ModelSourceHost::HuggingFace,
                ),
            ],
        )
    }

    /// Catalog of all three verified built-in artifacts (Sortformer diarization,
    /// Whisper STT, and ECAPA-TDNN embeddings). Models are never bundled.
    pub fn with_default_models(models_dir: impl Into<PathBuf>) -> Result<Self, PortError> {
        Ok(Self::new(
            models_dir,
            vec![
                crate::adapters::sortformer::model::nemotron_3_diarization_q8_0(
                    ModelSourceHost::HuggingFace,
                ),
                whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace),
                crate::adapters::voice_detect::ecapa_tdnn_spec(ModelSourceHost::HuggingFace)?,
            ],
        ))
    }

    pub fn with_downloader(
        models_dir: impl Into<PathBuf>,
        known: Vec<ModelArtifactSpec>,
        downloader: Arc<dyn ModelDownloader>,
    ) -> Self {
        Self {
            models_dir: models_dir.into(),
            known,
            downloader,
        }
    }

    pub fn local_path(&self, spec: &ModelArtifactSpec) -> Result<PathBuf, PortError> {
        spec.validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        Ok(self.models_dir.join(&spec.local_filename))
    }

    /// Resolve the pinned repository/revision/path for `host`. Known built-in
    /// artifacts always use their verified per-host mirror mapping, so picking
    /// `ModelScope` never accidentally queries a Hugging Face-only repository.
    pub(crate) fn source_for(spec: &ModelArtifactSpec, host: ModelSourceHost) -> ModelArtifactSpec {
        if spec.id == WHISPER_LARGE_V3_TURBO_ID && spec.sha256 == WHISPER_LARGE_V3_TURBO_Q8_0_SHA256
        {
            let mut mirror = whisper_large_v3_turbo_q8_0(host);
            mirror.local_filename.clone_from(&spec.local_filename);
            return mirror;
        }
        if crate::adapters::sortformer::model::is_verified_nemotron_q8_0(spec) {
            let mut mirror = crate::adapters::sortformer::model::nemotron_3_diarization_q8_0(host);
            mirror.local_filename.clone_from(&spec.local_filename);
            return mirror;
        }
        if spec.id == crate::adapters::voice_detect::ECAPA_ARTIFACT_ID
            && spec.sha256 == crate::adapters::voice_detect::ECAPA_SHA256
            && let Ok(mut mirror) = crate::adapters::voice_detect::ecapa_tdnn_spec(host)
        {
            mirror.local_filename.clone_from(&spec.local_filename);
            return mirror;
        }
        spec.clone()
    }

    pub fn download_url(spec: &ModelArtifactSpec, host: ModelSourceHost) -> String {
        let remote = spec.remote_path.trim_matches('/');
        match host {
            ModelSourceHost::HuggingFace => format!(
                "{}/{}/resolve/{}/{}",
                host.base_url(),
                spec.repository,
                spec.revision,
                remote
            ),
            ModelSourceHost::ModelScope => format!(
                "{}/models/{}/resolve/{}/{}",
                host.base_url(),
                spec.repository,
                spec.revision,
                remote
            ),
        }
    }

    fn inspect(
        &self,
        spec: &ModelArtifactSpec,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<ModelInstallState, PortError> {
        let path = self.local_path(spec)?;
        if !path.is_file() {
            return Ok(ModelInstallState::Missing);
        }
        match verify_file_with_progress(&path, spec, cancelled, &mut |_| {}) {
            Ok(_) => Ok(ModelInstallState::Ready),
            Err(VerifyError::Cancelled) => Err(PortError::Cancelled),
            Err(error) => Ok(ModelInstallState::Corrupt {
                reason: error.to_string(),
            }),
        }
    }
}

impl ModelCatalogPort for ModelCatalog {
    fn list(&self) -> Result<Vec<ModelArtifactStatus>, PortError> {
        self.known
            .iter()
            .map(|spec| {
                let local_path = self.local_path(spec)?;
                let state = self.inspect(spec, &|| false)?;
                Ok(ModelArtifactStatus {
                    spec: spec.clone(),
                    local_path,
                    state,
                })
            })
            .collect()
    }

    fn verify(&self, spec: &ModelArtifactSpec) -> Result<ModelArtifactStatus, PortError> {
        let local_path = self.local_path(spec)?;
        let state = self.inspect(spec, &|| false)?;
        Ok(ModelArtifactStatus {
            spec: spec.clone(),
            local_path,
            state,
        })
    }

    fn prepare(
        &self,
        spec: &ModelArtifactSpec,
        host: ModelSourceHost,
        cancellation: CancellationToken,
    ) -> Result<ModelArtifactStatus, PortError> {
        cancellation.check()?;
        let effective = Self::source_for(spec, host);
        effective
            .validate()
            .map_err(|error| PortError::InvalidConfiguration(error.to_string()))?;
        let destination = self.local_path(&effective)?;
        validate_destination(&destination)?;
        let cancelled = || cancellation.is_cancelled();
        if destination.is_file()
            && verify_file_with_progress(&destination, &effective, &cancelled, &mut |_| {}).is_ok()
        {
            return Ok(ModelArtifactStatus {
                spec: effective,
                local_path: destination,
                state: ModelInstallState::Ready,
            });
        }
        cancellation.check()?;
        fs::create_dir_all(&self.models_dir).map_err(|error| {
            PortError::Io(format!("could not create the models directory: {error}"))
        })?;
        let url = Self::download_url(&effective, host);
        self.downloader
            .download(&url, &effective, &destination, &cancelled)?;
        cancellation.check()?;
        // Defense in depth: never report Ready unless the final installed
        // file itself passes the exact size + SHA-256 gate.
        verify_file_with_progress(&destination, &effective, &cancelled, &mut |_| {}).map_err(
            |error| match error {
                VerifyError::Cancelled => PortError::Cancelled,
                VerifyError::Io(error) => {
                    PortError::Io(format!("post-download verification failed: {error}"))
                }
                VerifyError::Size { .. } | VerifyError::Hash { .. } => PortError::Backend(
                    "installed model failed post-download size/SHA-256 verification".to_owned(),
                ),
            },
        )?;
        Ok(ModelArtifactStatus {
            spec: effective,
            local_path: destination,
            state: ModelInstallState::Ready,
        })
    }
}

/// Default HTTPS downloader using the operating system's native TLS roots
/// (`SChannel` on Windows), adapted from `hex-vrc/src/model_download.rs`.
#[derive(Clone, Copy, Debug, Default)]
pub struct UreqModelDownloader;

impl ModelDownloader for UreqModelDownloader {
    fn download(
        &self,
        url: &str,
        spec: &ModelArtifactSpec,
        destination: &Path,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<(), PortError> {
        validate_destination(destination)?;
        if cancelled() {
            return Err(PortError::Cancelled);
        }
        let parent = destination
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)
            .map_err(|error| PortError::Io(format!("could not create model directory: {error}")))?;

        let agent = build_agent();
        let mut response = agent
            .get(url)
            .call()
            .map_err(|error| map_ureq_error(&error))?;
        if cancelled() {
            return Err(PortError::Cancelled);
        }
        if let Some(content_length) = response.body().content_length()
            && content_length != spec.byte_size
        {
            return Err(PortError::Backend(format!(
                "model size mismatch: expected {}, got {content_length}",
                spec.byte_size
            )));
        }

        sweep_stale_staging(destination, STALE_STAGING_AGE);
        let (staging, mut file) = create_staging(destination)?;
        let mut guard = StagingGuard::new(staging);
        stream_body(&mut response, &mut file, spec, cancelled)?;
        file.sync_all().map_err(|error| {
            PortError::Io(format!("could not flush model staging file: {error}"))
        })?;
        drop(file);
        verify_file_with_progress(guard.path(), spec, cancelled, &mut |_| {}).map_err(|error| {
            match error {
                VerifyError::Cancelled => PortError::Cancelled,
                VerifyError::Io(error) => {
                    PortError::Io(format!("model verification failed: {error}"))
                }
                VerifyError::Size { expected, actual } => PortError::Backend(format!(
                    "model size mismatch: expected {expected}, got {actual}"
                )),
                VerifyError::Hash { .. } => PortError::Backend(
                    "downloaded model SHA-256 does not match the pinned digest".to_owned(),
                ),
            }
        })?;
        rename_atomic(guard.path(), destination)
            .map_err(|error| PortError::Io(format!("could not promote verified model: {error}")))?;
        guard.disarm();
        Ok(())
    }
}

fn build_agent() -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .user_agent(concat!("prototype-1/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn map_ureq_error(error: &ureq::Error) -> PortError {
    match error {
        ureq::Error::StatusCode(status) => {
            PortError::Backend(format!("model download failed with HTTP status {status}"))
        }
        ureq::Error::Timeout(_) => PortError::Timeout("model download timed out".to_owned()),
        // Never forward raw transport strings: they can embed full request
        // URLs or OS path details. Status/timeout stay distinct above.
        ureq::Error::Io(_) => PortError::Backend("model download I/O failed".to_owned()),
        _ => PortError::Backend("model download transport failed".to_owned()),
    }
}

fn map_body_io_error(error: io::Error) -> PortError {
    if let Some(inner) = error.into_inner()
        && let Ok(ureq_error) = inner.downcast::<ureq::Error>()
    {
        return map_ureq_error(&ureq_error);
    }
    PortError::Backend("model download stream failed".to_owned())
}

fn stream_body(
    response: &mut ureq::http::Response<ureq::Body>,
    file: &mut File,
    spec: &ModelArtifactSpec,
    cancelled: &dyn Fn() -> bool,
) -> Result<(), PortError> {
    let mut reader = response.body_mut().as_reader();
    let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
    let mut written = 0_u64;
    loop {
        if cancelled() {
            return Err(PortError::Cancelled);
        }
        let read = reader.read(&mut buffer).map_err(map_body_io_error)?;
        if read == 0 {
            break;
        }
        let chunk =
            u64::try_from(read).map_err(|_| PortError::Backend("model size overflow".into()))?;
        let total = written
            .checked_add(chunk)
            .ok_or_else(|| PortError::Backend("model size overflow".into()))?;
        if total > spec.byte_size {
            return Err(PortError::Backend(format!(
                "model size mismatch: expected {}, got {total}",
                spec.byte_size
            )));
        }
        file.write_all(&buffer[..read]).map_err(|error| {
            PortError::Io(format!("could not write model staging file: {error}"))
        })?;
        written = total;
    }
    if written != spec.byte_size {
        return Err(PortError::Backend(format!(
            "model size mismatch: expected {}, got {written}",
            spec.byte_size
        )));
    }
    Ok(())
}

fn validate_destination(destination: &Path) -> Result<(), PortError> {
    let file_name = destination.file_name().and_then(|name| name.to_str());
    match file_name {
        Some(name) if !name.is_empty() && name != "." && name != ".." => {}
        _ => {
            return Err(PortError::InvalidConfiguration(
                "model destination must name a file".to_owned(),
            ));
        }
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(PortError::InvalidConfiguration(
            "model destination symlinks are refused".to_owned(),
        )),
        Ok(metadata) if metadata.is_dir() => Err(PortError::InvalidConfiguration(
            "model destination is a directory".to_owned(),
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(PortError::Io(format!(
            "could not inspect model destination: {error}"
        ))),
    }
}

fn create_staging(destination: &Path) -> Result<(PathBuf, File), PortError> {
    for _ in 0..MAX_STAGING_ATTEMPTS {
        let staging = staging_path(destination);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
        {
            Ok(file) => return Ok((staging, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(PortError::Io(format!("could not stage model: {error}"))),
        }
    }
    Err(PortError::Io(
        "could not allocate a unique model staging file".to_owned(),
    ))
}

fn staging_path(destination: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.partial", std::process::id(), sequence));
    destination.with_file_name(name)
}

fn sweep_stale_staging(destination: &Path, maximum_age: Duration) {
    let Some(parent) = destination.parent() else {
        return;
    };
    let Some(name) = destination.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let prefix = format!("{name}.");
    let current_pid = std::process::id().to_string();
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.starts_with(&prefix)
            || !name.ends_with(".partial")
            || name.contains(&format!(".{current_pid}."))
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > maximum_age);
        if stale {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Removes the staging file unless the download was promoted successfully.
struct StagingGuard {
    path: PathBuf,
    armed: bool,
}

impl StagingGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

    use super::*;
    use sha2::{Digest, Sha256};
    use std::net::TcpListener;
    use std::thread;
    use tempfile::tempdir;

    fn small_spec(contents: &[u8]) -> ModelArtifactSpec {
        ModelArtifactSpec {
            id: "small-stt".to_owned(),
            role: ModelRole::SpeechToText,
            repository: "owner/models".to_owned(),
            revision: "a".repeat(40),
            remote_path: "small.gguf".to_owned(),
            local_filename: "small.gguf".to_owned(),
            byte_size: contents.len() as u64,
            sha256: format!("{:x}", Sha256::digest(contents)),
            encoder_family: None,
        }
    }

    #[test]
    fn default_whisper_spec_is_pinned_for_both_mirrors() {
        for host in [ModelSourceHost::HuggingFace, ModelSourceHost::ModelScope] {
            let spec = whisper_large_v3_turbo_q8_0(host);
            assert!(spec.validate().is_ok());
            assert_eq!(spec.byte_size, 886_381_824);
            assert_eq!(
                spec.sha256,
                "d5e65f2b0828802ae2c231673d31982cebe3a778c95d9494a9f3efee6bd17448"
            );
        }
        let hf = ModelCatalog::download_url(
            &whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace),
            ModelSourceHost::HuggingFace,
        );
        let ms = ModelCatalog::download_url(
            &whisper_large_v3_turbo_q8_0(ModelSourceHost::ModelScope),
            ModelSourceHost::ModelScope,
        );
        assert_eq!(
            hf,
            "https://huggingface.co/handy-computer/whisper-large-v3-turbo-gguf/resolve/d222c9f621c1128299248f2ded4d8a1820519780/whisper-large-v3-turbo-Q8_0.gguf"
        );
        assert_eq!(
            ms,
            "https://modelscope.cn/models/fzcfweasdferttggpng/speech-models/resolve/1d64ce142a05e1a8046ef9e155cdad28cd4ccf99/whisper/whisper-large-v3-turbo/gguf/Q8_0/whisper-large-v3-turbo-Q8_0.gguf"
        );
    }

    #[test]
    fn modelscope_prepare_uses_verified_mirror_for_hf_configured_default() {
        let dir = tempdir().unwrap();
        let catalog = ModelCatalog::with_default_stt(dir.path());
        let hf_spec = whisper_large_v3_turbo_q8_0(ModelSourceHost::HuggingFace);
        let ms_spec = ModelCatalog::source_for(&hf_spec, ModelSourceHost::ModelScope);
        assert_eq!(ms_spec.repository, WHISPER_MODELSCOPE_REPOSITORY);
        assert_eq!(ms_spec.sha256, hf_spec.sha256);
        assert_eq!(
            catalog.local_path(&hf_spec).unwrap(),
            catalog.local_path(&ms_spec).unwrap()
        );
    }

    struct CopyDownloader(&'static [u8]);

    impl ModelDownloader for CopyDownloader {
        fn download(
            &self,
            _url: &str,
            _spec: &ModelArtifactSpec,
            destination: &Path,
            _cancelled: &dyn Fn() -> bool,
        ) -> Result<(), PortError> {
            let staging = staging_path(destination);
            fs::write(&staging, self.0).unwrap();
            rename_atomic(&staging, destination).unwrap();
            Ok(())
        }
    }

    #[test]
    fn catalog_reports_missing_then_prepares_verified_bytes_without_redownload() {
        let dir = tempdir().unwrap();
        let payload = b"verified-weights";
        let spec = small_spec(payload);
        let catalog = ModelCatalog::with_downloader(
            dir.path(),
            vec![spec.clone()],
            Arc::new(CopyDownloader(payload)),
        );
        assert_eq!(catalog.list().unwrap()[0].state, ModelInstallState::Missing);
        let ready = catalog
            .prepare(
                &spec,
                ModelSourceHost::HuggingFace,
                CancellationToken::new(),
            )
            .unwrap();
        assert_eq!(ready.state, ModelInstallState::Ready);
        // Corrupt on disk: verify reports Corrupt with a bounded reason.
        fs::write(&ready.local_path, b"corrupt-bytes!").unwrap();
        assert!(matches!(
            catalog.verify(&spec).unwrap().state,
            ModelInstallState::Corrupt { .. }
        ));
    }

    #[test]
    fn catalog_prepare_rejects_a_downloader_that_writes_unverified_bytes() {
        let dir = tempdir().unwrap();
        let spec = small_spec(b"expected-weights");
        let catalog = ModelCatalog::with_downloader(
            dir.path(),
            vec![spec.clone()],
            Arc::new(CopyDownloader(b"tampered")),
        );
        let result = catalog.prepare(
            &spec,
            ModelSourceHost::HuggingFace,
            CancellationToken::new(),
        );
        assert!(matches!(result, Err(PortError::Backend(_))));
        assert!(matches!(
            catalog.verify(&spec).unwrap().state,
            ModelInstallState::Corrupt { .. }
        ));
    }

    fn serve_once(
        listener: TcpListener,
        body: Vec<u8>,
        declared_len: usize,
    ) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 1024];
            let _ = stream.read(&mut request);
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {declared_len}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&body).unwrap();
        })
    }

    #[test]
    fn ureq_downloader_streams_verifies_and_promotes_atomically() {
        let dir = tempdir().unwrap();
        let payload = b"local-http-verified-gguf".to_vec();
        let spec = small_spec(&payload);
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve_once(listener, payload.clone(), payload.len());
        let destination = dir.path().join("small.gguf");
        UreqModelDownloader
            .download(
                &format!("http://{address}/small.gguf"),
                &spec,
                &destination,
                &|| false,
            )
            .unwrap();
        server.join().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), payload);
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no .partial file left behind"
        );
    }

    #[test]
    fn ureq_downloader_rejects_hash_mismatch_and_keeps_existing_model() {
        let dir = tempdir().unwrap();
        let destination = dir.path().join("small.gguf");
        fs::write(&destination, b"previous-good").unwrap();
        let mut spec = small_spec(b"tampered");
        spec.byte_size = 8;
        spec.sha256 = format!("{:x}", Sha256::digest(b"tampered"));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve_once(listener, b"badbytes".to_vec(), 8);
        let result = UreqModelDownloader.download(
            &format!("http://{address}/small.gguf"),
            &spec,
            &destination,
            &|| false,
        );
        server.join().unwrap();
        assert!(matches!(result, Err(PortError::Backend(_))));
        assert_eq!(fs::read(&destination).unwrap(), b"previous-good");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn ureq_downloader_honors_cancellation_before_network() {
        let dir = tempdir().unwrap();
        let spec = small_spec(b"weights");
        let destination = dir.path().join("small.gguf");
        let result =
            UreqModelDownloader
                .download("http://127.0.0.1:1/unused", &spec, &destination, &|| true);
        assert_eq!(result, Err(PortError::Cancelled));
        assert!(!destination.exists());
    }
}
