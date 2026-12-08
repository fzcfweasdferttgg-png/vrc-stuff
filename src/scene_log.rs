//! Live read-only VRChat scene provider: discovery and tailing of VRChat's
//! own `output_log_*.txt` files, driving the ported scene presence tracker.
//!
//! Port of PuriPuly Heart's `core/vrchat_scene_tailer.py` and
//! `core/vrchat_scene_service.py` (AGPL-3.0-or-later, local reference
//! revision `9d21a6ceb2b97752ae3e795895a94f802432887a`); see
//! `assets/prompts/LICENSE-PuriPuly-Heart`. The line parser, presence
//! tracker, and snapshot contract live in `scene`; this module only discovers
//! files, reads them, and feeds parsed events.
//!
//! Contract highlights, all preserved from PuriPuly:
//!
//! - The current log is selected from the VRChat process start time with
//!   PuriPuly's exact tolerances (name skew, creation-time tolerance, live
//!   freshness), preferring the newest live file and falling back to the
//!   process-origin file.
//! - Rotation to a newer file and same-file truncation both rebuild the
//!   roster from a full replay; a replaced or shrunk file is detected through
//!   the file identity (volume serial + file index + creation time), the
//!   offset, and the observed modification time.
//! - The roster becomes `ready` only after the log stays quiet for the
//!   quiescence interval, exactly PuriPuly's settling cadence.
//! - The provider is read-only: VRChat's log files are opened read-only and
//!   nothing is ever written outside hex-vrc's portable `var/`.
//!
//! Deliberate deviations and bounds:
//!
//! - No process identity watcher: VRChat exit is detected by polling the
//!   process table every interval (PuriPuly does the same whenever its watch
//!   is unhealthy).
//! - When process observation fails, the tracker is driven to `unavailable`
//!   and the roster is rebuilt from a full log replay on recovery (PuriPuly
//!   keeps its tracker and only overrides the published snapshot). The
//!   replayed roster is exact, so recovery never serves a stale count.
//! - Reads are bounded per poll call (byte budget, line-count budget) and
//!   line length is bounded; PuriPuly bounds only the read chunk. An
//!   overlong line is dropped whole so a truncated line can never parse as a
//!   scene event, and empty lines are skipped (they never parse).
//! - No log line content is ever logged; diagnostics carry statuses and I/O
//!   errors only.
//! - The process start time is read from the `pid:create_time` instance
//!   identity, whose tail is the native helper's raw FILETIME 100 ns tick
//!   count; it is converted to Unix seconds for comparison with file times.

use std::fmt;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::peer_resolver::{ProcessSnapshot, ProcessSnapshotPort, is_vrchat_executable};
use crate::scene::{
    SceneSnapshotProvider, SceneStatus, SharedSceneTracker, parse_vrchat_scene_line,
};

/// PuriPuly's selection tolerances, in seconds.
const NAME_SKEW_FUTURE_S: f64 = 120.0;
const NAME_BEFORE_START_TOLERANCE_S: f64 = 5.0;
const CTIME_TOLERANCE_S: f64 = 120.0;
const MTIME_AFTER_START_TOLERANCE_S: f64 = 1.0;
const LIVE_FRESHNESS_S: f64 = 30.0;
const CREATION_SKEW_S: f64 = 0.001;

/// PuriPuly's service cadence.
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(3);
pub const DEFAULT_QUIESCENCE: Duration = Duration::from_secs(2);

/// Read bounds. PuriPuly reads 64 KiB chunks without further limits; hex-vrc
/// additionally caps the bytes, lines, and line length of one read call so a
/// pathological log can never grow memory without bound. A capped read
/// simply continues at the next poll.
pub const DEFAULT_READ_CHUNK_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_READ_BYTES: usize = 8 * 1024 * 1024;
pub const DEFAULT_MAX_LINE_BYTES: usize = 64 * 1024;
pub const DEFAULT_MAX_LINES_PER_READ: usize = 65_536;

/// How often the worker thread checks for cancellation while sleeping
/// between polls. Shutdown latency stays bounded by this granularity plus
/// one in-flight poll: one process-snapshot call (the native snapshot port's
/// `list-processes` timeout, 5 s), one directory scan, and one bounded read.
const SHUTDOWN_POLL_GRANULARITY: Duration = Duration::from_millis(50);

/// Seconds between the FILETIME epoch (1601-01-01) and the Unix epoch.
const FILETIME_UNIX_EPOCH_OFFSET_S: f64 = 11_644_473_600.0;

/// VRChat's own log directory (`%USERPROFILE%\AppData\LocalLow\VRChat\VRChat`),
/// read-only. Mirrors PuriPuly's `default_vrchat_log_directory`: a non-empty
/// `USERPROFILE`, then `Path.home()`'s Windows fallback `HOMEDRIVE` +
/// `HOMEPATH`. When no home directory can be determined there is no default
/// log directory: `None`, never a guessed current-directory-relative path
/// (PuriPuly's `Path.home()` would raise there; hex-vrc degrades the scene
/// instead of reading from the process working directory).
pub fn default_vrchat_log_directory() -> Option<PathBuf> {
    vrchat_log_directory(home_directory_from(
        std::env::var_os("USERPROFILE").as_deref(),
        std::env::var_os("HOMEDRIVE").as_deref(),
        std::env::var_os("HOMEPATH").as_deref(),
    ))
}

/// PuriPuly's `Path.home()` fallback on Windows, as a pure mapping so tests
/// never touch the process environment: a non-empty `USERPROFILE` wins (the
/// same non-empty check PuriPuly applies before calling `Path.home()`), then
/// `HOMEDRIVE` + `HOMEPATH` concatenated exactly like Python's
/// `os.environ.get("HOMEDRIVE", "") + HOMEPATH`. An empty `HOMEPATH` is no
/// home at all, so a missing or empty environment yields `None` rather than
/// a relative path.
fn home_directory_from(
    userprofile: Option<&std::ffi::OsStr>,
    homedrive: Option<&std::ffi::OsStr>,
    homepath: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(profile) = userprofile.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(profile));
    }
    let homepath = homepath.filter(|value| !value.is_empty())?;
    let mut home = homedrive.map_or_else(std::ffi::OsString::new, std::ffi::OsStr::to_os_string);
    home.push(homepath);
    Some(PathBuf::from(home))
}

/// `AppData\LocalLow\VRChat\VRChat` under a resolved home directory.
fn vrchat_log_directory(home: Option<PathBuf>) -> Option<PathBuf> {
    home.map(|home| {
        home.join("AppData")
            .join("LocalLow")
            .join("VRChat")
            .join("VRChat")
    })
}

/// Parse a VRChat log file name (`output_log_YYYY-MM-DD_HH-MM-SS.txt`) into
/// the local start time as Unix seconds, like PuriPuly's `log_start_time`.
/// The name is interpreted in the local time zone; a name that does not
/// round-trip (a local time inside a DST gap) or that is not positive is
/// rejected.
pub fn log_start_time(file_name: &str) -> Option<f64> {
    let stem = file_name
        .strip_prefix("output_log_")?
        .strip_suffix(".txt")?;
    let bytes = stem.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'_'
        || bytes[13] != b'-'
        || bytes[16] != b'-'
    {
        return None;
    }
    let number = |range: std::ops::Range<usize>| -> Option<i8> {
        let slice = &bytes[range];
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(slice).ok()?.parse().ok()
    };
    let year: i16 = std::str::from_utf8(&bytes[0..4]).ok()?.parse().ok()?;
    let month = number(5..7)?;
    let day = number(8..10)?;
    let hour = number(11..13)?;
    let minute = number(14..16)?;
    let second = number(17..19)?;
    let datetime = jiff::civil::DateTime::new(year, month, day, hour, minute, second, 0).ok()?;
    let zoned = datetime
        .to_zoned_datetime(jiff::tz::TimeZone::system())
        .ok()?;
    // PuriPuly round-trips through localtime and rejects names whose local
    // components do not survive the conversion (nonexistent local times).
    if zoned.datetime() != datetime {
        return None;
    }
    let seconds = zoned.timestamp().as_second();
    (seconds > 0).then_some(seconds as f64)
}

