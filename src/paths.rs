//! Portable-first path policy. Compiled runs never require per-machine storage.

use std::io;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppPaths {
    pub portable_root: PathBuf,
    pub settings_file: PathBuf,
    pub secrets_file: PathBuf,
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
        let user = root.join("data_user");
        Self {
            portable_root: root.clone(),
            settings_file: user.join("settings.json"),
            secrets_file: user.join("secrets.json"),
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
        assert_eq!(paths.models_dir, Path::new("P:/app/var/models"));
        assert_eq!(paths.logs_dir, Path::new("P:/app/var/logs"));
    }
}
