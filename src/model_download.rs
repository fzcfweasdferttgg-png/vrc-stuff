//! Explicit GGUF model downloads with pinned sources and exact verification.
//!
//! Model preparation is explicit and never hidden inside transcription; the
//! portable package ships no models. A download streams into a unique
//! `.partial` staging file next to the destination, enforces the pinned byte
//! count while streaming (before any byte past the cap is written), fsyncs,
//! verifies exact size and SHA-256 through [`verify_file`], and only then
//! atomically promotes the staging file over the destination. A previously
//! installed model therefore stays usable until its verified replacement is
//! complete. Handled failures clean staging; crash-orphaned partial files older
//! than 24 hours are swept on a later attempt without touching active writers.
//!
//! Sources are pinned per provider: Hugging Face and ModelScope each map an
//! immutable commit revision plus filename to the same [`ArtifactSpec`]. A
//! provider is an explicit source preference, never permission to substitute
//! different bytes, so every mapping must verify against the identical size
//! and SHA-256.
//!
//! Resume of interrupted downloads is deliberately omitted. Staging names are
//! unique per attempt, so a crashed or cancelled attempt can never be mistaken
//! for a valid prefix, and correctness of the verified promotion comes first.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use crate::artifact::{ArtifactSpec, Verification, VerifyError, verify_file_with_progress};
use crate::durable::rename_atomic;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const STREAM_BUFFER_BYTES: usize = 64 * 1024;
const MAX_STAGING_ATTEMPTS: u32 = 16;
const STALE_STAGING_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// Download provider for a pinned model artifact.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModelProvider {
    /// `https://huggingface.co/{repository}/resolve/{revision}/{filename}`
    HuggingFace,
    /// `https://modelscope.cn/models/{repository}/resolve/{revision}/{filename}`
    ModelScope,
}

/// One provider's pinned mapping for a model artifact.
///
/// The revision must be a full commit id, never a branch or tag, so the URL
/// cannot drift to different bytes. Content integrity is still enforced
/// separately by the exact size and SHA-256 in [`ArtifactSpec`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModelSource {
    provider: ModelProvider,
    repository: String,
    revision: String,
    filename: String,
}

impl ModelSource {
    /// Create a pinned source, rejecting mutable revisions and unsafe names.
    pub fn new(
        provider: ModelProvider,
        repository: impl Into<String>,
        revision: impl Into<String>,
        filename: impl Into<String>,
    ) -> Result<Self, DownloadError> {
        let repository = repository.into();
        let revision = revision.into();
        let filename = filename.into();
        validate_repository(&repository)?;
        validate_revision(&revision)?;
        validate_filename(&filename)?;
        Ok(Self {
            provider,
            repository,
            revision,
            filename,
        })
    }

    /// Create a pinned source whose upstream file lives in a subdirectory of
    /// the repository (for example `vad/firered/model.gguf`). Each `/`-separated
    /// segment must be a safe portable filename; empty, `.` and `..` segments
    /// and absolute paths are rejected. Local installation still uses the
    /// caller's basename, never this remote path.
    pub fn new_repository_path(
        provider: ModelProvider,
        repository: impl Into<String>,
        revision: impl Into<String>,
        remote_path: impl Into<String>,
    ) -> Result<Self, DownloadError> {
        let repository = repository.into();
        let revision = revision.into();
        let remote_path = remote_path.into();
        validate_repository(&repository)?;
        validate_revision(&revision)?;
        validate_remote_path(&remote_path)?;
        Ok(Self {
            provider,
            repository,
            revision,
            filename: remote_path,
        })
    }

    pub fn provider(&self) -> ModelProvider {
        self.provider
    }