/// One discovered log file with the times the selection rules compare.
#[derive(Clone, Debug)]
pub struct SceneLogCandidate {
    pub path: PathBuf,
    /// Start time parsed from the file name, local time as Unix seconds.
    pub name_time: f64,
    /// File creation time as Unix seconds.
    pub created: f64,
    /// File modification time as Unix seconds.
    pub modified: f64,
}

/// Select the current VRChat log among `candidates` for the process that
/// started at `create_time`, observed at `now`. Exact port of PuriPuly's
/// `select_vrchat_log`: prefer the newest live file owned by this process
/// lifecycle, then the newest file created at the process start.
pub fn select_vrchat_log(
    candidates: &[SceneLogCandidate],
    create_time: f64,
    now: f64,
) -> Option<&SceneLogCandidate> {
    let start_second = create_time.floor();
    let owned: Vec<&SceneLogCandidate> = candidates
        .iter()
        .filter(|candidate| {
            candidate.name_time <= now + NAME_SKEW_FUTURE_S
                && candidate.name_time >= start_second - NAME_BEFORE_START_TOLERANCE_S
                && (candidate.name_time >= start_second
                    || (candidate.created - create_time).abs() <= CTIME_TOLERANCE_S)
                && !(candidate.name_time == start_second
                    && candidate.created < create_time - CREATION_SKEW_S)
        })
        .collect();
    let live: Vec<&SceneLogCandidate> = owned
        .iter()
        .copied()
        .filter(|candidate| {
            candidate.modified >= now - LIVE_FRESHNESS_S
                && candidate.modified >= create_time - MTIME_AFTER_START_TOLERANCE_S
        })
        .collect();
    if let Some(newest) = newest(&live) {
        return Some(newest);
    }
    let origin: Vec<&SceneLogCandidate> = owned
        .iter()
        .copied()
        .filter(|candidate| {
            (candidate.created - create_time).abs() <= CTIME_TOLERANCE_S
                && candidate.modified >= create_time - MTIME_AFTER_START_TOLERANCE_S
        })
        .collect();
    newest(&origin)
}

/// PuriPuly's `_newest`: maximal by (name time, modification time, file
/// name).
fn newest<'a>(candidates: &[&'a SceneLogCandidate]) -> Option<&'a SceneLogCandidate> {
    candidates.iter().copied().max_by(|a, b| {
        a.name_time
            .partial_cmp(&b.name_time)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| {
                a.modified
                    .partial_cmp(&b.modified)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| file_name(&a.path).cmp(&file_name(&b.path)))
    })
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// True when `selected` is strictly newer than `current` by PuriPuly's
/// `(name_time, created, modified)` ordering.
fn is_newer(selected: &SceneLogCandidate, current: &SceneLogCandidate) -> bool {
    (selected.name_time, selected.created, selected.modified)
        > (current.name_time, current.created, current.modified)
}

/// Why a tail read failed. `Truncated` means the file was replaced, shrunk,
/// or rewritten in place; the caller rebuilds by replaying from the start.
/// `Io` is any other read failure; the caller degrades the scene.
#[derive(Debug)]
pub enum SceneLogReadError {
    Truncated,
    Io(std::io::Error),
}

impl fmt::Display for SceneLogReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("the VRChat log was truncated or replaced"),
            Self::Io(error) => write!(formatter, "the VRChat log could not be read: {error}"),
        }
    }
}

impl std::error::Error for SceneLogReadError {}

/// Stable identity of an open log file, mirroring PuriPuly's
/// `(st_dev, st_ino, st_ctime)` on Windows and `(st_dev, st_ino)` elsewhere.
/// A same-path replacement changes the identity even when the size matches.
///
/// On Windows, std's `file_index`/`volume_serial_number` are still unstable,
/// so the identity is the creation time (PuriPuly's `st_ctime` on Windows is
/// the creation time too). A replacement normally gets a new creation time;
/// a same-size in-place rewrite keeps it and is caught by the observed
/// modification-time check instead, exactly the two cases PuriPuly's tests
/// cover. NTFS tunneling can preserve the creation time across a rename, so
/// the modification-time check is also the backstop for a same-size
/// replacement whose writes land in a different timestamp tick.
#[cfg(windows)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    creation_time: u64,
}

#[cfg(windows)]
fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    use std::os::windows::fs::MetadataExt;
    FileIdentity {
        creation_time: metadata.creation_time(),
    }
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}

#[cfg(not(any(windows, unix)))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIdentity {
    created: Option<SystemTime>,
    modified: SystemTime,
    len: u64,
}

#[cfg(not(any(windows, unix)))]
fn file_identity(metadata: &std::fs::Metadata) -> FileIdentity {
    FileIdentity {
        created: metadata.created().ok(),
        modified: metadata.modified().unwrap_or(UNIX_EPOCH),
        len: metadata.len(),
    }
}

fn system_time_seconds(time: SystemTime) -> f64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Incremental reader for one VRChat log file. Port of PuriPuly's
/// `VrchatSceneLogTailer` with the additional read bounds documented at the
/// module level. All state is owned; the type is not shared across threads.
pub struct SceneLogTailer {
    log_directory: PathBuf,
    read_chunk_bytes: usize,
    max_read_bytes: usize,
    max_line_bytes: usize,
    max_lines_per_read: usize,
    path: Option<PathBuf>,
    offset: u64,
    /// Undecoded bytes of the current partial line (no terminator yet).
    pending: Vec<u8>,
    /// Inside an overlong line: drop bytes until the next newline.
    discarding: bool,
    identity: Option<FileIdentity>,
    observed_modified: Option<SystemTime>,
}

impl SceneLogTailer {
    pub fn new(log_directory: PathBuf) -> Self {
        Self::with_limits(
            log_directory,
            DEFAULT_READ_CHUNK_BYTES,
            DEFAULT_MAX_READ_BYTES,
            DEFAULT_MAX_LINE_BYTES,
            DEFAULT_MAX_LINES_PER_READ,
        )
    }

    pub fn with_limits(
        log_directory: PathBuf,
        read_chunk_bytes: usize,
        max_read_bytes: usize,
        max_line_bytes: usize,
        max_lines_per_read: usize,
    ) -> Self {
        Self {
            log_directory,
            read_chunk_bytes: read_chunk_bytes.max(1),
            max_read_bytes: max_read_bytes.max(1),
            max_line_bytes: max_line_bytes.max(1),
            max_lines_per_read: max_lines_per_read.max(1),
            path: None,
            offset: 0,
            pending: Vec::new(),
            discarding: false,
            identity: None,
            observed_modified: None,
        }
    }

    /// Forget the tailed file (PuriPuly replaces the tailer instance; the
    /// directory and bounds stay).
    pub fn reset(&mut self) {
        self.path = None;
        self.offset = 0;
        self.pending.clear();
        self.discarding = false;
        self.identity = None;
        self.observed_modified = None;
    }

