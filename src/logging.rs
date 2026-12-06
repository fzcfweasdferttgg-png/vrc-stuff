//! Compact, bounded JSON diagnostics using flexi_logger.
//!
//! Transcripts, audio, API payloads, credentials, and tokens must never be logged.

use std::path::Path;
use std::str::FromStr;

use flexi_logger::{
    Cleanup, Criterion, Duplicate, FileSpec, FlexiLoggerError, Logger, LoggerHandle, Naming,
    WriteMode, json_format,
};
use serde::{Deserialize, Serialize};

const ROTATE_AFTER_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogMode {
    /// Errors only.
    Quiet,
    /// Errors, warnings, and important lifecycle events.
    #[default]
    Normal,
    /// Verbose diagnostics, with the same privacy restrictions.
    Debug,
}

impl LogMode {
    fn filter(self) -> &'static str {
        match self {
            Self::Quiet => "error",
            Self::Normal => "info",
            Self::Debug => "debug",
        }
    }
}

impl FromStr for LogMode {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "quiet" => Ok(Self::Quiet),
            "normal" => Ok(Self::Normal),
            "debug" => Ok(Self::Debug),
            _ => Err(format!(
                "unknown log mode {value:?}; expected quiet, normal, or debug"
            )),
        }
    }
}

pub struct Logging {
    handle: LoggerHandle,
}

impl Logging {
    pub fn init(directory: &Path, mode: LogMode) -> Result<Self, FlexiLoggerError> {
        let handle = Logger::try_with_str(mode.filter())?
            .log_to_file(
                FileSpec::default()
                    .directory(directory)
                    .basename("process")
                    .suffix("log"),
            )
            .format_for_files(json_format)
            .duplicate_to_stderr(Duplicate::All)
            .rotate(
                Criterion::Size(ROTATE_AFTER_BYTES),
                Naming::Numbers,
                Cleanup::KeepLogFiles(1),
            )
            .cleanup_in_background_thread(false)
            .write_mode(WriteMode::Direct)
            .start()?;
        Ok(Self { handle })
    }

    pub fn set_mode(&self, mode: LogMode) -> Result<(), FlexiLoggerError> {
        self.handle.parse_new_spec(mode.filter())
    }

    pub fn flush(&self) {
        self.handle.flush();
    }

    pub fn shutdown(&self) {
        self.handle.shutdown();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn modes_have_stable_names_and_defaults() {
        assert_eq!(LogMode::default(), LogMode::Normal);
        assert_eq!(LogMode::from_str("quiet").unwrap(), LogMode::Quiet);
        assert_eq!(LogMode::from_str("DEBUG").unwrap(), LogMode::Debug);
        assert!(LogMode::from_str("everything").is_err());
        assert_eq!(
            serde_json::to_string(&LogMode::Normal).unwrap(),
            "\"normal\""
        );
    }

    #[test]
    fn mode_changes_apply_without_recreating_the_logger() {
        let path = std::env::temp_dir().join(format!("hex-vrc-logging-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        let logging = Logging::init(&path, LogMode::Debug).unwrap();
        log::info!("hex-vrc-log-test-info");
        log::debug!("hex-vrc-log-test-debug");
        logging.set_mode(LogMode::Quiet).unwrap();
        log::warn!("hex-vrc-log-test-suppressed");
        log::error!("hex-vrc-log-test-error");
        logging.flush();
        logging.shutdown();

        let contents = std::fs::read_dir(&path)
            .unwrap()
            .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
            .collect::<String>();
        assert!(contents.contains("hex-vrc-log-test-info"));
        assert!(contents.contains("hex-vrc-log-test-debug"));
        assert!(!contents.contains("hex-vrc-log-test-suppressed"));
        assert!(contents.contains("hex-vrc-log-test-error"));
        std::fs::remove_dir_all(path).unwrap();
    }
}