    pub fn repository(&self) -> &str {
        &self.repository
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn filename(&self) -> &str {
        &self.filename
    }

    /// The pinned download URL for this provider mapping.
    pub fn url(&self) -> String {
        match self.provider {
            ModelProvider::HuggingFace => format!(
                "https://huggingface.co/{}/resolve/{}/{}",
                self.repository, self.revision, self.filename
            ),
            ModelProvider::ModelScope => format!(
                "https://modelscope.cn/models/{}/resolve/{}/{}",
                self.repository, self.revision, self.filename
            ),
        }
    }
}

/// Failure to download and verify a model artifact.
#[derive(Debug)]
pub enum DownloadError {
    /// The pinned source mapping is malformed.
    InvalidSource(String),
    /// The expected artifact identity is malformed.
    InvalidSpec(String),
    /// The destination cannot be used for an atomic model replacement.
    InvalidDestination(String),
    /// The server answered with a non-success status.
    HttpStatus(u16),
    /// The HTTP exchange failed before a complete body was received.
    Transport(String),
    /// A local file or directory operation failed.
    Io(io::Error),
    /// Cancellation was requested through the shared flag.
    Cancelled,
    /// The received byte count differs from the pinned expectation.
    Size { expected: u64, actual: u64 },
    /// The received bytes do not match the pinned SHA-256.
    Hash { expected: String, actual: String },
}

impl fmt::Display for DownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSource(message) => write!(formatter, "invalid model source: {message}"),
            Self::InvalidSpec(message) => write!(formatter, "invalid artifact spec: {message}"),
            Self::InvalidDestination(message) => {
                write!(formatter, "invalid model destination: {message}")
            }
            Self::HttpStatus(status) => {
                write!(formatter, "model download failed with HTTP status {status}")
            }
            Self::Transport(message) => {
                write!(formatter, "model download transport failed: {message}")
            }
            Self::Io(error) => write!(formatter, "model download file operation failed: {error}"),
            Self::Cancelled => write!(formatter, "model download was cancelled"),
            Self::Size { expected, actual } => {
                write!(
                    formatter,
                    "model size mismatch: expected {expected}, got {actual}"
                )
            }
            Self::Hash { expected, actual } => {
                write!(
                    formatter,
                    "model SHA-256 mismatch: expected {expected}, got {actual}"
                )
            }
        }
    }
}

impl std::error::Error for DownloadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for DownloadError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<VerifyError> for DownloadError {
    fn from(error: VerifyError) -> Self {
        match error {
            VerifyError::Io(error) => Self::Io(error),
            VerifyError::Cancelled => Self::Cancelled,
            VerifyError::Size { expected, actual } => Self::Size { expected, actual },
            VerifyError::Hash { expected, actual } => Self::Hash { expected, actual },
        }
    }
}

impl DownloadError {
    fn from_ureq(error: ureq::Error) -> Self {
        match error {
            ureq::Error::StatusCode(status) => Self::HttpStatus(status),
            ureq::Error::Io(error) => Self::Io(error),
            other => Self::Transport(other.to_string()),
        }
    }

    fn from_body_io(error: io::Error) -> Self {
        // ureq wraps its transport errors inside io::Error while streaming the
        // body; unwrap them so timeouts and protocol failures keep their
        // meaning instead of collapsing into a generic I/O error.
        Self::from_ureq(ureq::Error::from(error))
    }
}

/// Download a pinned model artifact into `destination` with exact verification.
///
/// `destination` is the final installed path, normally inside the portable
/// `var/models` directory ([`AppPaths`](crate::paths::AppPaths)); missing
/// parent directories are created. The previous file at `destination` is
/// preserved until the replacement has been fully streamed, fsynced, and
/// verified, and the swap itself is one atomic rename.
pub fn download_pinned(
    source: &ModelSource,
    spec: &ArtifactSpec,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<Verification, DownloadError> {
    download_pinned_with_progress(source, spec, destination, cancelled, &mut |_| {})
}

/// Phase-tagged byte progress for a pinned download: streaming body bytes,
/// then hashed staging-file bytes during SHA-256 verification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DownloadProgress {
    Streaming(u64),
    Verifying(u64),
}

