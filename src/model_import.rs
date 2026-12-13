//! Explicit user-selected GGUF imports and the persisted imported-model catalog.
//!
//! Import is explicit only: no cache scanning, no bundled models, and no
//! network access. A chosen file is streamed once into a unique `.partial`
//! file under `var/models/<role>/` while its exact byte count and SHA-256 are
//! computed, validated for the user-selected role on CPU through an injected
//! [`GgufRoleValidator`], promoted by one atomic rename, re-verified in place,
//! and recorded in an atomic JSON catalog. Source paths never enter the
//! catalog or error messages.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::application::ModelState;
use crate::artifact::{ArtifactSpec, verify_file};
use crate::durable::{atomic_write, rename_atomic};
use crate::model_catalog::{InferenceProvider, ModelRole};

/// Hard cap on one imported GGUF (16 GiB) so pathological streams stop early.
pub const MAX_IMPORT_BYTES: u64 = 16 * 1024 * 1024 * 1024;
/// Maximum display-name length in Unicode scalar values.
pub const MAX_IMPORT_NAME_CHARS: usize = 128;
/// Bound on `model_catalog.json` bytes read from disk.
pub const MAX_CATALOG_FILE_BYTES: u64 = 1024 * 1024;
/// Schema version written to `model_catalog.json`.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

const STREAM_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_STAGING_ATTEMPTS: usize = 16;

/// Native open-dialog port injected by the composition root. The real GUI
/// adapter shows Win32 `IFileOpenDialog` filtered to `*.gguf`; tests inject a
/// fake returning a fixture path or `None`. Implementations never read files.
pub trait GgufFilePicker: Send + Sync {
    fn pick_gguf(&self, role: ModelRole) -> Result<Option<PathBuf>, String>;
}

/// Role validation port for a staged local GGUF. The production composite
/// adapter loads ASR on CPU through transcribe.cpp and validates non-
/// transcribe.cpp VAD GGUFs with the real vad.cpp helper on CPU. On success
/// it returns the validated [`InferenceProvider`] persisted with the record.
pub trait GgufRoleValidator: Send + Sync {
    /// Verify that `path` is a loadable GGUF serving `role` and identify the
    /// provider that validated it. Returned errors must be sanitized (never
    /// quote `path` or file contents).
    fn validate_role(
        &self,
        path: &Path,
        role: ModelRole,
        cancelled: &AtomicBool,
    ) -> Result<InferenceProvider, String>;
}

/// Provenance metadata persisted with an imported model. Deliberately has no
/// source path or original filename.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedOrigin {
    pub kind: String,
    pub imported_at: String,
}

impl Default for ImportedOrigin {
    fn default() -> Self {
        Self {
            kind: "user-import".to_owned(),
            imported_at: String::new(),
        }
    }
}

/// One persisted imported GGUF definition.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ImportedModel {
    pub id: String,
    pub name: String,
    pub role: ModelRole,
    /// Explicit provider validated at import time (never guessed from the
    /// filename); resolved again when a channel loads the model.
    pub provider: InferenceProvider,
    pub filename: String,
    pub bytes: u64,
    pub sha256: String,
    pub origin: ImportedOrigin,
}

impl ImportedModel {
    pub fn installed_path(&self, models_dir: &Path) -> PathBuf {
        models_dir
            .join(self.role.role_directory())
            .join(&self.filename)
    }

    pub fn spec(&self) -> ArtifactSpec {
        ArtifactSpec {
            bytes: self.bytes,
            sha256: self.sha256.clone(),
        }
    }
}

/// The stable content-derived id for an imported model of `role` and `sha256`.
/// Never derived from the user's filename.
pub fn imported_model_id(role: ModelRole, sha256: &str) -> String {
    let short = sha256.get(..16).unwrap_or(sha256);
    format!("custom-{}-{short}", role.role_directory())
}

/// Validate and normalize a user-entered display name.
pub fn validate_import_name(name: &str) -> Result<String, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("enter a display name for the imported model".to_owned());
    }
    if trimmed.chars().count() > MAX_IMPORT_NAME_CHARS {
        return Err(format!(
            "the display name must be at most {MAX_IMPORT_NAME_CHARS} characters"
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err("the display name must not contain control characters".to_owned());
    }
    Ok(trimmed.to_owned())
}

/// One explicit import request. `source` stays inside the worker; it is never
/// published in a snapshot or persisted.
#[derive(Clone, Copy, Debug)]
pub struct ImportRequest<'a> {
    pub source: &'a Path,
    pub role: ModelRole,
    pub name: &'a str,
    pub imported_at: &'a str,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImportOutcome {
    Imported(ImportedModel),
    AlreadyExists(ImportedModel),
    Cancelled,
}