    pub fn active_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Discover `output_log_*.txt` files with parseable names. A missing or
    /// unreadable directory yields an empty list, like PuriPuly.
    pub fn scan_candidates(&self) -> Vec<SceneLogCandidate> {
        let Ok(entries) = std::fs::read_dir(&self.log_directory) else {
            return Vec::new();
        };
        let mut found = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(name_time) = log_start_time(name) else {
                continue;
            };
            let Ok(metadata) = std::fs::metadata(&path) else {
                continue;
            };
            let (Ok(created), Ok(modified)) = (metadata.created(), metadata.modified()) else {
                continue;
            };
            found.push(SceneLogCandidate {
                path,
                name_time,
                created: system_time_seconds(created),
                modified: system_time_seconds(modified),
            });
        }
        found
    }

    /// Start replaying `path` from the beginning, returning the complete
    /// lines read (bounded by the read budgets; the remainder is picked up
    /// by later [`Self::read_new_lines`] calls).
    pub fn begin_replay(&mut self, path: &Path) -> Result<Vec<String>, SceneLogReadError> {
        self.path = Some(path.to_path_buf());
        self.offset = 0;
        self.pending.clear();
        self.discarding = false;
        self.identity = None;
        self.observed_modified = None;
        let lines = self.consume(path, 0)?;
        self.record_observation(path);
        Ok(lines)
    }

    /// Read newly appended complete lines. Detects replacement, truncation,
    /// and same-size in-place rewrites exactly like PuriPuly.
    pub fn read_new_lines(&mut self) -> Result<Vec<String>, SceneLogReadError> {
        let Some(path) = self.path.clone() else {
            return Ok(Vec::new());
        };
        let metadata = std::fs::metadata(&path).map_err(SceneLogReadError::Io)?;
        let identity = file_identity(&metadata);
        if self.identity.is_some_and(|known| known != identity) {
            return Err(SceneLogReadError::Truncated);
        }
        let modified = metadata.modified().map_err(SceneLogReadError::Io)?;
        let size = metadata.len();
        if size < self.offset {
            return Err(SceneLogReadError::Truncated);
        }
        if size == self.offset {
            if self
                .observed_modified
                .is_some_and(|known| known != modified)
            {
                return Err(SceneLogReadError::Truncated);
            }
            return Ok(Vec::new());
        }
        let lines = self.consume(&path, self.offset)?;
        self.record_observation(&path);
        Ok(lines)
    }

    fn record_observation(&mut self, path: &Path) {
        let Ok(metadata) = std::fs::metadata(path) else {
            return;
        };
        self.identity = Some(file_identity(&metadata));
        self.observed_modified = metadata.modified().ok();
    }

    /// Read up to the byte/line budgets from `start`, returning the complete
    /// lines found. The offset advances only past consumed bytes, so a
    /// capped read resumes where it stopped.
    fn consume(&mut self, path: &Path, start: u64) -> Result<Vec<String>, SceneLogReadError> {
        let mut file = std::fs::File::open(path).map_err(SceneLogReadError::Io)?;
        file.seek(SeekFrom::Start(start))
            .map_err(SceneLogReadError::Io)?;
        let mut lines = Vec::new();
        let mut budget = self.max_read_bytes;
        let mut chunk = vec![0_u8; self.read_chunk_bytes];
        while budget > 0 && lines.len() < self.max_lines_per_read {
            let want = chunk.len().min(budget);
            let read = file
                .read(&mut chunk[..want])
                .map_err(SceneLogReadError::Io)?;
            if read == 0 {
                break;
            }
            budget -= read;
            let consumed = self.consume_bytes(&chunk[..read], &mut lines);
            self.offset += consumed as u64;
            if consumed < read {
                break;
            }
        }
        Ok(lines)
    }

    /// Split `data` into complete lines, carrying the partial tail in
    /// `self.pending`. Returns the number of bytes consumed; bytes past the
    /// line-count budget are left for the next read. Overlong lines are
    /// dropped whole and empty lines are skipped, so neither can ever reach
    /// the scene parser.
    fn consume_bytes(&mut self, data: &[u8], lines: &mut Vec<String>) -> usize {
        let mut rest = data;
        while !rest.is_empty() {
            if lines.len() >= self.max_lines_per_read {
                break;
            }
            if self.discarding {
                match rest.iter().position(|byte| *byte == b'\n') {
                    Some(position) => {
                        self.discarding = false;
                        rest = &rest[position + 1..];
                    }
                    None => {
                        rest = &rest[rest.len()..];
                    }
                }
                continue;
            }
            match rest.iter().position(|byte| *byte == b'\n') {
                Some(position) => {
                    if self.pending.len() + position > self.max_line_bytes {
                        // Overlong line: drop it whole so a truncated line
                        // can never parse as a scene event.
                        self.pending.clear();
                        rest = &rest[position + 1..];
                        continue;
                    }
                    self.pending.extend_from_slice(&rest[..position]);
                    let mut line = std::mem::take(&mut self.pending);
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    if !line.is_empty() {
                        lines.push(String::from_utf8_lossy(&line).into_owned());
                    }
                    rest = &rest[position + 1..];
                }
                None => {
                    self.pending.extend_from_slice(rest);
                    if self.pending.len() > self.max_line_bytes {
                        self.pending.clear();
                        self.discarding = true;
                    }
                    rest = &rest[rest.len()..];
                }
            }
        }
        data.len() - rest.len()
    }
}

impl fmt::Debug for SceneLogTailer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SceneLogTailer")
            .field("log_directory", &self.log_directory)
            .field("active_path", &self.path)
            .field("offset", &self.offset)
            .finish()
    }
}

/// Configuration for the scene log service and its worker.
#[derive(Clone, Debug)]
pub struct SceneLogConfig {
    pub log_directory: PathBuf,
    pub poll_interval: Duration,
    pub quiescence: Duration,
    pub read_chunk_bytes: usize,
    pub max_read_bytes: usize,
    pub max_line_bytes: usize,
    pub max_lines_per_read: usize,
}

impl SceneLogConfig {
    pub fn new(log_directory: PathBuf) -> Self {
        Self {
            log_directory,
            poll_interval: DEFAULT_POLL_INTERVAL,
            quiescence: DEFAULT_QUIESCENCE,
            read_chunk_bytes: DEFAULT_READ_CHUNK_BYTES,
            max_read_bytes: DEFAULT_MAX_READ_BYTES,
            max_line_bytes: DEFAULT_MAX_LINE_BYTES,
            max_lines_per_read: DEFAULT_MAX_LINES_PER_READ,
        }
    }
}

/// The scene lifecycle state machine, port of PuriPuly's
/// `VrchatSceneService` without its asyncio shell. The caller supplies both
/// clocks on every poll: `monotonic` (seconds, for the quiescence cadence)
/// and `wall` (Unix seconds, for log selection). All file and process I/O
/// happens inside [`Self::poll_once`]; nothing is queued, and diagnostics
/// never carry log line content.
pub struct SceneLogService<P> {
    config: SceneLogConfig,
    snapshots: P,
    tracker: SharedSceneTracker,
    tailer: SceneLogTailer,
    in_lifecycle: bool,
    instance_id: Option<String>,
    create_time: Option<f64>,
    log_candidate: Option<SceneLogCandidate>,
    last_activity: f64,
    observation_failed: bool,
}

impl<P: ProcessSnapshotPort> SceneLogService<P> {
    pub fn new(config: SceneLogConfig, snapshots: P, tracker: SharedSceneTracker) -> Self {
        let tailer = SceneLogTailer::with_limits(
            config.log_directory.clone(),
            config.read_chunk_bytes,
            config.max_read_bytes,
            config.max_line_bytes,
            config.max_lines_per_read,
        );
        Self {
            config,
            snapshots,
            tracker,
            tailer,
            in_lifecycle: false,
            instance_id: None,
            create_time: None,
            log_candidate: None,
            last_activity: 0.0,
            observation_failed: false,
        }
    }

    pub fn tracker(&self) -> &SharedSceneTracker {
        &self.tracker
    }

    pub fn active_log_path(&self) -> Option<&Path> {
        self.tailer.active_path()
    }

    /// One poll step: observe the VRChat process, (re)build the roster on
    /// lifecycle changes, follow rotation and truncation, and settle a
    /// syncing roster once the log stays quiet.
    pub fn poll_once(&mut self, monotonic: f64, wall: f64) {
        let snapshots = match self.snapshots.snapshots() {
            Ok(snapshots) => snapshots,
            Err(error) => {
                // Process observation failed: publish unavailable like
                // PuriPuly, and force a roster rebuild from the log on
                // recovery (the tracker was dropped, so the replayed roster
                // is the exact one). The warning fires once per outage.
                if !self.observation_failed {
                    log::warn!("VRChat scene process observation failed: {error}");
                }
                self.observation_failed = true;
                self.tracker.mark_unavailable();
                return;
            }
        };
        let was_failed = std::mem::replace(&mut self.observation_failed, false);
        let Some((instance_id, create_time)) = find_vrchat_identity(&snapshots) else {
            self.end_lifecycle();
            return;
        };
        if !self.in_lifecycle
            || self.instance_id.as_deref() != Some(instance_id.as_str())
            || was_failed
        {
            self.begin_lifecycle(instance_id, create_time, monotonic, wall);
            return;
        }
        self.poll_log(wall, monotonic);
        self.settle_if_quiet(monotonic);
    }