/// Like [`download_pinned`], reporting cumulative streamed bytes (and then
/// hashed bytes during the verification pass) through `on_progress`.
pub fn download_pinned_with_progress(
    source: &ModelSource,
    spec: &ArtifactSpec,
    destination: &Path,
    cancelled: &AtomicBool,
    on_progress: &mut dyn FnMut(DownloadProgress),
) -> Result<Verification, DownloadError> {
    download_url_with_progress(&source.url(), spec, destination, cancelled, on_progress)
}

/// Download from an already-pinned URL with exact verification.
///
/// Prefer [`download_pinned`] when a [`ModelSource`] is available. This entry
/// point exists for pins maintained as URL constants elsewhere (for example
/// the VAD catalog in [`crate::vad`]) and must only be used with immutable
/// revision-pinned URLs; the exact size and SHA-256 in `spec` remain the
/// integrity gate either way.
pub fn download_url(
    url: &str,
    spec: &ArtifactSpec,
    destination: &Path,
    cancelled: &AtomicBool,
) -> Result<Verification, DownloadError> {
    download_url_with_progress(url, spec, destination, cancelled, &mut |_| {})
}

/// Like [`download_url`], reporting phase-tagged streamed/hashed bytes.
pub fn download_url_with_progress(
    url: &str,
    spec: &ArtifactSpec,
    destination: &Path,
    cancelled: &AtomicBool,
    on_progress: &mut dyn FnMut(DownloadProgress),
) -> Result<Verification, DownloadError> {
    validate_spec(spec)?;
    validate_destination(destination)?;
    if cancelled.load(Ordering::Acquire) {
        return Err(DownloadError::Cancelled);
    }
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;

    let agent = build_agent();
    let mut response = agent.get(url).call().map_err(DownloadError::from_ureq)?;
    if let Some(content_length) = response.body().content_length()
        && content_length != spec.bytes
    {
        // Fail before creating any file or writing any byte.
        return Err(DownloadError::Size {
            expected: spec.bytes,
            actual: content_length,
        });
    }

    sweep_stale_staging(destination, STALE_STAGING_AGE);
    let (staging, mut file) = create_staging(destination)?;
    let mut guard = StagingGuard::new(staging);
    stream_body(&mut response, &mut file, spec, cancelled, on_progress)?;
    file.sync_all()?;
    drop(file);
    let verification = verify_file_with_progress(guard.path(), spec, cancelled, &mut |bytes| {
        on_progress(DownloadProgress::Verifying(bytes));
    })?;
    rename_atomic(guard.path(), destination)?;
    guard.disarm();
    Ok(verification)
}

fn build_agent() -> ureq::Agent {
    // Native TLS with the operating system's roots: SChannel on Windows, so
    // certificate trust follows the machine instead of a bundled root set.
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .timeout_connect(Some(CONNECT_TIMEOUT))
        .timeout_recv_response(Some(RESPONSE_TIMEOUT))
        .timeout_per_read(Some(READ_TIMEOUT))
        .user_agent(concat!("hex-vrc/", env!("CARGO_PKG_VERSION")))
        .build()
        .new_agent()
}

fn stream_body(
    response: &mut ureq::http::Response<ureq::Body>,
    file: &mut File,
    spec: &ArtifactSpec,
    cancelled: &AtomicBool,
    on_progress: &mut dyn FnMut(DownloadProgress),
) -> Result<(), DownloadError> {
    let mut reader = response.body_mut().as_reader();
    let mut buffer = [0_u8; STREAM_BUFFER_BYTES];
    let mut written = 0_u64;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(DownloadError::Cancelled);
        }
        let read = reader
            .read(&mut buffer)
            .map_err(DownloadError::from_body_io)?;
        if read == 0 {
            break;
        }
        let total = written
            .checked_add(read as u64)
            .ok_or(DownloadError::Size {
                expected: spec.bytes,
                actual: u64::MAX,
            })?;
        if total > spec.bytes {
            // Never write past the pinned byte cap, no matter what the server sends.
            return Err(DownloadError::Size {
                expected: spec.bytes,
                actual: total,
            });
        }
        file.write_all(&buffer[..read])?;
        written = total;
        on_progress(DownloadProgress::Streaming(written));
    }
    if written != spec.bytes {
        return Err(DownloadError::Size {
            expected: spec.bytes,
            actual: written,
        });
    }
    Ok(())
}

