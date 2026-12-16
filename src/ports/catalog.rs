use std::path::PathBuf;

use crate::settings::{ModelArtifactSpec, ModelSourceHost};

use super::{CancellationToken, PortError};

#[derive(Clone, Debug, PartialEq)]
pub enum ModelInstallState {
    Missing,
    Ready,
    Corrupt { reason: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct ModelArtifactStatus {
    pub spec: ModelArtifactSpec,
    pub local_path: PathBuf,
    pub state: ModelInstallState,
}

/// Explicit model catalog and preparation port. Preparation is only ever
/// invoked by a user intent; no hidden network access occurs on startup.
pub trait ModelCatalogPort: Send + Sync {
    fn list(&self) -> Result<Vec<ModelArtifactStatus>, PortError>;

    fn verify(&self, spec: &ModelArtifactSpec) -> Result<ModelArtifactStatus, PortError>;

    fn prepare(
        &self,
        spec: &ModelArtifactSpec,
        host: ModelSourceHost,
        cancellation: CancellationToken,
    ) -> Result<ModelArtifactStatus, PortError>;
}