    fn begin_lifecycle(
        &mut self,
        instance_id: String,
        create_time: f64,
        monotonic: f64,
        wall: f64,
    ) {
        self.in_lifecycle = true;
        self.instance_id = Some(instance_id);
        self.create_time = Some(create_time);
        self.log_candidate = None;
        self.tailer.reset();
        self.tracker.reset();
        self.touch(monotonic);
        self.replay_current(wall, monotonic);
    }

    fn end_lifecycle(&mut self) {
        if !self.in_lifecycle {
            self.tracker.mark_unavailable();
            return;
        }
        self.in_lifecycle = false;
        self.instance_id = None;
        self.create_time = None;
        self.log_candidate = None;
        self.tailer.reset();
        self.tracker.mark_unavailable();
    }

    /// Select and replay the current log for a fresh lifecycle. No selected
    /// log leaves the tracker syncing; a later poll rebuilds once one
    /// appears.
    fn replay_current(&mut self, wall: f64, monotonic: f64) {
        let Some(create_time) = self.create_time else {
            return;
        };
        let found = self.tailer.scan_candidates();
        let Some(selected) = select_vrchat_log(&found, create_time, wall) else {
            return;
        };
        let selected = selected.clone();
        let Ok(lines) = self.tailer.begin_replay(&selected.path) else {
            self.mark_file_failure();
            return;
        };
        self.log_candidate = Some(selected);
        self.feed_lines(&lines);
        self.touch(monotonic);
        self.settle_if_quiet(monotonic);
    }

    /// Follow the tailed log: rebuild on rotation to a newer file, rebuild
    /// in place on truncation, degrade on read failure, and feed appended
    /// lines.
    fn poll_log(&mut self, wall: f64, monotonic: f64) {
        let Some(create_time) = self.create_time else {
            return;
        };
        let found = self.tailer.scan_candidates();
        let selected = select_vrchat_log(&found, create_time, wall).cloned();
        if selected.is_none() && self.log_candidate.is_none() {
            return;
        }
        let rebuild_to = match (&selected, &self.log_candidate) {
            (Some(candidate), None) => Some(candidate.clone()),
            (Some(candidate), Some(current))
                if candidate.path != current.path && is_newer(candidate, current) =>
            {
                Some(candidate.clone())
            }
            _ => None,
        };
        if let Some(candidate) = rebuild_to {
            self.rebuild(candidate, monotonic);
            return;
        }
        match self.tailer.read_new_lines() {
            Ok(lines) => {
                if self.feed_lines(&lines) > 0 {
                    self.touch(monotonic);
                }
                self.settle_if_quiet(monotonic);
            }
            Err(SceneLogReadError::Truncated) => self.rebuild_same_file(monotonic),
            Err(SceneLogReadError::Io(error)) => self.mark_file_failure_with(&error),
        }
    }

    /// Rotation: a newer log file exists, so the roster is rebuilt from its
    /// full replay.
    fn rebuild(&mut self, selected: SceneLogCandidate, monotonic: f64) {
        self.tracker.on_transition();
        self.touch(monotonic);
        let Ok(lines) = self.tailer.begin_replay(&selected.path) else {
            self.mark_file_failure();
            return;
        };
        self.log_candidate = Some(selected);
        self.feed_lines(&lines);
        self.touch(monotonic);
        self.settle_if_quiet(monotonic);
    }

    /// Truncation or replacement of the tailed file: replay the same path
    /// from the start.
    fn rebuild_same_file(&mut self, monotonic: f64) {
        let Some(current) = self.log_candidate.clone() else {
            self.tracker.on_transition();
            return;
        };
        self.tracker.on_transition();
        let Ok(lines) = self.tailer.begin_replay(&current.path) else {
            self.mark_file_failure();
            return;
        };
        self.feed_lines(&lines);
        self.touch(monotonic);
        self.settle_if_quiet(monotonic);
    }

    /// Promote a syncing roster to ready only once the log stayed quiet for
    /// the quiescence interval, exactly PuriPuly's settling cadence.
    fn settle_if_quiet(&mut self, monotonic: f64) {
        if !self.in_lifecycle {
            return;
        }
        if self.tracker.snapshot().status() != SceneStatus::Syncing {
            return;
        }
        if monotonic - self.last_activity < self.config.quiescence.as_secs_f64() {
            return;
        }
        self.tracker.settle_if_quiet();
    }

    fn feed_lines(&mut self, lines: &[String]) -> usize {
        let mut parsed = 0;
        for line in lines {
            if let Some(event) = parse_vrchat_scene_line(line) {
                parsed += 1;
                self.tracker.on_event(&event);
            }
        }
        parsed
    }

    fn mark_file_failure(&mut self) {
        let before = self.tracker.snapshot().status();
        self.tracker.on_file_failure();
        let after = self.tracker.snapshot().status();
        if before != after {
            log::warn!("VRChat scene log failure: scene status {before} -> {after}");
        }
    }

    fn mark_file_failure_with(&mut self, error: &std::io::Error) {
        let before = self.tracker.snapshot().status();
        self.tracker.on_file_failure();
        let after = self.tracker.snapshot().status();
        if before != after {
            log::warn!("VRChat scene log read failed ({error}): scene status {before} -> {after}");
        }
    }

    fn touch(&mut self, monotonic: f64) {
        self.last_activity = monotonic;
    }
}

/// Find the newest current-user VRChat process and its start time, port of
/// PuriPuly's `_find_vrchat_identity`. Unlike the peer capture resolver,
/// several VRChat processes are not ambiguous here: the newest instance wins.
fn find_vrchat_identity(snapshots: &[ProcessSnapshot]) -> Option<(String, f64)> {
    let mut best: Option<(String, f64)> = None;
    for snapshot in snapshots {
        if !snapshot.is_current_user || snapshot.pid == 0 {
            continue;
        }
        let Some(path) = snapshot.executable_path.as_deref() else {
            continue;
        };
        if !is_vrchat_executable(path) {
            continue;
        }
        let Some(instance_id) = snapshot.instance_id.as_deref() else {
            continue;
        };
        let Some(create_time) = create_time_seconds(instance_id) else {
            continue;
        };
        if best
            .as_ref()
            .is_none_or(|(_, best_time)| create_time > *best_time)
        {
            best = Some((instance_id.to_owned(), create_time));
        }
    }
    best
}

/// Extract the process start time (Unix seconds) from a `pid:create_time`
/// instance identity. The tail is the native helper's raw FILETIME 100 ns
/// tick count; non-positive Unix times are rejected like PuriPuly's.
fn create_time_seconds(instance_id: &str) -> Option<f64> {
    let (_, tail) = instance_id.rsplit_once(':')?;
    let ticks: u64 = tail.parse().ok()?;
    let seconds = ticks as f64 / 10_000_000.0 - FILETIME_UNIX_EPOCH_OFFSET_S;
    (seconds > 0.0).then_some(seconds)
}

fn wall_seconds() -> f64 {
    system_time_seconds(SystemTime::now())
}