fn create_staging(destination: &Path) -> Result<(PathBuf, File), DownloadError> {
    for _ in 0..MAX_STAGING_ATTEMPTS {
        let staging = staging_path(destination);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staging)
        {
            Ok(file) => return Ok((staging, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(DownloadError::Io(error)),
        }
    }
    Err(DownloadError::InvalidDestination(format!(
        "could not allocate a unique staging file next to {}",
        destination.display()
    )))
}

fn staging_path(destination: &Path) -> PathBuf {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = destination.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.{}.partial", std::process::id(), sequence));
    destination.with_file_name(name)
}

fn sweep_stale_staging(destination: &Path, maximum_age: std::time::Duration) {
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

fn validate_spec(spec: &ArtifactSpec) -> Result<(), DownloadError> {
    if spec.bytes == 0 {
        return Err(DownloadError::InvalidSpec(
            "expected byte count must be positive".into(),
        ));
    }
    let valid_sha = spec.sha256.len() == 64 && spec.sha256.chars().all(|c| c.is_ascii_hexdigit());
    if !valid_sha {
        return Err(DownloadError::InvalidSpec(format!(
            "SHA-256 must be 64 hexadecimal characters, got {:?}",
            spec.sha256
        )));
    }
    Ok(())
}

fn validate_destination(destination: &Path) -> Result<(), DownloadError> {
    let file_name = destination.file_name().and_then(|name| name.to_str());
    match file_name {
        Some(name) if !name.is_empty() && name != "." && name != ".." => {}
        _ => {
            return Err(DownloadError::InvalidDestination(format!(
                "destination must name a file, got {}",
                destination.display()
            )));
        }
    }
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(DownloadError::InvalidDestination(format!(
                "destination symlinks are refused: {}",
                destination.display()
            )))
        }
        Ok(metadata) if metadata.is_dir() => Err(DownloadError::InvalidDestination(format!(
            "destination is a directory: {}",
            destination.display()
        ))),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(DownloadError::Io(error)),
    }
}

fn validate_repository(repository: &str) -> Result<(), DownloadError> {
    let valid = match repository.split_once('/') {
        Some((owner, name)) => valid_repository_segment(owner) && valid_repository_segment(name),
        None => false,
    };
    if !valid {
        return Err(DownloadError::InvalidSource(format!(
            "repository must be an owner/name pair, got {repository:?}"
        )));
    }
    Ok(())
}

fn valid_repository_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment != "."
        && segment != ".."
        && segment
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn validate_revision(revision: &str) -> Result<(), DownloadError> {
    let is_commit = revision.len() == 40 && revision.chars().all(|c| c.is_ascii_hexdigit());
    if !is_commit {
        return Err(DownloadError::InvalidSource(format!(
            "revision must be a full 40-character commit id, got {revision:?}"
        )));
    }
    Ok(())
}