impl ImportOutcome {
    pub fn record(&self) -> Option<&ImportedModel> {
        match self {
            Self::Imported(record) | Self::AlreadyExists(record) => Some(record),
            Self::Cancelled => None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
struct CatalogFile {
    #[serde(default = "catalog_schema_version")]
    version: u32,
    models: Vec<ImportedModel>,
}

impl Default for CatalogFile {
    fn default() -> Self {
        Self {
            version: CATALOG_SCHEMA_VERSION,
            models: Vec::new(),
        }
    }
}

const fn catalog_schema_version() -> u32 {
    CATALOG_SCHEMA_VERSION
}

struct CatalogState {
    records: Vec<ImportedModel>,
    writable: bool,
    warning: Option<String>,
}

/// Shared imported-model catalog store (`var/data_user/model_catalog.json`).
///
/// The lock is only held for in-memory lookups and the fast atomic JSON save;
/// streaming, hashing, and CPU role validation never hold the lock. If the
/// on-disk catalog cannot be read or validated, the store becomes read-only so
/// a later save never silently destroys the existing file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeleteOutcome {
    /// The record and/or its installed artifact were removed.
    Deleted { removed_file: bool },
    /// Neither the record nor an installed artifact existed (idempotent).
    AlreadyAbsent,
}

pub struct CatalogStore {
    path: PathBuf,
    models_dir: PathBuf,
    state: Mutex<CatalogState>,
}

pub type SharedCatalog = Arc<CatalogStore>;

impl CatalogStore {
    pub fn load(path: impl Into<PathBuf>, models_dir: impl Into<PathBuf>) -> Arc<Self> {
        let path = path.into();
        let models_dir = models_dir.into();
        let state = match read_bounded(&path) {
            Ok(None) => CatalogState {
                records: Vec::new(),
                writable: true,
                warning: None,
            },
            Ok(Some(bytes)) => match decode_catalog(&bytes) {
                Ok(records) => CatalogState {
                    records,
                    writable: true,
                    warning: None,
                },
                Err(warning) => CatalogState {
                    records: Vec::new(),
                    writable: false,
                    warning: Some(format!("{warning}; refusing to overwrite the file")),
                },
            },
            Err(warning) => CatalogState {
                records: Vec::new(),
                writable: false,
                warning: Some(format!("{warning}; refusing to overwrite the file")),
            },
        };
        // Before workers start, remove only this process id's leftover staging
        // files; other PIDs may be live importers and are never touched.
        sweep_own_stale_partials(&models_dir);
        recover_own_stale_quarantines(&models_dir);
        Arc::new(Self {
            path,
            models_dir,
            state: Mutex::new(state),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn models_dir(&self) -> &Path {
        &self.models_dir
    }

    pub fn records(&self) -> Vec<ImportedModel> {
        self.locked().records.clone()
    }

    pub fn find(&self, id: &str) -> Option<ImportedModel> {
        self.locked().records.iter().find(|r| r.id == id).cloned()
    }

    /// Find an existing record with the same role and content hash. Duplicate
    /// detection is role-scoped: the same bytes may serve both ASR and VAD.
    pub fn find_by_sha256(&self, role: ModelRole, sha256: &str) -> Option<ImportedModel> {
        self.locked()
            .records
            .iter()
            .find(|r| r.role == role && r.sha256.eq_ignore_ascii_case(sha256))
            .cloned()
    }

    pub fn for_role(&self, id: &str, role: ModelRole) -> Result<ImportedModel, String> {
        let record = self
            .find(id)
            .ok_or_else(|| format!("unknown model: {id}"))?;
        if record.role != role {
            return Err(format!("{id} is not {} model", role.article_noun()));
        }
        Ok(record)
    }

    pub fn is_writable(&self) -> bool {
        self.locked().writable
    }

    pub fn warning(&self) -> Option<String> {
        self.locked().warning.clone()
    }

    /// Honest resting state from symlink-safe file presence only: a regular
    /// non-reparse file is `Unverified`, anything else is `NotInstalled`.
    pub fn installed_state(&self, record: &ImportedModel) -> ModelState {
        if is_safe_installed_file(&record.installed_path(&self.models_dir)) {
            ModelState::Unverified
        } else {
            ModelState::NotInstalled
        }
    }

    /// State after the caller verified the destination bytes: `Verified` only
    /// while the installed path is still a regular non-reparse file, otherwise
    /// `NotInstalled` — never a stale `Verified`.
    pub fn verified_state(&self, record: &ImportedModel) -> ModelState {
        if is_safe_installed_file(&record.installed_path(&self.models_dir)) {
            ModelState::Verified
        } else {
            ModelState::NotInstalled
        }
    }

    /// Verify an existing installed record's exact byte count and SHA-256 on a
    /// regular non-symlink/non-reparse file.
    pub fn verify_installed(
        &self,
        record: &ImportedModel,
        cancelled: &AtomicBool,
    ) -> Result<(), String> {
        let path = record.installed_path(&self.models_dir);
        if !is_safe_installed_file(&path) {
            return Err(
                "the imported model file is missing or unsafe; re-import the GGUF file".to_owned(),
            );
        }
        verify_file(&path, &record.spec(), cancelled)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    /// Honest resting states from file presence only: missing is
    /// `NotInstalled`, present is `Unverified` (never `Verified`).
    pub fn inventory(&self) -> Vec<(String, ModelState)> {
        self.records()
            .into_iter()
            .map(|record| {
                let state = self.installed_state(&record);
                (record.id, state)
            })
            .collect()
    }

    /// Import one explicit user-selected GGUF into `var/models/<role>/` and
    /// atomically persist its record. Never performs network or capture work.
    pub fn import(
        &self,
        request: &ImportRequest<'_>,
        validator: &dyn GgufRoleValidator,
        cancelled: &AtomicBool,
    ) -> Result<ImportOutcome, String> {
        if !self.is_writable() {
            return Err(
                "the model catalog could not be read safely; refusing to overwrite the file"
                    .to_owned(),
            );
        }
        let name = validate_import_name(request.name)?;
        if cancelled.load(Ordering::Acquire) {
            return Ok(ImportOutcome::Cancelled);
        }

        let mut staged =
            match stage_and_hash(request.source, &self.models_dir, request.role, cancelled)? {
                Some(staged) => staged,
                None => return Ok(ImportOutcome::Cancelled),
            };
        let id = imported_model_id(request.role, &staged.sha256);
        let filename = format!("{id}.gguf");
        let destination = staged.path().with_file_name(&filename);
        let existing = self.find_by_sha256(request.role, &staged.sha256);
        if let Some(record) = &existing {
            // Only report AlreadyExists when the installed copy itself passes
            // exact verification on a regular non-symlink file.
            if !same_file(request.source, &destination)
                && is_safe_installed_file(&destination)
                && verify_file(&destination, &record.spec(), cancelled).is_ok()
            {
                return Ok(ImportOutcome::AlreadyExists(record.clone()));
            }
            if cancelled.load(Ordering::Acquire) {
                return Ok(ImportOutcome::Cancelled);
            }
        }

        let provider = match validator.validate_role(staged.path(), request.role, cancelled) {
            Ok(provider) => provider,
            Err(error) => {
                if cancelled.load(Ordering::Acquire) {
                    return Ok(ImportOutcome::Cancelled);
                }
                return Err(error);
            }
        };
        if cancelled.load(Ordering::Acquire) {
            return Ok(ImportOutcome::Cancelled);
        }

        if same_file(request.source, &destination) {
            return Err("the selected file is already in the model catalog directory".to_owned());
        }
        if existing.is_some() {
            // Repair of an existing record: never write through a planted
            // symlink/reparse point; unlink it and promote the verified file.
            remove_unsafe_destination(&destination)?;
        } else {
            validate_destination(&destination)?;
        }

        rename_atomic(staged.path(), &destination)
            .map_err(|_| "the imported model could not be moved into place".to_owned())?;
        staged.disarm();

        let spec = ArtifactSpec {
            bytes: staged.bytes,
            sha256: staged.sha256.clone(),
        };
        if verify_file(&destination, &spec, cancelled).is_err() {
            let _ = fs::remove_file(&destination);
            if cancelled.load(Ordering::Acquire) {
                return Ok(ImportOutcome::Cancelled);
            }
            return Err(
                "the copied model failed byte/hash verification and was removed".to_owned(),
            );
        }
        if cancelled.load(Ordering::Acquire) {
            let _ = fs::remove_file(&destination);
            return Ok(ImportOutcome::Cancelled);
        }

        // Repair keeps the existing record's metadata and never rewrites the catalog.
        if let Some(record) = existing {
            return Ok(ImportOutcome::Imported(record));
        }

        let record = ImportedModel {
            id,
            name,
            role: request.role,
            provider,
            filename,
            bytes: staged.bytes,
            sha256: staged.sha256.clone(),
            origin: ImportedOrigin {
                kind: "user-import".to_owned(),
                imported_at: request.imported_at.to_owned(),
            },
        };
        if let Err(error) = self.persist_record(&record) {
            if self.find_by_sha256(request.role, &staged.sha256).is_none() {
                let _ = fs::remove_file(&destination);
            }
            return Err(error);
        }
        Ok(ImportOutcome::Imported(record))
    }

    /// Delete one imported record and its installed artifact transactionally.
    ///
    /// The artifact is first renamed into a same-directory quarantine file
    /// (atomic, never following symlinks or reparse points), then the catalog
    /// JSON is atomically rewritten without the record. If the catalog write
    /// fails, the quarantine is renamed back so a failed delete never leaves
    /// the record present with its artifact irreversibly gone. Once the
    /// catalog commit succeeds, the quarantine file is unlinked; a leftover
    /// quarantine from a crash after commit is swept on the next load, and a
    /// quarantine from a crash before commit is restored.
    pub fn delete_imported(
        &self,
        id: &str,
        cancelled: &AtomicBool,
    ) -> Result<DeleteOutcome, String> {
        let mut state = self.locked();
        if !state.writable {
            return Err(
                "the model catalog could not be read safely; refusing to overwrite the file"
                    .to_owned(),
            );
        }
        let Some(record) = state.records.iter().find(|record| record.id == id).cloned() else {
            return Ok(DeleteOutcome::AlreadyAbsent);
        };
        if cancelled.load(Ordering::Acquire) {
            return Err("model deletion was cancelled".to_owned());
        }
        let destination = record.installed_path(&self.models_dir);
        let quarantine = quarantine_existing(&destination)?;
        let next_records: Vec<ImportedModel> = state
            .records
            .iter()
            .filter(|entry| entry.id != id)
            .cloned()
            .collect();
        let saved = serde_json::to_vec_pretty(&CatalogFile {
            version: CATALOG_SCHEMA_VERSION,
            models: next_records.clone(),
        })
        .map_err(|_| "the model catalog could not be encoded".to_owned())
        .and_then(|bytes| {
            atomic_write(&self.path, &bytes)
                .map_err(|_| "the model catalog could not be saved".to_owned())
        });
        if let Err(error) = saved {
            if let Some(quarantine) = &quarantine {
                rename_atomic(quarantine, &destination).map_err(|_| {
                    "the model catalog could not be saved and the quarantined artifact could not be restored"
                        .to_owned()
                })?;
            }
            return Err(error);
        }
        state.records = next_records;
        let removed_file = quarantine.is_some();
        if let Some(quarantine) = quarantine {
            let _ = fs::remove_file(quarantine);
        }
        Ok(DeleteOutcome::Deleted { removed_file })
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, CatalogState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn persist_record(&self, record: &ImportedModel) -> Result<(), String> {
        let mut state = self.locked();
        if !state.writable {
            return Err(
                "the model catalog could not be read safely; refusing to overwrite the file"
                    .to_owned(),
            );
        }
        if state
            .records
            .iter()
            .any(|r| r.role == record.role && r.sha256 == record.sha256)
        {
            return Err("the model catalog changed while importing; try again".to_owned());
        }
        let mut records = state.records.clone();
        records.push(record.clone());
        let bytes = serde_json::to_vec_pretty(&CatalogFile {
            version: CATALOG_SCHEMA_VERSION,
            models: records.clone(),
        })
        .map_err(|_| "the model catalog could not be encoded".to_owned())?;
        atomic_write(&self.path, &bytes)
            .map_err(|_| "the model catalog could not be saved".to_owned())?;
        state.records = records;
        Ok(())
    }
}

fn read_bounded(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("the model catalog could not be read".to_owned()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_CATALOG_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| "the model catalog could not be read".to_owned())?;
    if bytes.len() as u64 > MAX_CATALOG_FILE_BYTES {
        return Err(format!(
            "the model catalog exceeds the {MAX_CATALOG_FILE_BYTES}-byte limit"
        ));
    }
    Ok(Some(bytes))
}

fn decode_catalog(bytes: &[u8]) -> Result<Vec<ImportedModel>, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|_| "the model catalog JSON is invalid".to_owned())?;
    if !value.is_object() {
        return Err("the model catalog root must be a JSON object".to_owned());
    }
    let catalog: CatalogFile = serde_json::from_value(value)
        .map_err(|_| "the model catalog has invalid field types".to_owned())?;
    if catalog.version != CATALOG_SCHEMA_VERSION {
        return Err(format!(
            "unsupported model catalog version {}",
            catalog.version
        ));
    }
    if catalog.models.len() > 256 {
        return Err("the model catalog holds too many entries".to_owned());
    }
    let mut seen = BTreeSet::new();
    for record in &catalog.models {
        validate_record(record)?;
        if !seen.insert(&record.id) {
            return Err("the model catalog contains duplicate model ids".to_owned());
        }
    }
    Ok(catalog.models)
}

fn validate_record(record: &ImportedModel) -> Result<(), String> {
    let normalized = validate_import_name(&record.name)?;
    if normalized != record.name {
        return Err("an imported model name has surrounding whitespace".to_owned());
    }
    let valid_hash = record.sha256.len() == 64
        && record.sha256.chars().all(|c| c.is_ascii_hexdigit())
        && record.sha256 == record.sha256.to_ascii_lowercase();
    if !valid_hash {
        return Err("an imported model has an invalid SHA-256".to_owned());
    }
    if record.bytes == 0 || record.bytes > MAX_IMPORT_BYTES {
        return Err("an imported model has an out-of-range byte count".to_owned());
    }
    if record.id != imported_model_id(record.role, &record.sha256)
        || record.filename != format!("{}.gguf", record.id)
    {
        return Err("an imported model id or filename is unsafe".to_owned());
    }
    if record.origin.kind != "user-import" || record.origin.imported_at.trim().is_empty() {
        return Err("an imported model has invalid origin metadata".to_owned());
    }
    Ok(())
}

struct StagedImport {
    path: PathBuf,
    bytes: u64,
    sha256: String,
    armed: bool,
}

impl StagedImport {
    fn path(&self) -> &Path {
        &self.path
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedImport {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn stage_and_hash(
    source: &Path,
    models_dir: &Path,
    role: ModelRole,
    cancelled: &AtomicBool,
) -> Result<Option<StagedImport>, String> {
    let metadata = fs::metadata(source)
        .map_err(|_| "the selected model file could not be opened".to_owned())?;
    if !metadata.is_file() {
        return Err("the selected path is not a regular file".to_owned());
    }
    if metadata.len() == 0 {
        return Err("the selected file is empty".to_owned());
    }
    if metadata.len() > MAX_IMPORT_BYTES {
        return Err(format!(
            "the selected file exceeds the {MAX_IMPORT_BYTES}-byte import limit"
        ));
    }

    ensure_safe_directory(models_dir)?;
    let role_dir = models_dir.join(role.role_directory());
    ensure_safe_directory(&role_dir)?;

    let (partial, mut output) = create_partial(&role_dir)?;
    let mut staged = StagedImport {
        path: partial,
        bytes: 0,
        sha256: String::new(),
        armed: true,
    };
    let mut input =
        File::open(source).map_err(|_| "the selected model file could not be opened".to_owned())?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0_u8; STREAM_BUFFER_BYTES];
    let mut header = [0_u8; 4];
    let mut header_len = 0_usize;
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        let read = input
            .read(&mut buffer)
            .map_err(|_| "the selected model file could not be read".to_owned())?;
        if read == 0 {
            break;
        }
        if header_len < 4 {
            let take = (4 - header_len).min(read);
            header[header_len..header_len + take].copy_from_slice(&buffer[..take]);
            header_len += take;
        }
        let total = staged.bytes.checked_add(read as u64).ok_or_else(|| {
            format!("the selected file exceeds the {MAX_IMPORT_BYTES}-byte import limit")
        })?;
        if total > MAX_IMPORT_BYTES {
            return Err(format!(
                "the selected file exceeds the {MAX_IMPORT_BYTES}-byte import limit"
            ));
        }
        hash.update(&buffer[..read]);
        output
            .write_all(&buffer[..read])
            .map_err(|_| "the imported model could not be staged".to_owned())?;
        staged.bytes = total;
    }
    if staged.bytes == 0 || header_len < 4 || &header != b"GGUF" {
        return Err("the selected file is not a valid GGUF file".to_owned());
    }
    output
        .sync_all()
        .map_err(|_| "the imported model could not be flushed to disk".to_owned())?;
    drop(output);
    drop(input);
    if cancelled.load(Ordering::Acquire) {
        return Ok(None);
    }
    staged.sha256 = format!("{:x}", hash.finalize());
    Ok(Some(staged))
}

fn ensure_safe_directory(directory: &Path) -> Result<(), String> {
    match fs::symlink_metadata(directory) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || has_reparse_point(&metadata) {
                return Err("model catalog directories must not be symbolic links".to_owned());
            }
            if !metadata.is_dir() {
                return Err("a model catalog path component is not a directory".to_owned());
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(directory)
                .map_err(|_| "the model catalog directory could not be created".to_owned())?;
            let metadata = fs::symlink_metadata(directory)
                .map_err(|_| "the model catalog directory could not be checked".to_owned())?;
            if metadata.file_type().is_symlink()
                || has_reparse_point(&metadata)
                || !metadata.is_dir()
            {
                return Err("model catalog directories must not be symbolic links".to_owned());
            }
            Ok(())
        }
        Err(_) => Err("the model catalog directory could not be checked".to_owned()),
    }
}

fn validate_destination(destination: &Path) -> Result<(), String> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.file_type().is_symlink() || has_reparse_point(&metadata) => {
            Err("destination symlinks are refused".to_owned())
        }
        Ok(metadata) if metadata.is_dir() => Err("the destination path is a directory".to_owned()),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("the destination path could not be checked".to_owned()),
    }
}

/// Unlink a planted symlink/reparse point at a catalog-owned destination so a
/// repair promotes the verified regular file without ever writing through it.
fn remove_unsafe_destination(destination: &Path) -> Result<(), String> {
    match fs::symlink_metadata(destination) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            Err("the destination path is a directory".to_owned())
        }
        Ok(metadata) if metadata.file_type().is_symlink() || has_reparse_point(&metadata) => {
            fs::remove_file(destination)
                .map_err(|_| "an unsafe destination could not be replaced".to_owned())
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("the destination path could not be checked".to_owned()),
    }
}

/// Rename an existing regular file or symlink into a same-directory
/// quarantine file. Directories are refused; symlinks/reparse points are only
/// ever moved as links, never followed to a target outside `var/models`.
fn quarantine_existing(destination: &Path) -> Result<Option<PathBuf>, String> {
    match fs::symlink_metadata(destination) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("the installed model path could not be checked".to_owned()),
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            return Err("the installed model path is a directory".to_owned());
        }
        Ok(_) => {}
    }
    let parent = destination
        .parent()
        .ok_or_else(|| "the installed model path has no parent directory".to_owned())?;
    let filename = destination
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| "the installed model filename is invalid".to_owned())?;
    for sequence in 0..MAX_STAGING_ATTEMPTS {
        let candidate = parent.join(format!(
            ".delete-{}-{sequence}-{filename}.quarantine",
            std::process::id()
        ));
        match fs::rename(destination, &candidate) {
            Ok(()) => return Ok(Some(candidate)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("the installed model could not be quarantined".to_owned()),
        }
    }
    Err("a unique quarantine path could not be allocated".to_owned())
}