/// Owned worker thread driving a [`SceneLogService`]. The tracker is shared
/// with consumers (the translation stage) through [`Self::provider`];
/// [`Self::shutdown`] cancels and joins the thread. Shutdown latency is
/// bounded by the cancel-check granularity plus one in-flight poll — one
/// process-snapshot call (the native snapshot port's `list-processes`
/// timeout, 5 s), one directory scan, and one bounded read; dropping the
/// worker shuts it down as well.
pub struct SceneLogWorker {
    tracker: SharedSceneTracker,
    cancel: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SceneLogWorker {
    pub fn start<P>(config: SceneLogConfig, snapshots: P) -> std::io::Result<Self>
    where
        P: ProcessSnapshotPort + Send + 'static,
    {
        if config.poll_interval.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "the scene poll interval must be positive",
            ));
        }
        let tracker = SharedSceneTracker::new();
        // PuriPuly's service publishes unavailable until a VRChat process
        // lifecycle begins; a fresh tracker would read syncing.
        tracker.mark_unavailable();
        let cancel = Arc::new(AtomicBool::new(false));
        let thread_tracker = tracker.clone();
        let thread_cancel = Arc::clone(&cancel);
        let poll_interval = config.poll_interval;
        let handle = std::thread::Builder::new()
            .name("vrchat-scene-log".into())
            .spawn(move || {
                let mut service = SceneLogService::new(config, snapshots, thread_tracker);
                let started = Instant::now();
                loop {
                    if thread_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    service.poll_once(started.elapsed().as_secs_f64(), wall_seconds());
                    let deadline = Instant::now() + poll_interval;
                    loop {
                        let remaining = deadline.saturating_duration_since(Instant::now());
                        if remaining.is_zero() {
                            break;
                        }
                        if thread_cancel.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(remaining.min(SHUTDOWN_POLL_GRANULARITY));
                    }
                }
            })?;
        Ok(Self {
            tracker,
            cancel,
            handle: Some(handle),
        })
    }

    /// The snapshot provider consumers attach to a translation stage.
    pub fn provider(&self) -> Arc<dyn SceneSnapshotProvider> {
        Arc::new(self.tracker.clone())
    }

    /// The shared tracker, for diagnostics and tests.
    pub fn tracker(&self) -> SharedSceneTracker {
        self.tracker.clone()
    }

    /// Cancel the worker and join its thread. Bounded: the loop checks the
    /// cancel flag at least every [`SHUTDOWN_POLL_GRANULARITY`], and one
    /// in-flight poll adds one process-snapshot call (the native snapshot
    /// port's `list-processes` timeout, 5 s), one directory scan, and one
    /// byte/line-bounded read.
    pub fn shutdown(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SceneLogWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl fmt::Debug for SceneLogWorker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let snapshot = self.tracker.snapshot();
        formatter
            .debug_struct("SceneLogWorker")
            .field("status", &snapshot.status())
            .field("participant_count", &snapshot.participant_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::peer_resolver::{ProcessSnapshot, ScriptedSnapshots, SnapshotError};
    use crate::scene::SceneSnapshot;
    use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "hex-vrc-scene-log-{label}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, AtomicOrdering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    /// Give a file a deterministically distinct modification time, so
    /// replacement detection never depends on two writes landing in
    /// different timestamp ticks (NTFS tunneling can also preserve the
    /// creation time across a rename; the observed-mtime check is the
    /// documented backstop).
    fn bump_modified(path: &Path) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
    }

    fn candidate(path: &str, name_time: f64, created: f64, modified: f64) -> SceneLogCandidate {
        SceneLogCandidate {
            path: PathBuf::from(path),
            name_time,
            created,
            modified,
        }
    }

    fn filetime_ticks(unix_seconds: f64) -> u64 {
        ((unix_seconds + FILETIME_UNIX_EPOCH_OFFSET_S) * 10_000_000.0) as u64
    }

    fn vrchat_snapshot(pid: u32, unix_seconds: f64) -> ProcessSnapshot {
        ProcessSnapshot::current_user(
            pid,
            None,
            r"C:\Games\VRChat\VRChat.exe",
            filetime_ticks(unix_seconds),
        )
    }

    fn log_name(unix_seconds: f64) -> String {
        let timestamp = jiff::Timestamp::from_second(unix_seconds as i64).unwrap();
        let zoned = timestamp.to_zoned_datetime(jiff::tz::TimeZone::system());
        let datetime = zoned.datetime();
        format!(
            "output_log_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}.txt",
            datetime.year(),
            datetime.month(),
            datetime.day(),
            datetime.hour(),
            datetime.minute(),
            datetime.second()
        )
    }

    fn scene_line(payload: &str) -> String {
        format!("2026.09.07 01:48:58 Debug      -  [Behaviour] {payload}")
    }

    fn roster_block(names: &[&str], ids: &[&str], local: &str) -> String {
        let mut lines = vec![
            scene_line("Entering Room: Testville"),
            scene_line("Joining wrld_12345678-1234-4234-8234-123456789012:12345"),
        ];
        for (name, id) in names.iter().zip(ids) {
            lines.push(scene_line(&format!("OnPlayerJoined {name} ({id})")));
        }
        for name in names {
            if *name == local {
                lines.push(scene_line(&format!(
                    "Initialized PlayerAPI \"{name}\" is local"
                )));
            } else {
                lines.push(scene_line(&format!(
                    "Initialized PlayerAPI \"{name}\" is remote"
                )));
            }
        }
        lines.join("\n") + "\n"
    }

    // default_vrchat_log_directory's home fallback: pure mappings, never the
    // process environment.

    #[test]
    fn a_non_empty_userprofile_wins() {
        let home = home_directory_from(
            Some(std::ffi::OsStr::new(r"C:\Users\bob")),
            Some(std::ffi::OsStr::new("D:")),
            Some(std::ffi::OsStr::new(r"\Users\other")),
        );
        assert_eq!(home, Some(PathBuf::from(r"C:\Users\bob")));
    }

    #[test]
    fn an_empty_userprofile_falls_back_to_homedrive_and_homepath() {
        // PuriPuly checks USERPROFILE for non-emptiness before Path.home();
        // an empty value must not become a current-directory-relative path.
        let home = home_directory_from(
            Some(std::ffi::OsStr::new("")),
            Some(std::ffi::OsStr::new("C:")),
            Some(std::ffi::OsStr::new(r"\Users\bob")),
        );
        assert_eq!(home, Some(PathBuf::from(r"C:\Users\bob")));
        let home = home_directory_from(
            None,
            Some(std::ffi::OsStr::new("C:")),
            Some(std::ffi::OsStr::new(r"\Users\bob")),
        );
        assert_eq!(home, Some(PathBuf::from(r"C:\Users\bob")));
    }

    #[test]
    fn homedrive_defaults_to_empty_like_pythons_get() {
        // Python: os.environ.get("HOMEDRIVE", "") + HOMEPATH.
        let home = home_directory_from(None, None, Some(std::ffi::OsStr::new(r"\Users\bob")));
        assert_eq!(home, Some(PathBuf::from(r"\Users\bob")));
    }

    #[test]
    fn no_home_means_no_log_directory_never_a_relative_guess() {
        for (userprofile, homedrive, homepath) in [
            (None, None, None),
            (Some(""), None, None),
            (Some(""), Some("C:"), None),
            (None, Some("C:"), Some("")),
            (None, None, Some("")),
        ] {
            let home = home_directory_from(
                userprofile.map(std::ffi::OsStr::new),
                homedrive.map(std::ffi::OsStr::new),
                homepath.map(std::ffi::OsStr::new),
            );
            assert_eq!(home, None, "({userprofile:?}, {homedrive:?}, {homepath:?})");
            assert_eq!(
                vrchat_log_directory(home),
                None,
                "no home must not produce a current-directory-relative AppData path"
            );
        }
    }

    #[test]
    fn the_log_directory_is_appdata_locallow_under_the_home() {
        let directory = vrchat_log_directory(Some(PathBuf::from(r"C:\Users\bob")));
        assert_eq!(
            directory,
            Some(PathBuf::from(
                r"C:\Users\bob\AppData\LocalLow\VRChat\VRChat"
            ))
        );
    }

    // log_start_time parity with PuriPuly's test_vrchat_scene_tailer.py.

    #[test]
    fn log_start_time_parses_vrchat_names_in_local_time() {
        let parsed = log_start_time("output_log_2026-09-07_01-48-37.txt").unwrap();
        let zoned = jiff::Timestamp::from_second(parsed as i64)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::system());
        let datetime = zoned.datetime();
        assert_eq!(
            (
                datetime.year(),
                datetime.month(),
                datetime.day(),
                datetime.hour(),
                datetime.minute(),
                datetime.second()
            ),
            (2026, 9, 7, 1, 48, 37)
        );
    }

    #[test]
    fn log_start_time_rejects_foreign_names() {
        assert_eq!(log_start_time("output_log_notes.txt"), None);
        assert_eq!(log_start_time("player.log"), None);
        assert_eq!(log_start_time(""), None);
        assert_eq!(log_start_time("output_log_2026-13-99_99-99-99.txt"), None);
        assert_eq!(
            log_start_time("output_log_2026-09-07_01-48-37.txt.bak"),
            None
        );
        assert_eq!(log_start_time("output_log_2026/09/07_01-48-37.txt"), None);
        assert_eq!(log_start_time("output_log_1960-01-01_00-00-00.txt"), None);
    }

    // select_vrchat_log parity with PuriPuly's selection tests.

    #[test]
    fn select_accepts_a_fresh_match_for_the_current_lifecycle() {
        let now = 1_788_767_641.0;
        let create = now - 5.0;
        let current = candidate("output_log_now.txt", now - 5.0, now - 5.0, now);
        let candidates = [current.clone()];
        let selected = select_vrchat_log(&candidates, create, now);
        assert_eq!(selected.map(|item| item.path.clone()), Some(current.path));
    }

    #[test]
    fn select_rejects_a_previous_lifecycle_log_on_immediate_restart() {
        let now = 1_788_767_641.0;
        let create = now - 5.0;
        let previous = candidate("output_log_old.txt", now - 600.0, now - 600.0, now - 8.0);
        assert!(select_vrchat_log(&[previous], create, now).is_none());
    }

    #[test]
    fn select_rejects_a_prior_lifecycle_log_with_a_recent_exit_flush() {
        let create = 1_788_767_641.0;
        let now = create + 0.2;
        let flushed = candidate(
            "output_log_prior.txt",
            create - 300.0,
            create - 300.0,
            create + 0.1,
        );
        assert!(select_vrchat_log(&[flushed], create, now).is_none());
    }

    #[test]
    fn select_rejects_a_same_second_name_created_before_the_process_start() {
        let create = 1_788_767_641.4;
        let now = create + 0.2;
        let ambiguous = candidate("output_log_same.txt", 1_788_767_641.0, create - 0.5, now);
        assert!(select_vrchat_log(&[ambiguous], create, now).is_none());
        let current = candidate("output_log_same.txt", 1_788_767_641.0, create + 0.05, now);
        let candidates = [current.clone()];
        assert!(select_vrchat_log(&candidates, create, now).is_some());
    }

    #[test]
    fn select_accepts_a_name_second_before_the_process_start() {
        let create = 1_788_875_102.39;
        let now = create + 1694.0;
        let current = candidate("output_log_live.txt", 1_788_875_101.0, create, now - 2.0);
        let candidates = [current.clone()];
        let selected = select_vrchat_log(&candidates, create, now);
        assert_eq!(selected.map(|item| item.path.clone()), Some(current.path));
    }

    #[test]
    fn select_rejects_names_beyond_the_start_tolerance_or_from_the_future() {
        let create = 1_788_767_641.0;
        let now = create + 0.2;
        let stale = candidate("output_log_stale.txt", create - 30.0, create - 0.05, now);
        assert!(select_vrchat_log(&[stale], create, now).is_none());
        let previous = candidate(
            "output_log_previous.txt",
            create - 3.0,
            create - 600.0,
            now - 2.0,
        );
        assert!(select_vrchat_log(&[previous], create, now).is_none());
        let future = candidate("output_log_future.txt", now + 3600.0, now, now);
        assert!(select_vrchat_log(&[future], create, now - 0.2).is_none());
    }

    #[test]
    fn select_prefers_the_newest_live_log_and_accepts_rotation() {
        let now = 1_788_767_641.0;
        let create = now - 7200.0;
        let first = candidate("output_log_first.txt", create, create, now);
        let second = candidate("output_log_second.txt", now - 100.0, now - 100.0, now);
        let candidates = [first, second.clone()];
        let selected = select_vrchat_log(&candidates, create, now);
        assert_eq!(selected.map(|item| item.path.clone()), Some(second.path));

        let rotated = candidate("output_log_second.txt", now - 10.0, now - 10.0, now);
        let first = candidate("output_log_first.txt", create, create, now - 60.0);
        let candidates = [first, rotated.clone()];
        let selected = select_vrchat_log(&candidates, create, now);
        assert_eq!(selected.map(|item| item.path.clone()), Some(rotated.path));
    }

    #[test]
    fn select_accepts_a_quiet_origin_log_without_recent_writes() {
        let now = 1_788_767_641.0;
        let create = now - 3600.0;
        let quiet = candidate("output_log_quiet.txt", create, create, create + 10.0);
        let candidates = [quiet.clone()];
        let selected = select_vrchat_log(&candidates, create, now);
        assert_eq!(selected.map(|item| item.path.clone()), Some(quiet.path));
    }

    // Tailer parity with PuriPuly's tailer tests, plus the hex-vrc bounds.

    #[test]
    fn scan_candidates_skips_unparseable_names() {
        let root = TempDir::new("scan");
        write(
            &root.path().join("output_log_2026-09-07_01-48-37.txt"),
            "known\n",
        );
        write(&root.path().join("output_log_scratch.txt"), "scratch\n");
        let tailer = SceneLogTailer::new(root.path().to_path_buf());
        let found = tailer.scan_candidates();
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].path.file_name().unwrap(),
            "output_log_2026-09-07_01-48-37.txt"
        );
        assert_eq!(
            found[0].name_time,
            log_start_time("output_log_2026-09-07_01-48-37.txt").unwrap()
        );
    }

    #[test]
    fn replay_returns_complete_lines_and_holds_the_partial_tail() {
        let root = TempDir::new("replay");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "first\nsecond\npartial");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["first", "second"]);
        assert!(tailer.read_new_lines().unwrap().is_empty());

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all(b"-tail\nthird\n").unwrap();
        drop(file);

        assert_eq!(
            tailer.read_new_lines().unwrap(),
            vec!["partial-tail", "third"]
        );
    }

    #[test]
    fn incremental_reads_survive_split_multibyte_characters() {
        let root = TempDir::new("multibyte");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "alpha\n");
        let mut tailer =
            SceneLogTailer::with_limits(root.path().to_path_buf(), 3, 1024, 1024, 1024);
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["alpha"]);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all("héllo-wörld\n".as_bytes()).unwrap();
        drop(file);

        assert_eq!(tailer.read_new_lines().unwrap(), vec!["héllo-wörld"]);
    }

    #[test]
    fn truncation_raises_and_replay_recovers() {
        let root = TempDir::new("truncate");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "first\nsecond\n");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["first", "second"]);

        write(&path, "replacement\n");
        assert!(matches!(
            tailer.read_new_lines(),
            Err(SceneLogReadError::Truncated)
        ));
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["replacement"]);
    }

    #[test]
    fn a_same_path_replacement_with_equal_size_is_detected() {
        let root = TempDir::new("replace");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "aaaa\n");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["aaaa"]);
        assert!(tailer.read_new_lines().unwrap().is_empty());

        let replacement = root.path().join("output_log_2026-09-07_01-48-37.next");
        write(&replacement, "bbbb\n");
        bump_modified(&replacement);
        std::fs::rename(&replacement, &path).unwrap();

        assert!(matches!(
            tailer.read_new_lines(),
            Err(SceneLogReadError::Truncated)
        ));
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["bbbb"]);
    }

    #[test]
    fn a_same_size_in_place_rewrite_is_detected() {
        let root = TempDir::new("rewrite");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "aaaa\n");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["aaaa"]);

        write(&path, "bbbb\n");
        // Make the modification-time change deterministic even on filesystems
        // with coarse timestamp granularity.
        bump_modified(&path);

        assert!(matches!(
            tailer.read_new_lines(),
            Err(SceneLogReadError::Truncated)
        ));
    }

    #[test]
    fn a_missing_file_read_raises_an_io_error() {
        let root = TempDir::new("missing");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "first\n");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        tailer.begin_replay(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(matches!(
            tailer.read_new_lines(),
            Err(SceneLogReadError::Io(_))
        ));
    }

    #[test]
    fn an_overlong_line_is_dropped_and_following_lines_survive() {
        let root = TempDir::new("long-line");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "short\n");
        let mut tailer =
            SceneLogTailer::with_limits(root.path().to_path_buf(), 64, 1 << 20, 32, 1024);
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["short"]);

        // The overlong line arrives in two appends, so the drop spans reads.
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all(&[b'x'; 5000]).unwrap();
        drop(file);
        assert!(tailer.read_new_lines().unwrap().is_empty());

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all(&[b'x'; 5000]).unwrap();
        file.write_all(b"\nafter\n").unwrap();
        drop(file);
        assert_eq!(tailer.read_new_lines().unwrap(), vec!["after"]);
    }

    #[test]
    fn a_byte_capped_read_pages_through_the_file() {
        let root = TempDir::new("byte-cap");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "alpha\nbravo\ncharlie\ndelta\n");
        let mut tailer = SceneLogTailer::with_limits(root.path().to_path_buf(), 8, 16, 1024, 1024);
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["alpha", "bravo"]);
        assert!(tailer.offset() < 26);
        assert_eq!(tailer.read_new_lines().unwrap(), vec!["charlie", "delta"]);
        assert_eq!(tailer.offset(), 26);
    }

    #[test]
    fn a_line_capped_read_resumes_at_the_next_poll() {
        let root = TempDir::new("line-cap");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "a\nb\nc\nd\n");
        let mut tailer =
            SceneLogTailer::with_limits(root.path().to_path_buf(), 64, 1 << 20, 1024, 2);
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["a", "b"]);
        assert_eq!(tailer.read_new_lines().unwrap(), vec!["c", "d"]);
        assert!(tailer.read_new_lines().unwrap().is_empty());
    }

    #[test]
    fn empty_lines_are_skipped() {
        let root = TempDir::new("empty-lines");
        let path = root.path().join("output_log_2026-09-07_01-48-37.txt");
        write(&path, "a\n\n\r\nb\n");
        let mut tailer = SceneLogTailer::new(root.path().to_path_buf());
        assert_eq!(tailer.begin_replay(&path).unwrap(), vec!["a", "b"]);
    }

    // Service behavior with deterministic clocks, ported from PuriPuly's
    // test_vrchat_scene_service.py.

    const QUIESCENCE_S: f64 = 2.0;

    struct ServiceFixture {
        root: TempDir,
        tracker: SharedSceneTracker,
        service: SceneLogService<ScriptedSnapshots>,
    }

    fn service_fixture(
        label: &str,
        tables: Vec<Result<Vec<ProcessSnapshot>, SnapshotError>>,
        tune: impl FnOnce(&mut SceneLogConfig),
    ) -> ServiceFixture {
        let root = TempDir::new(label);
        let mut config = SceneLogConfig::new(root.path().to_path_buf());
        config.quiescence = Duration::from_secs_f64(QUIESCENCE_S);
        tune(&mut config);
        let tracker = SharedSceneTracker::new();
        let service =
            SceneLogService::new(config, ScriptedSnapshots::fallible(tables), tracker.clone());
        ServiceFixture {
            root,
            tracker,
            service,
        }
    }

    fn now_seconds() -> f64 {
        system_time_seconds(SystemTime::now())
    }

    #[test]
    fn no_process_means_unavailable() {
        let mut fixture = service_fixture("no-process", vec![Ok(vec![])], |_| {});
        fixture.service.poll_once(0.0, now_seconds());
        assert_eq!(fixture.tracker.snapshot(), SceneSnapshot::UNAVAILABLE);
    }

    #[test]
    fn an_initial_roster_settles_ready_only_after_the_quiet_interval() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "initial",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        write(
            &fixture.root.path().join(log_name(create)),
            &roster_block(
                &["Self", "Peer", "Third"],
                &["usr_a", "usr_b", "usr_c"],
                "Self",
            ),
        );

        fixture.service.poll_once(0.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Syncing);
        assert_eq!(snapshot.participant_count(), None);

        // The roster is complete but the log has not stayed quiet long
        // enough: still syncing, no count.
        fixture.service.poll_once(1.0, wall);
        assert_eq!(fixture.tracker.snapshot().status(), SceneStatus::Syncing);

        fixture.service.poll_once(2.5, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(3));
    }

    #[test]
    fn appended_joins_and_leaves_update_the_ready_count() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "append",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        let path = fixture.root.path().join(log_name(create));
        write(
            &path,
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all((scene_line("OnPlayerJoined Third (usr_c)") + "\n").as_bytes())
            .unwrap();
        file.write_all((scene_line("Initialized PlayerAPI \"Third\" is remote") + "\n").as_bytes())
            .unwrap();
        drop(file);
        fixture.service.poll_once(3.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(3));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        file.write_all((scene_line("OnPlayerLeft Peer (usr_b)") + "\n").as_bytes())
            .unwrap();
        drop(file);
        fixture.service.poll_once(3.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));
    }

    #[test]
    fn a_newer_log_file_rotates_the_roster() {
        let wall = now_seconds();
        let create = wall - 300.0;
        let mut fixture = service_fixture(
            "rotation",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        write(
            &fixture.root.path().join(log_name(create)),
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        // VRChat rotated its log: a newer file with a smaller roster.
        write(
            &fixture.root.path().join(log_name(wall - 5.0)),
            &roster_block(&["Self"], &["usr_a"], "Self"),
        );
        fixture.service.poll_once(3.0, wall);
        assert_eq!(fixture.tracker.snapshot().status(), SceneStatus::Syncing);
        fixture.service.poll_once(6.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn a_restarted_process_rebuilds_from_its_own_log() {
        let wall = now_seconds();
        let first_create = wall - 300.0;
        let second_create = wall - 5.0;
        let mut fixture = service_fixture(
            "restart",
            vec![
                Ok(vec![vrchat_snapshot(4242, first_create)]),
                Ok(vec![vrchat_snapshot(4242, first_create)]),
                Ok(vec![vrchat_snapshot(6100, second_create)]),
                Ok(vec![vrchat_snapshot(6100, second_create)]),
            ],
            |_| {},
        );
        write(
            &fixture.root.path().join(log_name(first_create)),
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        write(
            &fixture.root.path().join(log_name(second_create)),
            &roster_block(&["Self"], &["usr_a"], "Self"),
        );
        fixture.service.poll_once(3.0, wall);
        fixture.service.poll_once(6.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn truncation_rebuilds_the_same_file_without_a_stale_count() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "truncation",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        let path = fixture.root.path().join(log_name(create));
        write(
            &path,
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        // The file shrinks: the old count must never be served again.
        write(&path, &roster_block(&["Self"], &["usr_a"], "Self"));
        fixture.service.poll_once(3.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Syncing);
        assert_eq!(snapshot.participant_count(), None);

        fixture.service.poll_once(6.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn a_same_size_replacement_is_detected_and_rebuilt() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "replace",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        let path = fixture.root.path().join(log_name(create));
        let content_a = roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self");
        write(&path, &content_a);
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        // A same-size replacement with a smaller roster: the identity or
        // modification-time change must be detected even though the size
        // matches.
        let mut content_b = roster_block(&["Self"], &["usr_a"], "Self");
        let padding = content_a.len() - content_b.len();
        assert!(padding > 2);
        content_b.push_str(&"x".repeat(padding - 1));
        content_b.push('\n');
        assert_eq!(content_a.len(), content_b.len());
        let replacement = fixture.root.path().join("replacement.next");
        write(&replacement, &content_b);
        bump_modified(&replacement);
        std::fs::rename(&replacement, &path).unwrap();

        fixture.service.poll_once(3.0, wall);
        assert_eq!(fixture.tracker.snapshot().status(), SceneStatus::Syncing);
        fixture.service.poll_once(6.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn a_deleted_log_degrades_instead_of_serving_a_stale_ready() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "deleted",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        let path = fixture.root.path().join(log_name(create));
        write(
            &path,
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        std::fs::remove_file(&path).unwrap();
        fixture.service.poll_once(3.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Degraded);
        assert_eq!(snapshot.participant_count(), None);
    }

    #[test]
    fn a_process_exit_publishes_unavailable() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "exit",
            vec![
                Ok(vec![vrchat_snapshot(4242, create)]),
                Ok(vec![vrchat_snapshot(4242, create)]),
                Ok(vec![]),
            ],
            |_| {},
        );
        write(
            &fixture.root.path().join(log_name(create)),
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        fixture.service.poll_once(3.0, wall);
        assert_eq!(fixture.tracker.snapshot(), SceneSnapshot::UNAVAILABLE);
    }

    #[test]
    fn a_process_table_failure_publishes_unavailable_and_recovers_by_replay() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "table-failure",
            vec![
                Ok(vec![vrchat_snapshot(4242, create)]),
                Ok(vec![vrchat_snapshot(4242, create)]),
                Err(SnapshotError::new("helper exploded")),
                Ok(vec![vrchat_snapshot(4242, create)]),
                Ok(vec![vrchat_snapshot(4242, create)]),
            ],
            |_| {},
        );
        write(
            &fixture.root.path().join(log_name(create)),
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        fixture.service.poll_once(3.0, wall);
        assert_eq!(fixture.tracker.snapshot(), SceneSnapshot::UNAVAILABLE);

        // Recovery replays the log, so the rebuilt roster is exact.
        fixture.service.poll_once(3.5, wall);
        assert_eq!(fixture.tracker.snapshot().status(), SceneStatus::Syncing);
        fixture.service.poll_once(6.5, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(2));
    }

    #[test]
    fn an_unknown_leave_degrades_the_ready_roster() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "unknown-leave",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        let path = fixture.root.path().join(log_name(create));
        write(
            &path,
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        assert_eq!(fixture.tracker.snapshot().participant_count(), Some(2));

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all(
            (scene_line("OnPlayerLeft Ghost (usr_99999999-9999-4999-8999-999999999999)") + "\n")
                .as_bytes(),
        )
        .unwrap();
        drop(file);
        fixture.service.poll_once(3.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Degraded);
        assert_eq!(snapshot.participant_count(), None);
    }

    #[test]
    fn a_log_that_appears_after_the_process_is_picked_up() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "late-log",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |_| {},
        );
        fixture.service.poll_once(0.0, wall);
        assert_eq!(fixture.tracker.snapshot().status(), SceneStatus::Syncing);
        assert!(fixture.service.active_log_path().is_none());

        write(
            &fixture.root.path().join(log_name(create)),
            &roster_block(&["Self"], &["usr_a"], "Self"),
        );
        fixture.service.poll_once(1.0, wall);
        assert!(fixture.service.active_log_path().is_some());
        fixture.service.poll_once(4.0, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(1));
    }

    #[test]
    fn an_overlong_log_line_never_reaches_the_scene_parser() {
        let wall = now_seconds();
        let create = wall - 5.0;
        let mut fixture = service_fixture(
            "long-line",
            vec![Ok(vec![vrchat_snapshot(4242, create)])],
            |config| config.max_line_bytes = 128,
        );
        let path = fixture.root.path().join(log_name(create));
        // Roster lines stay under 128 bytes; the junk line does not.
        let mut content = roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self");
        content.push_str(&"x".repeat(10_000));
        content.push('\n');
        content.push_str(&scene_line("OnPlayerJoined Third (usr_c)"));
        content.push('\n');
        write(&path, &content);
        fixture.service.poll_once(0.0, wall);
        fixture.service.poll_once(2.5, wall);
        let snapshot = fixture.tracker.snapshot();
        assert_eq!(snapshot.status(), SceneStatus::Ready);
        assert_eq!(snapshot.participant_count(), Some(3));
    }

    // Instance identity and process selection.

    #[test]
    fn create_time_seconds_parses_filetime_ticks() {
        let create = 1_788_767_641.0;
        let instance = format!("4242:{}", filetime_ticks(create));
        let parsed = create_time_seconds(&instance).unwrap();
        assert!((parsed - create).abs() < 0.001);
        assert_eq!(create_time_seconds("4242"), None);
        assert_eq!(create_time_seconds("4242:not-a-number"), None);
        assert_eq!(create_time_seconds("4242:5"), None);
    }

    #[test]
    fn the_newest_vrchat_instance_wins() {
        let snapshots = vec![
            vrchat_snapshot(100, 1_788_767_000.0),
            vrchat_snapshot(200, 1_788_767_641.0),
            ProcessSnapshot::current_user(50, None, r"C:\Windows\explorer.exe", 1),
        ];
        let (instance_id, create_time) = find_vrchat_identity(&snapshots).unwrap();
        assert_eq!(
            instance_id,
            format!("200:{}", filetime_ticks(1_788_767_641.0))
        );
        assert!((create_time - 1_788_767_641.0).abs() < 0.001);

        let mut foreign = vrchat_snapshot(300, 1_788_767_700.0);
        foreign.is_current_user = false;
        let snapshots = vec![vrchat_snapshot(100, 1_788_767_000.0), foreign];
        let (instance_id, _) = find_vrchat_identity(&snapshots).unwrap();
        assert!(instance_id.starts_with("100:"));
        assert!(find_vrchat_identity(&[]).is_none());
    }

    // The owned worker.

    #[test]
    fn the_worker_settles_ready_and_shuts_down_bounded() {
        let root = TempDir::new("worker");
        let wall = now_seconds();
        let create = wall - 5.0;
        write(
            &root.path().join(log_name(create)),
            &roster_block(&["Self", "Peer"], &["usr_a", "usr_b"], "Self"),
        );
        let mut config = SceneLogConfig::new(root.path().to_path_buf());
        config.poll_interval = Duration::from_millis(20);
        config.quiescence = Duration::from_millis(20);
        let mut worker = SceneLogWorker::start(
            config,
            ScriptedSnapshots::new(vec![vec![vrchat_snapshot(4242, create)]]),
        )
        .unwrap();
        let tracker = worker.tracker();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let snapshot = tracker.snapshot();
            if snapshot.status() == SceneStatus::Ready {
                assert_eq!(snapshot.participant_count(), Some(2));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "the scene never became ready: {snapshot:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        let started = Instant::now();
        worker.shutdown();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "shutdown must be bounded"
        );
    }

    #[test]
    fn the_worker_starts_unavailable_and_idle_shutdown_is_prompt() {
        let root = TempDir::new("worker-idle");
        let mut config = SceneLogConfig::new(root.path().to_path_buf());
        config.poll_interval = Duration::from_millis(20);
        let mut worker =
            SceneLogWorker::start(config, ScriptedSnapshots::new(vec![vec![]])).unwrap();
        // PuriPuly's service publishes unavailable until a lifecycle begins.
        assert_eq!(worker.tracker().snapshot(), SceneSnapshot::UNAVAILABLE);
        let started = Instant::now();
        worker.shutdown();
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_worker_rejects_a_zero_poll_interval() {
        let root = TempDir::new("worker-invalid");
        let mut config = SceneLogConfig::new(root.path().to_path_buf());
        config.poll_interval = Duration::ZERO;
        assert!(SceneLogWorker::start(config, ScriptedSnapshots::new(vec![vec![]])).is_err());
    }
}