fn validate_filename(filename: &str) -> Result<(), DownloadError> {
    let invalid_char = |c: char| {
        c.is_control()
            || c.is_whitespace()
            || matches!(
                c,
                '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '#' | '%'
            )
    };
    let basename = filename
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    let reserved = matches!(basename.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (basename.len() == 4
            && (basename.starts_with("COM") || basename.starts_with("LPT"))
            && basename.ends_with(|c: char| ('1'..='9').contains(&c)));
    let valid = !reserved
        && !filename.is_empty()
        && filename != ".."
        && filename.trim() == filename
        && !filename.ends_with('.')
        && !filename.chars().any(invalid_char);
    if !valid {
        return Err(DownloadError::InvalidSource(format!(
            "filename is not a safe portable file name, got {filename:?}"
        )));
    }
    Ok(())
}

fn validate_remote_path(remote_path: &str) -> Result<(), DownloadError> {
    if remote_path.is_empty()
        || remote_path.starts_with('/')
        || remote_path.ends_with('/')
        || remote_path.contains('\\')
    {
        return Err(DownloadError::InvalidSource(format!(
            "remote path is not a safe relative path, got {remote_path:?}"
        )));
    }
    for segment in remote_path.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(DownloadError::InvalidSource(format!(
                "remote path has an unsafe segment, got {remote_path:?}"
            )));
        }
        validate_filename(segment)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::net::{TcpListener, TcpStream};
    use std::sync::Arc;
    use std::thread;
    use std::time::Instant;

    use sha2::{Digest, Sha256};

    const REVISION: &str = "a9b2d61c20ae4ddf3644edb34969e8185a485448";

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("hex-vrc-download-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn spec_for(body: &[u8]) -> ArtifactSpec {
        ArtifactSpec {
            bytes: body.len() as u64,
            sha256: format!("{:x}", Sha256::digest(body)),
        }
    }

    /// Serve exactly one HTTP request on a loopback socket and return its URL.
    fn serve_once(handler: impl FnOnce(&mut TcpStream) + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            read_request(&mut stream);
            handler(&mut stream);
        });
        format!("http://127.0.0.1:{port}/model.gguf")
    }

    fn read_request(stream: &mut TcpStream) {
        let mut request = Vec::new();
        let mut buffer = [0_u8; 2048];
        loop {
            let read = stream.read(&mut buffer).unwrap();
            if read == 0 {
                break;
            }
            request.extend_from_slice(&buffer[..read]);
            if request.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
    }

    fn write_response(
        stream: &mut TcpStream,
        status: &str,
        headers: &[(&str, String)],
        body: &[u8],
    ) {
        let mut response = format!("HTTP/1.1 {status}\r\n");
        for (name, value) in headers {
            response.push_str(name);
            response.push_str(": ");
            response.push_str(value);
            response.push_str("\r\n");
        }
        response.push_str("Connection: close\r\n\r\n");
        stream.write_all(response.as_bytes()).unwrap();
        stream.write_all(body).unwrap();
        stream.flush().unwrap();
    }

    fn partial_files(directory: &Path) -> Vec<PathBuf> {
        fs::read_dir(directory)
            .unwrap()
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension()
                    .is_some_and(|extension| extension == "partial")
            })
            .collect()
    }

    fn wait_until(condition: impl Fn() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if condition() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        condition()
    }

    #[test]
    fn pinned_sources_build_provider_urls_and_reject_unpinned_values() {
        let huggingface = ModelSource::new(
            ModelProvider::HuggingFace,
            "handy-computer/silero-vad-v6.2-gguf",
            REVISION,
            "silero-vad-v6.2-F32.gguf",
        )
        .unwrap();
        assert_eq!(
            huggingface.url(),
            "https://huggingface.co/handy-computer/silero-vad-v6.2-gguf/resolve/a9b2d61c20ae4ddf3644edb34969e8185a485448/silero-vad-v6.2-F32.gguf"
        );

        let modelscope = ModelSource::new(
            ModelProvider::ModelScope,
            "owner/model",
            REVISION,
            "model.gguf",
        )
        .unwrap();
        assert_eq!(
            modelscope.url(),
            "https://modelscope.cn/models/owner/model/resolve/a9b2d61c20ae4ddf3644edb34969e8185a485448/model.gguf"
        );

        // Branches and tags are mutable and must never be pinned.
        for revision in ["main", "master", "v1.0", "a9b2d61"] {
            assert!(
                ModelSource::new(
                    ModelProvider::HuggingFace,
                    "owner/model",
                    revision,
                    "model.gguf"
                )
                .is_err(),
                "revision {revision:?} must be rejected"
            );
        }
        // Repository and filename shapes that would break the URL or escape a directory.
        for repository in ["owner", "owner/", "/model", "owner//model", "ow ner/model"] {
            assert!(
                ModelSource::new(
                    ModelProvider::HuggingFace,
                    repository,
                    REVISION,
                    "model.gguf"
                )
                .is_err(),
                "repository {repository:?} must be rejected"
            );
        }
        for filename in [
            "../model.gguf",
            "a/b.gguf",
            "a\\b.gguf",
            "",
            ".",
            "..",
            "model.gguf.",
            "model#2.gguf",
            "model%2.gguf",
            "model 2.gguf",
            "CON.gguf",
            "com1.gguf",
            "LPT9.gguf",
        ] {
            assert!(
                ModelSource::new(
                    ModelProvider::HuggingFace,
                    "owner/model",
                    REVISION,
                    filename
                )
                .is_err(),
                "filename {filename:?} must be rejected"
            );
        }
    }

    #[test]
    fn repository_subdirectory_paths_allow_safe_segments_only() {
        let source = ModelSource::new_repository_path(
            ModelProvider::HuggingFace,
            "owner/model",
            REVISION,
            "vad/firered/model.gguf",
        )
        .unwrap();
        assert_eq!(
            source.url(),
            format!("https://huggingface.co/owner/model/resolve/{REVISION}/vad/firered/model.gguf")
        );
        for remote_path in [
            "",
            "/vad/model.gguf",
            "vad/model.gguf/",
            "vad//model.gguf",
            "../model.gguf",
            "vad/../model.gguf",
            "./vad/model.gguf",
            "vad\\model.gguf",
            "vad/CON.gguf",
            "vad/model 2.gguf",
        ] {
            assert!(
                ModelSource::new_repository_path(
                    ModelProvider::HuggingFace,
                    "owner/model",
                    REVISION,
                    remote_path,
                )
                .is_err(),
                "remote path {remote_path:?} must be rejected"
            );
        }
    }

    #[test]
    fn stale_partial_sweep_preserves_current_process_files() {
        let directory = TestDirectory::new("stale-sweep");
        let destination = directory.path().join("model.gguf");
        let stale = directory.path().join("model.gguf.999999.0.partial");
        fs::write(&stale, b"orphan").unwrap();
        std::thread::sleep(Duration::from_millis(5));
        sweep_stale_staging(&destination, Duration::from_millis(1));
        assert!(!stale.exists());
        let current = directory
            .path()
            .join(format!("model.gguf.{}.0.partial", std::process::id()));
        fs::write(&current, b"active").unwrap();
        sweep_stale_staging(&destination, Duration::ZERO);
        assert!(current.exists());
    }

    #[test]
    fn successful_download_verifies_and_promotes_into_nested_destination() {
        let body = b"gguf-weights-for-test".to_vec();
        let spec = spec_for(&body);
        let served = body.clone();
        let url = serve_once(move |stream| {
            write_response(
                stream,
                "200 OK",
                &[("Content-Length", served.len().to_string())],
                &served,
            );
        });
        let directory = TestDirectory::new("success");
        let destination = directory
            .path()
            .join("models")
            .join("vad")
            .join("model.gguf");
        let verification =
            download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap();
        assert_eq!(verification.bytes, body.len() as u64);
        assert_eq!(verification.sha256, spec.sha256);
        assert_eq!(fs::read(&destination).unwrap(), body);
        assert!(partial_files(destination.parent().unwrap()).is_empty());
        assert_eq!(
            fs::read_dir(destination.parent().unwrap()).unwrap().count(),
            1
        );
    }

    #[test]
    fn declared_length_mismatch_fails_before_creating_staging() {
        let body = b"short".to_vec();
        let spec = ArtifactSpec {
            bytes: 5,
            sha256: format!("{:x}", Sha256::digest(&body)),
        };
        let served = body.clone();
        let url = serve_once(move |stream| {
            // The server declares more than the pinned expectation.
            write_response(
                stream,
                "200 OK",
                &[("Content-Length", "100".to_string())],
                &served,
            );
        });
        let directory = TestDirectory::new("declared-length");
        let destination = directory.path().join("model.gguf");
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Size {
                expected: 5,
                actual: 100
            }
        ));
        assert!(!destination.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn truncated_close_delimited_body_fails_and_preserves_previous_model() {
        let full = vec![7_u8; 4096];
        let spec = spec_for(&full);
        let url = serve_once(move |stream| {
            // No Content-Length: the body is delimited by closing the
            // connection, so the client must notice the missing tail itself.
            write_response(stream, "200 OK", &[], &full[..1024]);
        });
        let directory = TestDirectory::new("truncated-close");
        let destination = directory.path().join("model.gguf");
        fs::write(&destination, b"previous-model").unwrap();
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(
            error,
            DownloadError::Size {
                expected: 4096,
                actual: 1024
            }
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"previous-model");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn truncated_content_length_body_fails_and_preserves_previous_model() {
        let full = vec![8_u8; 4096];
        let spec = spec_for(&full);
        let url = serve_once(move |stream| {
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                full.len()
            );
            stream.write_all(header.as_bytes()).unwrap();
            stream.write_all(&full[..1024]).unwrap();
            stream.flush().unwrap();
            // The connection closes here, long before Content-Length bytes.
        });
        let directory = TestDirectory::new("truncated-length");
        let destination = directory.path().join("model.gguf");
        fs::write(&destination, b"previous-model").unwrap();
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(error, DownloadError::Io(_)),
            "unexpected error: {error}"
        );
        assert_eq!(fs::read(&destination).unwrap(), b"previous-model");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn hash_mismatch_preserves_previous_model_and_removes_staging() {
        let body = vec![9_u8; 2048];
        let spec = ArtifactSpec {
            bytes: body.len() as u64,
            sha256: format!("{:x}", Sha256::digest(b"different-bytes")),
        };
        let served = body.clone();
        let url = serve_once(move |stream| {
            write_response(
                stream,
                "200 OK",
                &[("Content-Length", served.len().to_string())],
                &served,
            );
        });
        let directory = TestDirectory::new("hash-mismatch");
        let destination = directory.path().join("model.gguf");
        fs::write(&destination, b"previous-model").unwrap();
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(error, DownloadError::Hash { .. }));
        assert_eq!(fs::read(&destination).unwrap(), b"previous-model");
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn oversized_body_aborts_at_the_byte_cap() {
        let expected = vec![1_u8; 1024];
        let mut body = expected.clone();
        body.extend_from_slice(&[2_u8; 4096]);
        let spec = spec_for(&expected);
        let url = serve_once(move |stream| {
            // Close-delimited, so the streaming cap rather than the declared
            // length check is what stops the download.
            write_response(stream, "200 OK", &[], &body);
        });
        let directory = TestDirectory::new("oversized");
        let destination = directory.path().join("model.gguf");
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(
            matches!(error, DownloadError::Size { expected: 1024, actual } if actual > 1024),
            "unexpected error: {error}"
        );
        assert!(!destination.exists());
        assert!(partial_files(directory.path()).is_empty());
    }

    #[test]
    fn http_error_status_is_reported_without_creating_files() {
        let body = b"missing".to_vec();
        let spec = spec_for(&body);
        let url = serve_once(move |stream| {
            write_response(
                stream,
                "404 Not Found",
                &[("Content-Length", "0".to_string())],
                &[],
            );
        });
        let directory = TestDirectory::new("http-status");
        let destination = directory.path().join("model.gguf");
        let error = download_url(&url, &spec, &destination, &AtomicBool::new(false)).unwrap_err();
        assert!(matches!(error, DownloadError::HttpStatus(404)));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancelled_flag_stops_before_connecting() {
        let body = b"weights".to_vec();
        let spec = spec_for(&body);
        let directory = TestDirectory::new("cancel-before");
        let destination = directory.path().join("model.gguf");
        // Port 1 refuses connections, so a Cancelled result proves the flag
        // was honored before any network attempt.
        let error = download_url(
            "http://127.0.0.1:1/model.gguf",
            &spec,
            &destination,
            &AtomicBool::new(true),
        )
        .unwrap_err();
        assert!(matches!(error, DownloadError::Cancelled));
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn cancellation_during_streaming_stops_and_cleans_up() {
        let body = vec![3_u8; 4 * 1024 * 1024];
        let spec = spec_for(&body);
        let url = serve_once(move |stream| {
            // Drip the body so the download is still in flight when we cancel.
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            if stream.write_all(header.as_bytes()).is_err() {
                return;
            }
            for chunk in body.chunks(64 * 1024) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(5));
            }
        });
        let directory = TestDirectory::new("cancel-stream");
        let destination = directory.path().join("model.gguf");
        let worker_destination = destination.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = Arc::clone(&cancelled);
        let worker = thread::spawn(move || {
            download_url(&url, &spec, &worker_destination, &worker_cancelled)
        });
        let staging_started = wait_until(
            || !partial_files(directory.path()).is_empty(),
            Duration::from_secs(5),
        );
        cancelled.store(true, Ordering::Release);
        let error = worker.join().unwrap().unwrap_err();
        assert!(staging_started, "download never started staging");
        assert!(matches!(error, DownloadError::Cancelled));
        assert!(!destination.exists());
        assert!(partial_files(directory.path()).is_empty());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn progress_callback_reports_streaming_then_verifying_phases() {
        let body = vec![5_u8; 256 * 1024];
        let body_len = body.len() as u64;
        let spec = spec_for(&body);
        let url = serve_once(move |stream| {
            write_response(
                stream,
                "200 OK",
                &[("Content-Length", body.len().to_string())],
                &body,
            );
        });
        let directory = TestDirectory::new("progress-phases");
        let destination = directory.path().join("model.gguf");
        let mut events = Vec::new();
        let verification = download_url_with_progress(
            &url,
            &spec,
            &destination,
            &AtomicBool::new(false),
            &mut |progress| events.push(progress),
        )
        .unwrap();
        assert_eq!(verification.bytes, body_len);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, DownloadProgress::Streaming(bytes) if *bytes > 0))
        );
        assert_eq!(
            events.iter().filter(|event| matches!(event, DownloadProgress::Streaming(bytes) if *bytes == body_len)).count(),
            1
        );
        assert!(events.iter().any(
            |event| matches!(event, DownloadProgress::Verifying(bytes) if *bytes == body_len)
        ));
    }

    #[test]
    fn destination_must_name_a_file_and_not_a_directory() {
        let body = b"weights".to_vec();
        let spec = spec_for(&body);
        let directory = TestDirectory::new("destination-dir");
        let error = download_url(
            "http://127.0.0.1:1/model.gguf",
            &spec,
            directory.path(),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(matches!(error, DownloadError::InvalidDestination(_)));
    }

    #[test]
    fn invalid_specs_are_rejected_before_any_network_or_file_work() {
        let directory = TestDirectory::new("invalid-spec");
        let destination = directory.path().join("model.gguf");
        for spec in [
            ArtifactSpec {
                bytes: 0,
                sha256: format!("{:x}", Sha256::digest(b"")),
            },
            ArtifactSpec {
                bytes: 7,
                sha256: "not-a-hash".into(),
            },
            ArtifactSpec {
                bytes: 7,
                sha256: String::new(),
            },
        ] {
            let error = download_url(
                "http://127.0.0.1:1/model.gguf",
                &spec,
                &destination,
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert!(
                matches!(error, DownloadError::InvalidSpec(_)),
                "unexpected error: {error}"
            );
        }
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn staging_paths_are_unique_partial_siblings_of_the_destination() {
        let destination = Path::new("var/models/vad/model.gguf");
        let first = staging_path(destination);
        let second = staging_path(destination);
        assert_ne!(first, second);
        for staging in [first, second] {
            assert_eq!(staging.parent(), destination.parent());
            let name = staging.file_name().unwrap().to_string_lossy();
            assert!(name.starts_with("model.gguf."), "staging name: {name}");
            assert!(name.ends_with(".partial"), "staging name: {name}");
        }
    }
}