/// Delete only the catalog-owned installed artifact of a built-in model.
/// Missing files are an idempotent `false`; directories are refused; symlink
/// or reparse points are unlinked as links without ever touching their target.
pub fn delete_builtin_artifact(
    definition: &crate::model_catalog::ModelDefinition,
    models_dir: &Path,
) -> Result<bool, String> {
    let path = definition.installed_path(models_dir);
    match fs::symlink_metadata(&path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(_) => return Err("the installed model path could not be checked".to_owned()),
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => {
            return Err("the installed model path is a directory".to_owned());
        }
        Ok(_) => {}
    }
    fs::remove_file(&path).map_err(|_| "the installed model could not be removed".to_owned())?;
    Ok(true)
}

/// Recover leftover `.delete-<pid>-<seq>-<filename>.quarantine` files from a
/// crash of this process id: if the target artifact already exists, the
/// delete had committed and the quarantine is removed; otherwise the delete
/// had not committed and the quarantine is restored to its catalog path.
fn recover_own_stale_quarantines(models_dir: &Path) {
    let prefix = format!(".delete-{}-", std::process::id());
    for role in [ModelRole::Asr, ModelRole::Vad] {
        let directory = models_dir.join(role.role_directory());
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Some(rest) = name.strip_prefix(&prefix) else {
                continue;
            };
            let Some(stem) = rest.strip_suffix(".quarantine") else {
                continue;
            };
            let Some((_seq, filename)) = stem.split_once('-') else {
                continue;
            };
            if filename.is_empty() {
                continue;
            }
            let target = directory.join(filename);
            if target.exists() {
                let _ = fs::remove_file(entry.path());
            } else {
                let _ = fs::rename(entry.path(), &target);
            }
        }
    }
}

