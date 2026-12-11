//! Portable-first path policy. Compiled runs never require per-machine storage.

use std::io;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppPaths {
    pub portable_root: PathBuf,
    pub installation_root: PathBuf,
    pub prompts_dir: PathBuf,
    pub native_dir: PathBuf,
    pub overlay_dir: PathBuf,
    pub settings_file: PathBuf,
    pub secrets_file: PathBuf,
    pub catalog_file: PathBuf,
    pub models_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl AppPaths {
    pub fn discover() -> io::Result<Self> {
        if let Some(root) = std::env::var_os("HEX_VRC_DATA_DIR") {
            return Ok(Self::under_root(PathBuf::from(root)));
        }
        let executable = std::env::current_exe()?;
        let directory = executable.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the executable path has no portable parent directory",
            )
        })?;
        Ok(Self::under_root(directory.join("var")))
    }

    pub fn under_root(root: PathBuf) -> Self {
        let installation_root = root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| root.clone(), Path::to_path_buf);
        let user = root.join("data_user");
        Self {
            portable_root: root.clone(),
            prompts_dir: installation_root.join("assets").join("prompts"),
            native_dir: installation_root.join("native"),
            overlay_dir: installation_root.join("overlay"),
            installation_root,
            settings_file: user.join("settings.json"),
            secrets_file: user.join("secrets.json"),
            catalog_file: user.join("model_catalog.json"),
            models_dir: root.join("models"),
            logs_dir: root.join("logs"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_persistent_path_stays_inside_the_portable_root() {
        let paths = AppPaths::under_root(Path::new("P:/app/var").to_path_buf());
        assert_eq!(paths.portable_root, Path::new("P:/app/var"));
        assert_eq!(
            paths.settings_file,
            Path::new("P:/app/var/data_user/settings.json")
        );
        assert_eq!(
            paths.secrets_file,
            Path::new("P:/app/var/data_user/secrets.json")
        );
        assert_eq!(
            paths.catalog_file,
            Path::new("P:/app/var/data_user/model_catalog.json")
        );
        assert_eq!(paths.models_dir, Path::new("P:/app/var/models"));
        assert_eq!(paths.logs_dir, Path::new("P:/app/var/logs"));
        assert_eq!(paths.installation_root, Path::new("P:/app"));
        assert_eq!(paths.prompts_dir, Path::new("P:/app/assets/prompts"));
        assert_eq!(paths.native_dir, Path::new("P:/app/native"));
        assert_eq!(paths.overlay_dir, Path::new("P:/app/overlay"));
    }
}
