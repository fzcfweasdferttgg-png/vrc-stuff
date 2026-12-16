//! Portable path policy: every mutable application file lives under `var/`
//! beside the executable. No `AppData`, registry, or roaming profile is used.

use std::io;
use std::path::{Path, PathBuf};

pub const PORTABLE_VAR_DIR: &str = "var";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppPaths {
    pub installation_root: PathBuf,
    pub var_root: PathBuf,
    pub config_dir: PathBuf,
    pub settings_file: PathBuf,
    pub secrets_file: PathBuf,
    pub models_dir: PathBuf,
    pub registry_dir: PathBuf,
    pub fixtures_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub tmp_dir: PathBuf,
}

impl AppPaths {
    /// Resolve `<executable_dir>/var` from the running binary.
    pub fn discover() -> io::Result<Self> {
        Self::for_executable(&std::env::current_exe()?)
    }

    /// Resolve `<executable_dir>/var` from an explicit executable path.
    pub fn for_executable(executable: &Path) -> io::Result<Self> {
        let directory = executable.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "the executable path has no portable parent directory",
            )
        })?;
        if directory.as_os_str().is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "the executable path has no portable parent directory",
            ));
        }
        Ok(Self::under_var_root(directory.join(PORTABLE_VAR_DIR)))
    }

    /// Construct the portable layout from an explicit `var/` root.
    ///
    /// This is the single constructor used by both production discovery and
    /// isolated tests; all derived paths stay inside `var_root`.
    pub fn under_var_root(var_root: PathBuf) -> Self {
        let installation_root = var_root
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(|| var_root.clone(), Path::to_path_buf);
        let config_dir = var_root.join("config");
        Self {
            installation_root,
            settings_file: config_dir.join("settings.json"),
            secrets_file: config_dir.join("secrets.json"),
            config_dir,
            models_dir: var_root.join("models"),
            registry_dir: var_root.join("registry"),
            fixtures_dir: var_root.join("fixtures"),
            logs_dir: var_root.join("logs"),
            tmp_dir: var_root.join("tmp"),
            var_root,
        }
    }

    /// Create every managed directory if it does not already exist.
    pub fn ensure_directories(&self) -> io::Result<()> {
        for directory in [
            &self.var_root,
            &self.config_dir,
            &self.models_dir,
            &self.registry_dir,
            &self.fixtures_dir,
            &self.logs_dir,
            &self.tmp_dir,
        ] {
            std::fs::create_dir_all(directory)?;
        }
        Ok(())
    }

    /// Resolve a registered WAV fixture name inside `var/fixtures/`.
    ///
    /// Only plain file names ending in `.wav` are accepted so persisted
    /// settings cannot escape the portable fixture directory.
    pub fn fixture_path(&self, fixture_name: &str) -> io::Result<PathBuf> {
        let path = Path::new(fixture_name);
        let is_plain_name = path.components().count() == 1
            && path.file_name().is_some_and(|name| !name.is_empty())
            && path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"));
        if !is_plain_name {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "a WAV fixture must be a plain .wav file name under var/fixtures",
            ));
        }
        Ok(self.fixtures_dir.join(path))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use tempfile::tempdir;

    #[test]
    fn executable_discovery_places_var_beside_binary() {
        let exe = Path::new("P:/apps/prototype-1/prototype-1.exe");
        let paths = AppPaths::for_executable(exe).unwrap();
        assert_eq!(paths.installation_root, Path::new("P:/apps/prototype-1"));
        assert_eq!(paths.var_root, Path::new("P:/apps/prototype-1/var"));
    }

    #[test]
    fn executable_without_parent_is_rejected() {
        assert!(AppPaths::for_executable(Path::new("")).is_err());
        assert!(AppPaths::for_executable(Path::new("binary.exe")).is_err());
    }

    #[test]
    fn every_persistent_path_stays_inside_var_root() {
        let paths = AppPaths::under_var_root(PathBuf::from("P:/app/var"));
        let expected = [
            &paths.config_dir,
            &paths.settings_file,
            &paths.secrets_file,
            &paths.models_dir,
            &paths.registry_dir,
            &paths.fixtures_dir,
            &paths.logs_dir,
            &paths.tmp_dir,
        ];
        for path in expected {
            assert!(path.starts_with("P:/app/var"), "escaped var/: {path:?}");
        }
        assert_eq!(
            paths.settings_file,
            Path::new("P:/app/var/config/settings.json")
        );
        assert_eq!(
            paths.secrets_file,
            Path::new("P:/app/var/config/secrets.json")
        );
    }

    #[test]
    fn ensure_directories_and_fixture_resolution_are_deterministic() {
        let dir = tempdir().unwrap();
        let paths = AppPaths::under_var_root(dir.path().join("var"));
        paths.ensure_directories().unwrap();
        for directory in [
            &paths.config_dir,
            &paths.models_dir,
            &paths.registry_dir,
            &paths.fixtures_dir,
            &paths.logs_dir,
            &paths.tmp_dir,
        ] {
            assert!(directory.is_dir());
        }
        assert_eq!(
            paths.fixture_path("two-speakers.wav").unwrap(),
            paths.fixtures_dir.join("two-speakers.wav")
        );
        assert!(paths.fixture_path("../outside.wav").is_err());
        assert!(paths.fixture_path("nested/sample.wav").is_err());
        assert!(paths.fixture_path("sample.mp3").is_err());
    }
}