/// Whether `path` is a regular file that is neither a symlink nor a Windows
/// reparse point. Used by the catalog adapter for all installed-file states.
pub fn is_safe_installed_file(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|metadata| {
            metadata.is_file()
                && !metadata.file_type().is_symlink()
                && !has_reparse_point(&metadata)
        })
        .unwrap_or(false)
}

/// Reject Windows reparse points (junctions, mount points, symlinks) on the
/// model destination directories without inspecting legitimate root ancestors.
#[cfg(windows)]
fn has_reparse_point(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn has_reparse_point(_metadata: &fs::Metadata) -> bool {
    false
}

/// Remove leftover `.import-<current_pid>.*.partial` files from a previous
/// crash of this process id. Other PIDs' partials are active or foreign work
/// and are deliberately left untouched.
fn sweep_own_stale_partials(models_dir: &Path) {
    let prefix = format!(".import-{}.", std::process::id());
    for role in [ModelRole::Asr, ModelRole::Vad] {
        let directory = models_dir.join(role.role_directory());
        let Ok(entries) = fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.starts_with(&prefix) || !name.ends_with(".partial") {
                continue;
            }
            if let Ok(metadata) = entry.metadata()
                && metadata.is_file()
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

fn same_file(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn create_partial(role_dir: &Path) -> Result<(PathBuf, File), String> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    for _ in 0..MAX_STAGING_ATTEMPTS {
        let sequence = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let path = role_dir.join(format!(
            ".import-{}.{}.partial",
            std::process::id(),
            sequence
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err("the imported model could not be staged".to_owned()),
        }
    }
    Err("a unique staging file could not be allocated".to_owned())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::atomic::AtomicU64;

    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-import-{label}-{}-{unique}",
                std::process::id()
            ));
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

    struct FakeValidator {
        allowed: bool,
        expected: ModelRole,
    }

    impl GgufRoleValidator for FakeValidator {
        fn validate_role(
            &self,
            path: &Path,
            role: ModelRole,
            _cancelled: &AtomicBool,
        ) -> Result<InferenceProvider, String> {
            assert!(path.is_file(), "validation runs on the staged file");
            if !self.allowed || role != self.expected {
                return Err(format!(
                    "the selected GGUF does not serve the {} role",
                    role.label()
                ));
            }
            Ok(InferenceProvider::TranscribeCpp)
        }
    }

    fn gguf_bytes(tag: &[u8]) -> Vec<u8> {
        let mut bytes = b"GGUF".to_vec();
        bytes.extend_from_slice(tag);
        bytes
    }

    fn request<'a>(source: &'a Path, role: ModelRole, name: &'a str) -> ImportRequest<'a> {
        ImportRequest {
            source,
            role,
            name,
            imported_at: "2026-12-11T22:00:00Z",
        }
    }

    #[test]
    fn imports_asr_and_vad_persist_and_reload_as_unverified() {
        let dir = TestDirectory::new("roundtrip");
        let source_asr = dir.path().join("my-secret-dir").join("whisper.gguf");
        fs::create_dir_all(source_asr.parent().unwrap()).unwrap();
        let asr_bytes = gguf_bytes(b"tiny-asr");
        fs::write(&source_asr, &asr_bytes).unwrap();
        let source_vad = dir.path().join("tiny-vad.gguf");
        let vad_bytes = gguf_bytes(b"tiny-vad");
        fs::write(&source_vad, &vad_bytes).unwrap();

        let store = CatalogStore::load(
            dir.path().join("data_user/model_catalog.json"),
            dir.path().join("models"),
        );
        let asr = store
            .import(
                &request(&source_asr, ModelRole::Asr, "My ASR"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Asr,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        let asr_record = asr.record().unwrap().clone();
        assert!(asr_record.id.starts_with("custom-asr-"));
        assert_eq!(asr_record.bytes, asr_bytes.len() as u64);
        assert!(asr_record.installed_path(store.models_dir()).is_file());

        let vad = store
            .import(
                &request(&source_vad, ModelRole::Vad, "My VAD"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Vad,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(vad.record().unwrap().id.starts_with("custom-vad-"));
        assert_eq!(store.records().len(), 2);

        // Reload from disk: present files start Unverified, never Verified.
        let reloaded = CatalogStore::load(store.path(), store.models_dir());
        assert!(reloaded.warning().is_none());
        assert_eq!(reloaded.records(), store.records());
        let inventory = reloaded.inventory();
        assert!(
            inventory
                .iter()
                .all(|(_, state)| *state == ModelState::Unverified)
        );
        let saved = fs::read_to_string(store.path()).unwrap();
        assert!(!saved.contains("my-secret-dir"));
        assert!(!saved.contains("whisper.gguf"));
    }

    #[test]
    fn duplicate_content_returns_existing_record_without_duplicating() {
        let dir = TestDirectory::new("duplicate");
        let first = dir.path().join("a.gguf");
        let second = dir.path().join("renamed.gguf");
        fs::write(&first, gguf_bytes(b"same")).unwrap();
        fs::write(&second, gguf_bytes(b"same")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let validator = FakeValidator {
            allowed: true,
            expected: ModelRole::Vad,
        };
        let one = store
            .import(
                &request(&first, ModelRole::Vad, "One"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        let two = store
            .import(
                &request(&second, ModelRole::Vad, "Two"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(matches!(two, ImportOutcome::AlreadyExists(_)));
        assert_eq!(one.record().unwrap().id, two.record().unwrap().id);
        assert_eq!(store.records().len(), 1);
        let files: Vec<_> = fs::read_dir(store.models_dir().join("vad"))
            .unwrap()
            .collect();
        assert_eq!(files.len(), 1, "no duplicate artifact or leftover partial");
    }

    #[test]
    fn corrupt_and_wrong_role_files_are_rejected_without_leaving_partials() {
        let dir = TestDirectory::new("reject");
        let bad = dir.path().join("canary-name.gguf");
        fs::write(&bad, b"NOT-A-GGUF").unwrap();
        let asr_gguf = dir.path().join("asr.gguf");
        fs::write(&asr_gguf, gguf_bytes(b"asr")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));

        let corrupt = store.import(
            &request(&bad, ModelRole::Asr, "Bad"),
            &FakeValidator {
                allowed: true,
                expected: ModelRole::Asr,
            },
            &AtomicBool::new(false),
        );
        assert!(corrupt.is_err());
        assert!(!corrupt.unwrap_err().contains("canary-name"));

        let wrong_role = store.import(
            &request(&asr_gguf, ModelRole::Vad, "Wrong"),
            &FakeValidator {
                allowed: false,
                expected: ModelRole::Asr,
            },
            &AtomicBool::new(false),
        );
        assert!(wrong_role.is_err());
        assert!(store.records().is_empty());
        assert!(
            !store.models_dir().join("asr").exists()
                || fs::read_dir(store.models_dir().join("asr"))
                    .unwrap()
                    .count()
                    == 0
        );
    }

    #[test]
    fn cancellation_removes_partial_and_never_publishes() {
        let dir = TestDirectory::new("cancel");
        let source = dir.path().join("cancel.gguf");
        fs::write(&source, gguf_bytes(b"cancel")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let outcome = store
            .import(
                &request(&source, ModelRole::Asr, "Cancel"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Asr,
                },
                &AtomicBool::new(true),
            )
            .unwrap();
        assert_eq!(outcome, ImportOutcome::Cancelled);
        assert!(store.records().is_empty());
        if store.models_dir().join("asr").exists() {
            assert_eq!(
                fs::read_dir(store.models_dir().join("asr"))
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn unreadable_catalog_is_never_overwritten() {
        let dir = TestDirectory::new("readonly");
        let catalog = dir.path().join("catalog.json");
        fs::write(&catalog, b"{broken").unwrap();
        let store = CatalogStore::load(&catalog, dir.path().join("models"));
        assert!(!store.is_writable());
        assert!(store.warning().is_some());
        let source = dir.path().join("m.gguf");
        fs::write(&source, gguf_bytes(b"m")).unwrap();
        assert!(
            store
                .import(
                    &request(&source, ModelRole::Vad, "M"),
                    &FakeValidator {
                        allowed: true,
                        expected: ModelRole::Vad
                    },
                    &AtomicBool::new(false)
                )
                .is_err()
        );
        assert_eq!(fs::read(&catalog).unwrap(), b"{broken");
    }

    #[test]
    fn missing_files_stay_listed_as_not_installed_on_reload() {
        let dir = TestDirectory::new("missing");
        let source = dir.path().join("m.gguf");
        fs::write(&source, gguf_bytes(b"m")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let outcome = store
            .import(
                &request(&source, ModelRole::Vad, "M"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Vad,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        let record = outcome.record().unwrap().clone();
        fs::remove_file(record.installed_path(store.models_dir())).unwrap();
        let reloaded = CatalogStore::load(store.path(), store.models_dir());
        assert_eq!(reloaded.records().len(), 1);
        assert_eq!(reloaded.inventory()[0].1, ModelState::NotInstalled);
    }

    #[cfg(windows)]
    #[test]
    fn symlink_model_directory_is_rejected() {
        use std::os::windows::fs::symlink_dir;
        let dir = TestDirectory::new("symlink");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let models = dir.path().join("models");
        symlink_dir(&outside, &models).unwrap();
        let source = dir.path().join("m.gguf");
        fs::write(&source, gguf_bytes(b"m")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), &models);
        let error = store
            .import(
                &request(&source, ModelRole::Vad, "M"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Vad,
                },
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.contains("symbolic links"));
        assert!(!outside.join("vad").exists());
    }

    #[test]
    fn same_source_and_destination_is_rejected_without_deleting_the_file() {
        let dir = TestDirectory::new("same-file");
        let bytes = gguf_bytes(b"orphan");
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let role_dir = store.models_dir().join("vad");
        fs::create_dir_all(&role_dir).unwrap();
        let orphan = role_dir.join(format!(
            "{}.gguf",
            imported_model_id(ModelRole::Vad, &sha256)
        ));
        fs::write(&orphan, &bytes).unwrap();
        let error = store
            .import(
                &request(&orphan, ModelRole::Vad, "Orphan"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Vad,
                },
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.contains("already in the model catalog"), "{error}");
        assert_eq!(fs::read(&orphan).unwrap(), bytes);
        assert!(store.records().is_empty());
    }

    #[test]
    fn oversized_sparse_input_is_rejected_before_staging() {
        let dir = TestDirectory::new("oversized");
        let source = dir.path().join("huge.gguf");
        let file = File::create(&source).unwrap();
        file.set_len(MAX_IMPORT_BYTES + 1).unwrap();
        drop(file);
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let error = store
            .import(
                &request(&source, ModelRole::Asr, "Huge"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Asr,
                },
                &AtomicBool::new(false),
            )
            .unwrap_err();
        assert!(error.contains("import limit"), "{error}");
        assert!(!store.models_dir().exists());
    }

    #[test]
    fn same_content_registers_both_roles_independently() {
        let dir = TestDirectory::new("both-roles");
        let source = dir.path().join("multi-role.gguf");
        let bytes = gguf_bytes(b"multi-role");
        fs::write(&source, &bytes).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let asr = store
            .import(
                &request(&source, ModelRole::Asr, "Shared ASR"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Asr,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        let vad = store
            .import(
                &request(&source, ModelRole::Vad, "Shared VAD"),
                &FakeValidator {
                    allowed: true,
                    expected: ModelRole::Vad,
                },
                &AtomicBool::new(false),
            )
            .unwrap();
        assert!(matches!(asr, ImportOutcome::Imported(_)));
        assert!(matches!(vad, ImportOutcome::Imported(_)));
        let records = store.records();
        assert_eq!(records.len(), 2);
        assert_ne!(records[0].id, records[1].id);
        assert!(records[0].installed_path(store.models_dir()).is_file());
        assert!(records[1].installed_path(store.models_dir()).is_file());
    }

    #[test]
    fn already_exists_requires_verified_copy_and_repairs_missing_tampered_or_symlink() {
        let dir = TestDirectory::new("repair");
        let source = dir.path().join("source.gguf");
        let bytes = gguf_bytes(b"repairable");
        fs::write(&source, &bytes).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let validator = FakeValidator {
            allowed: true,
            expected: ModelRole::Vad,
        };
        let first = store
            .import(
                &request(&source, ModelRole::Vad, "Original Name"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        let record = first.record().unwrap().clone();
        let catalog_json = fs::read(store.path()).unwrap();

        // Valid installed copy -> AlreadyExists without rewriting the catalog.
        let duplicate = store
            .import(
                &request(&source, ModelRole::Vad, "Different Name"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(duplicate, ImportOutcome::AlreadyExists(record.clone()));
        assert_eq!(fs::read(store.path()).unwrap(), catalog_json);

        // Missing installed copy -> repair restores the verified bytes and keeps metadata.
        let installed = record.installed_path(store.models_dir());
        fs::remove_file(&installed).unwrap();
        assert_eq!(store.installed_state(&record), ModelState::NotInstalled);
        let repaired = store
            .import(
                &request(&source, ModelRole::Vad, "Different Name"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(repaired, ImportOutcome::Imported(record.clone()));
        assert_eq!(store.records(), vec![record.clone()]);
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        assert_eq!(store.verified_state(&record), ModelState::Verified);
        assert_eq!(fs::read(store.path()).unwrap(), catalog_json);

        // Same-size tampered copy -> not AlreadyExists; repaired with exact bytes.
        let mut tampered = bytes.clone();
        tampered[4] ^= 0x01;
        fs::write(&installed, &tampered).unwrap();
        let repaired_tampered = store
            .import(
                &request(&source, ModelRole::Vad, "Different Name"),
                &validator,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(repaired_tampered, ImportOutcome::Imported(record.clone()));
        assert_eq!(fs::read(&installed).unwrap(), bytes);

        // Symlink installed copy -> reported NotInstalled, never AlreadyExists,
        // and repair unlinks the symlink without touching its target.
        #[cfg(windows)]
        {
            use std::os::windows::fs::symlink_file;
            let outside = dir.path().join("canary-outside.gguf");
            let outside_bytes = b"outside-canary";
            fs::write(&outside, outside_bytes).unwrap();
            fs::remove_file(&installed).unwrap();
            symlink_file(&outside, &installed).unwrap();
            assert_eq!(store.installed_state(&record), ModelState::NotInstalled);
            assert_eq!(store.verified_state(&record), ModelState::NotInstalled);
            let repaired_link = store
                .import(
                    &request(&source, ModelRole::Vad, "Different Name"),
                    &validator,
                    &AtomicBool::new(false),
                )
                .unwrap();
            assert_eq!(repaired_link, ImportOutcome::Imported(record.clone()));
            assert!(is_safe_installed_file(&installed));
            assert_eq!(fs::read(&installed).unwrap(), bytes);
            assert_eq!(fs::read(&outside).unwrap(), outside_bytes);
        }
    }

    struct CancellingValidator;

    impl GgufRoleValidator for CancellingValidator {
        fn validate_role(
            &self,
            _path: &Path,
            _role: ModelRole,
            cancelled: &AtomicBool,
        ) -> Result<InferenceProvider, String> {
            cancelled.store(true, Ordering::SeqCst);
            Err("native validation observed cancellation".to_owned())
        }
    }

    #[test]
    fn validator_cancellation_returns_cancelled_and_leaves_no_partial() {
        let dir = TestDirectory::new("validator-cancel");
        let source = dir.path().join("cancel.gguf");
        fs::write(&source, gguf_bytes(b"cancel")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let outcome = store
            .import(
                &request(&source, ModelRole::Asr, "Cancel"),
                &CancellingValidator,
                &AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(outcome, ImportOutcome::Cancelled);
        assert!(store.records().is_empty());
        let role_dir = store.models_dir().join("asr");
        assert_eq!(fs::read_dir(role_dir).unwrap().count(), 0);
    }

    struct VadCppValidator;

    impl GgufRoleValidator for VadCppValidator {
        fn validate_role(
            &self,
            _path: &Path,
            role: ModelRole,
            _cancelled: &AtomicBool,
        ) -> Result<InferenceProvider, String> {
            if role != ModelRole::Vad {
                return Err("not a VAD model".to_owned());
            }
            Ok(InferenceProvider::VadCpp)
        }
    }

    #[test]
    fn validated_provider_is_persisted_and_resolved_without_filename_heuristics() {
        let dir = TestDirectory::new("provider-persistence");
        // A deliberately misleading filename must not affect provider identity.
        let source = dir.path().join("silero-looking-name.gguf");
        fs::write(&source, gguf_bytes(b"vad-cpp")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let outcome = store
            .import(
                &request(&source, ModelRole::Vad, "VadCpp Model"),
                &VadCppValidator,
                &AtomicBool::new(false),
            )
            .unwrap();
        let record = outcome.record().unwrap().clone();
        assert_eq!(record.provider, InferenceProvider::VadCpp);
        let saved = fs::read_to_string(store.path()).unwrap();
        assert!(saved.contains("\"vad-cpp\""));

        let reloaded = CatalogStore::load(store.path(), store.models_dir());
        let resolved = crate::model_catalog::resolve_model(
            Some(reloaded.as_ref()),
            reloaded.models_dir(),
            &record.id,
            ModelRole::Vad,
        )
        .unwrap();
        assert_eq!(resolved.provider, InferenceProvider::VadCpp);
        assert_eq!(resolved.path, record.installed_path(reloaded.models_dir()));
    }

    #[test]
    fn load_sweeps_only_current_pid_stale_partials() {
        let dir = TestDirectory::new("sweep");
        let asr_dir = dir.path().join("models/asr");
        let vad_dir = dir.path().join("models/vad");
        fs::create_dir_all(&asr_dir).unwrap();
        fs::create_dir_all(&vad_dir).unwrap();
        let own = asr_dir.join(format!(".import-{}.99.partial", std::process::id()));
        let other_pid = std::process::id().wrapping_add(1);
        let other = vad_dir.join(format!(".import-{other_pid}.0.partial"));
        let unrelated = asr_dir.join(".import-123.0.partial");
        fs::write(&own, b"stale").unwrap();
        fs::write(&other, b"active").unwrap();
        fs::write(&unrelated, b"keep").unwrap();

        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        assert!(store.warning().is_none());
        assert!(!own.exists(), "current-PID leftover partial removed");
        assert!(other.exists(), "other-PID partial preserved");
        assert!(unrelated.exists(), "non-matching partial preserved");
    }

    #[test]
    fn delete_imported_removes_only_the_record_and_artifact_and_is_idempotent() {
        let dir = TestDirectory::new("delete-imported");
        let source_one = dir.path().join("one.gguf");
        let source_two = dir.path().join("two.gguf");
        fs::write(&source_one, gguf_bytes(b"one")).unwrap();
        fs::write(&source_two, gguf_bytes(b"two")).unwrap();
        let store = CatalogStore::load(dir.path().join("catalog.json"), dir.path().join("models"));
        let one = store
            .import(
                &request(&source_one, ModelRole::Vad, "One"),
                &VadCppValidator,
                &AtomicBool::new(false),
            )
            .unwrap()
            .record()
            .unwrap()
            .clone();
        let two = store
            .import(
                &request(&source_two, ModelRole::Vad, "Two"),
                &VadCppValidator,
                &AtomicBool::new(false),
            )
            .unwrap()
            .record()
            .unwrap()
            .clone();
        let installed = one.installed_path(store.models_dir());
        assert!(installed.is_file());

        let outcome = store
            .delete_imported(&one.id, &AtomicBool::new(false))
            .unwrap();
        assert_eq!(outcome, DeleteOutcome::Deleted { removed_file: true });
        assert!(!installed.exists());
        assert!(
            source_one.exists(),
            "the user's source file is never deleted"
        );
        assert!(store.find(&one.id).is_none());
        assert!(store.find(&two.id).is_some());
        let reloaded = CatalogStore::load(store.path(), store.models_dir());
        assert_eq!(reloaded.records().len(), 1);
        assert!(reloaded.find(&two.id).is_some());
        assert_eq!(
            store
                .delete_imported(&one.id, &AtomicBool::new(false))
                .unwrap(),
            DeleteOutcome::AlreadyAbsent
        );
    }

    #[test]
    fn delete_imported_restores_quarantine_when_catalog_write_fails() {
        let dir = TestDirectory::new("delete-rollback");
        let source = dir.path().join("keep.gguf");
        fs::write(&source, gguf_bytes(b"keep-me")).unwrap();
        let catalog_path = dir.path().join("catalog.json");
        let store = CatalogStore::load(&catalog_path, dir.path().join("models"));
        let record = store
            .import(
                &request(&source, ModelRole::Vad, "Keep"),
                &VadCppValidator,
                &AtomicBool::new(false),
            )
            .unwrap()
            .record()
            .unwrap()
            .clone();
        let installed = record.installed_path(store.models_dir());
        let expected_bytes = fs::read(&installed).unwrap();

        // A read-only catalog file (Windows) or read-only parent directory
        // (Unix) makes the atomic catalog replacement fail.
        #[cfg(windows)]
        {
            let mut permissions = fs::metadata(&catalog_path).unwrap().permissions();
            permissions.set_readonly(true);
            fs::set_permissions(&catalog_path, permissions).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).unwrap();
        }
        let error = store
            .delete_imported(&record.id, &AtomicBool::new(false))
            .unwrap_err();
        assert!(error.contains("could not be saved"), "{error}");
        assert!(store.find(&record.id).is_some(), "record survived rollback");
        assert_eq!(fs::read(&installed).unwrap(), expected_bytes);
        let leftovers: Vec<_> = fs::read_dir(installed.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".delete-"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "no quarantine left behind after rollback"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    #[test]
    fn stale_quarantine_is_restored_before_commit_and_removed_after_commit() {
        let dir = TestDirectory::new("quarantine-recovery");
        let models = dir.path().join("models");
        let vad_dir = models.join("vad");
        fs::create_dir_all(&vad_dir).unwrap();
        let pid = std::process::id();
        let target = vad_dir.join("custom-vad-abc.gguf");

        // Uncommitted delete: target missing, quarantine present -> restored.
        let quarantine = vad_dir.join(format!(".delete-{pid}-0-custom-vad-abc.gguf.quarantine"));
        fs::write(&quarantine, b"GGUF-recover").unwrap();
        let _store = CatalogStore::load(dir.path().join("catalog.json"), &models);
        assert_eq!(fs::read(&target).unwrap(), b"GGUF-recover");
        assert!(!quarantine.exists());

        // Committed delete: target already replaced, quarantine present -> removed.
        let committed = vad_dir.join(format!(".delete-{pid}-1-custom-vad-abc.gguf.quarantine"));
        fs::write(&committed, b"GGUF-old").unwrap();
        let _store = CatalogStore::load(dir.path().join("catalog.json"), &models);
        assert!(!committed.exists());
        assert_eq!(fs::read(&target).unwrap(), b"GGUF-recover");
    }

    #[test]
    fn delete_builtin_artifact_is_idempotent_and_never_follows_symlinks() {
        let dir = TestDirectory::new("delete-builtin");
        let models = dir.path().join("models");
        let definition = crate::model_catalog::FIRERED_STREAM_VAD_Q8_0;
        let installed = definition.installed_path(&models);
        assert!(!delete_builtin_artifact(&definition, &models).unwrap());
        fs::create_dir_all(installed.parent().unwrap()).unwrap();
        fs::write(&installed, b"GGUF-firered").unwrap();
        assert!(delete_builtin_artifact(&definition, &models).unwrap());
        assert!(!installed.exists());

        let outside = dir.path().join("outside.gguf");
        fs::write(&outside, b"canary-outside").unwrap();
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(&outside, &installed).unwrap();
            assert!(delete_builtin_artifact(&definition, &models).unwrap());
            assert!(!installed.exists());
            assert_eq!(fs::read(&outside).unwrap(), b"canary-outside");
        }
    }
}
