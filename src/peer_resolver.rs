//! Safe resolution of the VRChat peer-audio capture target.
//!
//! Mirrors PuriPuly Heart's `process_capture_resolution` rules, reduced to
//! the single VRChat process target hex-vrc captures:
//!
//! - the executable is identified by its normalized path, never a bare PID:
//!   the basename must be `VRChat.exe`, compared case-insensitively across
//!   both separator styles;
//! - a process instance is identified by `pid:create_time`, so PID reuse
//!   after a restart never aliases a previous capture target;
//! - only current-user processes with a complete instance identity and a
//!   non-excluded executable path are eligible;
//! - a VRChat process with a VRChat ancestor folds into that ancestor, so
//!   launcher or watcher children never produce a second candidate;
//! - zero eligible roots report `NoProcess` (or `Ineligible` when a VRChat
//!   process was seen but rejected), several roots report `Ambiguous` —
//!   capture never guesses.
//!
//! The [`ProcessSnapshotPort`] carries raw process data only. Enumerating
//! real Windows processes (Toolhelp32 plus per-process path/user/time
//! queries, as in PuriPuly's `windows_process_table`) belongs to the native
//! helper integrated by the composition root; it is deliberately not
//! implemented here. [`ScriptedSnapshots`] keeps every test free of VRChat
//! and Win32.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;

/// Minimum Windows build for WASAPI process-tree loopback, matching the
/// native helper and its proctap reference. Older builds are rejected rather
/// than silently falling back to whole-device capture.
pub const MIN_PROCESS_LOOPBACK_WINDOWS_BUILD: u32 = 20_438;

/// Basename of the VRChat client executable, compared case-insensitively.
pub const VRCHAT_EXECUTABLE_BASENAME: &str = "vrchat.exe";

/// Builds the `pid:create_time` instance identity for one process.
///
/// `create_time_ticks` is the process creation time in the snapshot
/// provider's own unit (Windows FILETIME 100 ns ticks for the native
/// helper). The unit does not matter to the resolver as long as provider
/// and capture helper agree: the identity exists to distinguish two
/// processes that reused one PID across a restart.
pub fn instance_id(pid: u32, create_time_ticks: u64) -> String {
    format!("{pid}:{create_time_ticks}")
}

/// Raw per-process data from one system snapshot, mirroring PuriPuly's
/// `ProcessSnapshot`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessSnapshot {
    pub pid: u32,
    pub parent_pid: Option<u32>,
    pub is_current_user: bool,
    pub executable_path: Option<String>,
    /// `pid:create_time` identity; `None` when the provider could not read
    /// the executable path or the creation time for this process.
    pub instance_id: Option<String>,
}

impl ProcessSnapshot {
    /// Builds a complete current-user snapshot. Fixtures state the common
    /// case compactly; negative cases mutate the fields afterwards.
    pub fn current_user(
        pid: u32,
        parent_pid: Option<u32>,
        executable_path: &str,
        create_time_ticks: u64,
    ) -> Self {
        Self {
            pid,
            parent_pid,
            is_current_user: true,
            executable_path: Some(executable_path.to_owned()),
            instance_id: Some(instance_id(pid, create_time_ticks)),
        }
    }
}

/// Normalizes an executable path for identity comparison: trimmed, Windows
/// separators, case-folded. Windows paths are case-insensitive.
pub fn normalize_executable_path(path: &str) -> String {
    path.trim().replace('/', "\\").to_lowercase()
}

/// Final path component across both separator styles, like
/// `ntpath.basename`. A trailing separator or an empty path has no basename.
pub fn executable_basename(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let basename = trimmed.rsplit(['\\', '/']).next()?;
    if basename.is_empty() {
        None
    } else {
        Some(basename)
    }
}

/// True when the path's basename is `VRChat.exe`, case-insensitively.
pub fn is_vrchat_executable(path: &str) -> bool {
    executable_basename(path)
        .is_some_and(|name| name.eq_ignore_ascii_case(VRCHAT_EXECUTABLE_BASENAME))
}

/// PuriPuly's exclusion list, kept verbatim for target parity: installers,
/// updaters, launchers, and Steam helpers are never capture targets. Exact
/// `VRChat.exe` matching makes this unreachable for the current
/// single-target resolver; it stays so a future target cannot accidentally
/// inherit an installer or updater process.
fn is_excluded_executable(executable_path: Option<&str>) -> bool {
    let Some(path) = executable_path else {
        return true;
    };
    let Some(basename) = executable_basename(path) else {
        return true;
    };
    let basename = basename.to_lowercase();
    if basename.is_empty() {
        return true;
    }
    if basename.starts_with("discord")
        && (basename.contains("development") || basename.contains("internal"))
    {
        return true;
    }
    if matches!(
        basename.as_str(),
        "install.exe" | "launch.exe" | "steam.exe" | "steamservice.exe" | "steamwebhelper.exe"
    ) {
        return true;
    }
    if basename.ends_with("launcher.exe") {
        return true;
    }
    ["updater", "update", "installer", "setup", "uninstall"]
        .iter()
        .any(|token| basename.contains(token))
}

/// Why process loopback cannot run on this machine.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UnsupportedPlatform {
    NotWindows,
    UnknownWindowsBuild,
    WindowsBuildTooOld { build: u32 },
}

/// Whether process-specific loopback capture is supported here.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformSupport {
    Supported,
    Unsupported(UnsupportedPlatform),
}

impl PlatformSupport {
    pub fn is_supported(self) -> bool {
        matches!(self, Self::Supported)
    }
}

/// Pure platform check; the composition root evaluates it from real OS data
/// when wiring the native adapter.
pub fn evaluate_platform(os_name: &str, windows_build: Option<u32>) -> PlatformSupport {
    if !os_name.eq_ignore_ascii_case("windows") {
        return PlatformSupport::Unsupported(UnsupportedPlatform::NotWindows);
    }
    match windows_build {
        None => PlatformSupport::Unsupported(UnsupportedPlatform::UnknownWindowsBuild),
        Some(build) if build < MIN_PROCESS_LOOPBACK_WINDOWS_BUILD => {
            PlatformSupport::Unsupported(UnsupportedPlatform::WindowsBuildTooOld { build })
        }
        Some(_) => PlatformSupport::Supported,
    }
}

/// Why no capturable VRChat process could be resolved.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PeerUnavailable {
    UnsupportedPlatform,
    NoProcess,
    Ambiguous,
    Ineligible,
    /// The process table itself could not be read (helper spawn, timeout, or
    /// protocol failure). Never report this as `NoProcess`: the system state
    /// is unknown, not empty.
    SnapshotFailed,
}

impl fmt::Display for PeerUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::UnsupportedPlatform => {
                "process loopback capture needs Windows build 20438 or later"
            }
            Self::NoProcess => "VRChat is not running",
            Self::Ambiguous => "several VRChat processes are running; close all but one",
            Self::Ineligible => {
                "the VRChat process cannot be captured (owned by another user or missing a process identity)"
            }
            Self::SnapshotFailed => "the process table could not be read",
        };
        formatter.write_str(message)
    }
}

impl std::error::Error for PeerUnavailable {}

/// Why a process snapshot could not be obtained at all. Per-process query
/// failures inside a successful snapshot degrade to incomplete rows instead;
/// this error means the table itself is unavailable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotError {
    message: String,
}

impl SnapshotError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn detail(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "process snapshot failed: {}", self.message)
    }
}

impl std::error::Error for SnapshotError {}

/// A resolved identity failed validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvalidIdentity {
    NonPositivePid,
    EmptyInstanceId,
}

/// The resolved VRChat process identity for one capture run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedPeerIdentity {
    pub pid: u32,
    /// `pid:create_time`; distinguishes a restarted process reusing the PID.
    pub instance_id: String,
    /// Normalized executable path, stable across snapshots for reporting.
    pub executable_identity: String,
}

impl ResolvedPeerIdentity {
    pub fn new(
        pid: u32,
        instance_id: impl Into<String>,
        executable_identity: impl Into<String>,
    ) -> Result<Self, InvalidIdentity> {
        if pid == 0 {
            return Err(InvalidIdentity::NonPositivePid);
        }
        let instance_id = instance_id.into();
        if instance_id.is_empty() {
            return Err(InvalidIdentity::EmptyInstanceId);
        }
        Ok(Self {
            pid,
            instance_id,
            executable_identity: executable_identity.into(),
        })
    }
}

/// Outcome of one resolution pass: exactly one side is set.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerResolution {
    identity: Option<ResolvedPeerIdentity>,
    unavailable_reason: Option<PeerUnavailable>,
}

impl PeerResolution {
    fn resolved(identity: ResolvedPeerIdentity) -> Self {
        Self {
            identity: Some(identity),
            unavailable_reason: None,
        }
    }

    fn unavailable(reason: PeerUnavailable) -> Self {
        Self {
            identity: None,
            unavailable_reason: Some(reason),
        }
    }

    pub fn available(&self) -> bool {
        self.identity.is_some()
    }

    pub fn identity(&self) -> Option<&ResolvedPeerIdentity> {
        self.identity.as_ref()
    }

    pub fn unavailable_reason(&self) -> Option<PeerUnavailable> {
        self.unavailable_reason
    }

    /// Converts the resolution into the identity or the reason it failed.
    pub fn into_result(self) -> Result<ResolvedPeerIdentity, PeerUnavailable> {
        match (self.identity, self.unavailable_reason) {
            (Some(identity), _) => Ok(identity),
            (None, Some(reason)) => Err(reason),
            (None, None) => Err(PeerUnavailable::NoProcess),
        }
    }
}

/// Raw process table provider. The native adapter enumerates Windows
/// processes through the capture helper; tests script tables through
/// [`ScriptedSnapshots`]. A failed snapshot is an [`SnapshotError`], never
/// an empty table: resolution reports
/// [`PeerUnavailable::SnapshotFailed`] rather than `NoProcess`.
pub trait ProcessSnapshotPort {
    fn snapshots(&mut self) -> Result<Vec<ProcessSnapshot>, SnapshotError>;
}

/// Resolves the one capturable VRChat process from raw snapshots.
pub struct PeerResolver<P> {
    snapshots: P,
    platform: PlatformSupport,
}

impl<P: ProcessSnapshotPort> PeerResolver<P> {
    pub fn new(snapshots: P, platform: PlatformSupport) -> Self {
        Self {
            snapshots,
            platform,
        }
    }

    pub fn platform(&self) -> PlatformSupport {
        self.platform
    }

    /// Resolution for an explicit capture start.
    pub fn resolve_for_start(&mut self) -> PeerResolution {
        self.resolve()
    }

    /// Resolution for a retry after a failed start or an ended run. The
    /// rules are identical to `resolve_for_start`; the distinct name keeps
    /// the call site's intent visible, as in PuriPuly.
    pub fn resolve_for_retry(&mut self) -> PeerResolution {
        self.resolve()
    }

    fn resolve(&mut self) -> PeerResolution {
        if !self.platform.is_supported() {
            return PeerResolution::unavailable(PeerUnavailable::UnsupportedPlatform);
        }
        let snapshots = match self.snapshots.snapshots() {
            Ok(snapshots) => snapshots,
            Err(_) => return PeerResolution::unavailable(PeerUnavailable::SnapshotFailed),
        };
        let inventory = inventory(&snapshots);
        match inventory.eligible_roots.len() {
            0 if inventory.vrchat_ineligible => {
                PeerResolution::unavailable(PeerUnavailable::Ineligible)
            }
            0 => PeerResolution::unavailable(PeerUnavailable::NoProcess),
            1 => {
                let root = &inventory.eligible_roots[0];
                let identity = ResolvedPeerIdentity {
                    pid: root.pid,
                    instance_id: root.instance_id.clone().unwrap_or_default(),
                    executable_identity: normalize_executable_path(
                        root.executable_path.as_deref().unwrap_or_default(),
                    ),
                };
                PeerResolution::resolved(identity)
            }
            _ => PeerResolution::unavailable(PeerUnavailable::Ambiguous),
        }
    }
}

/// Scripted snapshot source for tests and pipeline checks: each call
/// consumes the next scripted table and repeats the last one once the
/// script runs out, so a stable system needs a single entry. Needs no
/// VRChat or Win32. A scripted `Err` simulates a broken snapshot provider
/// (helper spawn/timeout/protocol failure).
pub struct ScriptedSnapshots {
    script: VecDeque<Result<Vec<ProcessSnapshot>, SnapshotError>>,
    last: Result<Vec<ProcessSnapshot>, SnapshotError>,
}

impl Default for ScriptedSnapshots {
    fn default() -> Self {
        Self::fallible(Vec::new())
    }
}

impl ScriptedSnapshots {
    /// An infallible script: every entry is a successful table.
    pub fn new(script: Vec<Vec<ProcessSnapshot>>) -> Self {
        Self::fallible(script.into_iter().map(Ok).collect())
    }

    /// A script that may contain snapshot failures.
    pub fn fallible(script: Vec<Result<Vec<ProcessSnapshot>, SnapshotError>>) -> Self {
        Self {
            script: script.into(),
            last: Ok(Vec::new()),
        }
    }
}

impl ProcessSnapshotPort for ScriptedSnapshots {
    fn snapshots(&mut self) -> Result<Vec<ProcessSnapshot>, SnapshotError> {
        if let Some(next) = self.script.pop_front() {
            self.last = next;
        }
        self.last.clone()
    }
}

struct Inventory {
    eligible_roots: Vec<ProcessSnapshot>,
    vrchat_ineligible: bool,
}

/// Groups one snapshot table into eligible VRChat roots plus whether any
/// VRChat process was seen but rejected. Mirrors PuriPuly's `_inventory`.
fn inventory(snapshots: &[ProcessSnapshot]) -> Inventory {
    let all: Vec<&ProcessSnapshot> = snapshots.iter().filter(|s| s.pid > 0).collect();
    let mut by_pid: HashMap<u32, &ProcessSnapshot> = HashMap::with_capacity(all.len());
    for snapshot in &all {
        // A duplicate PID keeps the later record, like PuriPuly's dict.
        by_pid.insert(snapshot.pid, snapshot);
    }
    let mut eligible_roots = Vec::new();
    let mut vrchat_ineligible = false;
    for snapshot in &all {
        let Some(path) = snapshot.executable_path.as_deref() else {
            continue;
        };
        if !is_vrchat_executable(path) {
            continue;
        }
        let has_identity = snapshot
            .instance_id
            .as_deref()
            .is_some_and(|id| !id.is_empty());
        if !snapshot.is_current_user || !has_identity || is_excluded_executable(Some(path)) {
            vrchat_ineligible = true;
            continue;
        }
        if has_vrchat_ancestor(snapshot, &by_pid) {
            continue;
        }
        eligible_roots.push((*snapshot).clone());
    }
    Inventory {
        eligible_roots,
        vrchat_ineligible,
    }
}

/// True when walking the parent chain from `snapshot` meets another process
/// whose executable is VRChat. Cycle-safe; a parent missing from the table
/// ends the walk. Mirrors PuriPuly's `_same_identity_ancestor`.
fn has_vrchat_ancestor(
    snapshot: &ProcessSnapshot,
    by_pid: &HashMap<u32, &ProcessSnapshot>,
) -> bool {
    let mut visited: HashSet<u32> = HashSet::from([snapshot.pid]);
    let mut parent_pid = snapshot.parent_pid;
    while let Some(pid) = parent_pid {
        if !visited.insert(pid) {
            break;
        }
        let Some(parent) = by_pid.get(&pid) else {
            return false;
        };
        if parent
            .executable_path
            .as_deref()
            .is_some_and(is_vrchat_executable)
        {
            return true;
        }
        parent_pid = parent.parent_pid;
    }
    false
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn vrchat(pid: u32, parent_pid: Option<u32>, ticks: u64) -> ProcessSnapshot {
        ProcessSnapshot::current_user(pid, parent_pid, r"C:\Games\VRChat\VRChat.exe", ticks)
    }

    fn resolver(tables: Vec<Vec<ProcessSnapshot>>) -> PeerResolver<ScriptedSnapshots> {
        PeerResolver::new(ScriptedSnapshots::new(tables), PlatformSupport::Supported)
    }

    #[test]
    fn platform_support_short_circuits_resolution() {
        let mut resolver = PeerResolver::new(
            ScriptedSnapshots::new(vec![vec![vrchat(100, None, 5)]]),
            PlatformSupport::Unsupported(UnsupportedPlatform::WindowsBuildTooOld { build: 18_000 }),
        );
        let resolution = resolver.resolve_for_start();
        assert!(!resolution.available());
        assert_eq!(
            resolution.unavailable_reason(),
            Some(PeerUnavailable::UnsupportedPlatform)
        );
    }

    #[test]
    fn platform_evaluation_requires_the_process_loopback_build() {
        assert_eq!(
            evaluate_platform("Linux", None),
            PlatformSupport::Unsupported(UnsupportedPlatform::NotWindows)
        );
        assert_eq!(
            evaluate_platform("Windows", None),
            PlatformSupport::Unsupported(UnsupportedPlatform::UnknownWindowsBuild)
        );
        assert_eq!(
            evaluate_platform("Windows", Some(20_437)),
            PlatformSupport::Unsupported(UnsupportedPlatform::WindowsBuildTooOld { build: 20_437 })
        );
        assert_eq!(
            evaluate_platform("windows", Some(MIN_PROCESS_LOOPBACK_WINDOWS_BUILD)),
            PlatformSupport::Supported
        );
    }

    #[test]
    fn basename_and_normalization_cover_both_separator_styles() {
        assert_eq!(executable_basename(r"C:\x\VRChat.exe"), Some("VRChat.exe"));
        assert_eq!(executable_basename("C:/x/VRChat.exe"), Some("VRChat.exe"));
        assert_eq!(executable_basename("VRChat.exe"), Some("VRChat.exe"));
        assert_eq!(executable_basename(r"C:\x\"), None);
        assert_eq!(executable_basename("   "), None);
        assert!(is_vrchat_executable(r"C:\Games\VRChat\vrchat.EXE"));
        assert!(is_vrchat_executable("D:/vrchat/vrchat.exe"));
        assert!(!is_vrchat_executable(r"C:\x\VRChatLauncher.exe"));
        assert!(!is_vrchat_executable(r"C:\x\notepad.exe"));
        assert_eq!(
            normalize_executable_path("  C:/Games/VRChat/VRChat.exe  "),
            r"c:\games\vrchat\vrchat.exe"
        );
    }

    #[test]
    fn exclusions_match_puripuly() {
        assert!(is_excluded_executable(None));
        assert!(is_excluded_executable(Some("")));
        assert!(is_excluded_executable(Some(r"C:\x\Steam.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\steamservice.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\VRChatLauncher.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\gameupdater.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\setup.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\uninstall.exe")));
        assert!(is_excluded_executable(Some(r"C:\x\DiscordDevelopment.exe")));
        assert!(!is_excluded_executable(Some(r"C:\x\VRChat.exe")));
        assert!(!is_excluded_executable(Some(r"C:\x\Discord.exe")));
    }

    #[test]
    fn one_eligible_vrchat_process_resolves() {
        let mut resolver = resolver(vec![vec![
            ProcessSnapshot::current_user(50, None, r"C:\Windows\explorer.exe", 1),
            vrchat(100, Some(50), 5),
        ]]);
        let resolution = resolver.resolve_for_start();
        assert!(resolution.available());
        assert_eq!(resolution.unavailable_reason(), None);
        let identity = resolution.identity().unwrap();
        assert_eq!(identity.pid, 100);
        assert_eq!(identity.instance_id, "100:5");
        assert_eq!(identity.executable_identity, r"c:\games\vrchat\vrchat.exe");
    }

    #[test]
    fn no_vrchat_process_is_no_process() {
        let mut resolver = resolver(vec![vec![ProcessSnapshot::current_user(
            50,
            None,
            r"C:\Windows\explorer.exe",
            1,
        )]]);
        assert_eq!(
            resolver.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::NoProcess)
        );
    }

    #[test]
    fn a_foreign_user_vrchat_process_is_ineligible() {
        let mut foreign = vrchat(100, None, 5);
        foreign.is_current_user = false;
        let mut resolver = resolver(vec![vec![foreign]]);
        assert_eq!(
            resolver.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::Ineligible)
        );
    }

    #[test]
    fn a_missing_instance_identity_is_ineligible() {
        let mut incomplete = vrchat(100, None, 5);
        incomplete.instance_id = None;
        let mut empty = vrchat(101, None, 6);
        empty.instance_id = Some(String::new());
        let mut resolver = resolver(vec![vec![incomplete, empty]]);
        assert_eq!(
            resolver.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::Ineligible)
        );
    }

    #[test]
    fn two_independent_vrchat_roots_are_ambiguous() {
        let mut resolver = resolver(vec![vec![vrchat(100, None, 5), vrchat(200, None, 9)]]);
        assert_eq!(
            resolver.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::Ambiguous)
        );
    }

    #[test]
    fn an_ineligible_sibling_does_not_make_the_eligible_root_ambiguous() {
        let mut foreign = vrchat(200, None, 9);
        foreign.is_current_user = false;
        let mut resolver = resolver(vec![vec![vrchat(100, None, 5), foreign]]);
        let resolution = resolver.resolve_for_start();
        assert!(resolution.available());
        assert_eq!(resolution.identity().unwrap().pid, 100);
    }

    #[test]
    fn a_vrchat_child_folds_into_its_vrchat_ancestor() {
        // Direct child.
        let mut direct = resolver(vec![vec![vrchat(100, None, 5), vrchat(300, Some(100), 7)]]);
        let resolution = direct.resolve_for_start();
        assert_eq!(resolution.identity().unwrap().pid, 100);
        // Grandchild through a non-VRChat helper in between.
        let helper = ProcessSnapshot::current_user(200, Some(100), r"C:\x\helper.exe", 6);
        let mut nested = resolver(vec![vec![
            vrchat(100, None, 5),
            helper,
            vrchat(300, Some(200), 7),
        ]]);
        let resolution = nested.resolve_for_start();
        assert_eq!(resolution.identity().unwrap().pid, 100);
    }

    #[test]
    fn ancestor_walk_survives_cycles_and_self_parenting() {
        // A parent cycle where both are VRChat folds both into each other:
        // nothing is a root, and the walk terminates instead of hanging.
        let mut cyclic = resolver(vec![vec![vrchat(10, Some(11), 1), vrchat(11, Some(10), 2)]]);
        assert_eq!(
            cyclic.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::NoProcess)
        );
        // A self-parented process terminates immediately and stays a root.
        let mut selfish = resolver(vec![vec![vrchat(12, Some(12), 3)]]);
        assert_eq!(selfish.resolve_for_start().identity().unwrap().pid, 12);
    }

    #[test]
    fn pid_zero_records_are_ignored() {
        let mut resolver = resolver(vec![vec![vrchat(0, None, 5)]]);
        assert_eq!(
            resolver.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::NoProcess)
        );
    }

    #[test]
    fn resolved_identity_validates_like_puripuly() {
        assert_eq!(
            ResolvedPeerIdentity::new(0, "0:5", r"c:\vrchat.exe"),
            Err(InvalidIdentity::NonPositivePid)
        );
        assert_eq!(
            ResolvedPeerIdentity::new(5, "", r"c:\vrchat.exe"),
            Err(InvalidIdentity::EmptyInstanceId)
        );
        assert!(ResolvedPeerIdentity::new(5, "5:1", r"c:\vrchat.exe").is_ok());
        assert_eq!(instance_id(4242, 133_000), "4242:133000");
    }

    #[test]
    fn scripted_snapshots_consume_then_repeat_the_last_table() {
        let mut snapshots = ScriptedSnapshots::new(vec![vec![vrchat(100, None, 5)]]);
        assert_eq!(snapshots.snapshots().unwrap().len(), 1);
        assert_eq!(snapshots.snapshots().unwrap().len(), 1);
        let mut empty = ScriptedSnapshots::default();
        assert!(empty.snapshots().unwrap().is_empty());
    }

    #[test]
    fn a_failed_snapshot_is_snapshot_failed_never_no_process() {
        let mut resolver = PeerResolver::new(
            ScriptedSnapshots::fallible(vec![Err(SnapshotError::new("helper exploded"))]),
            PlatformSupport::Supported,
        );
        let resolution = resolver.resolve_for_start();
        assert!(!resolution.available());
        assert_eq!(
            resolution.unavailable_reason(),
            Some(PeerUnavailable::SnapshotFailed)
        );
        // The failure repeats once the script runs out, like a stable table.
        assert_eq!(
            resolver.resolve_for_retry().unavailable_reason(),
            Some(PeerUnavailable::SnapshotFailed)
        );
        // A later healthy table resolves normally again.
        let mut recovering = PeerResolver::new(
            ScriptedSnapshots::fallible(vec![
                Err(SnapshotError::new("transient")),
                Ok(vec![vrchat(100, None, 5)]),
            ]),
            PlatformSupport::Supported,
        );
        assert_eq!(
            recovering.resolve_for_start().unavailable_reason(),
            Some(PeerUnavailable::SnapshotFailed)
        );
        assert_eq!(recovering.resolve_for_retry().identity().unwrap().pid, 100);
    }

    #[test]
    fn retry_resolution_follows_the_same_rules_as_start() {
        let mut resolver = resolver(vec![vec![vrchat(100, None, 5)], vec![vrchat(200, None, 9)]]);
        assert_eq!(resolver.resolve_for_start().identity().unwrap().pid, 100);
        // After a restart the retried resolution sees the new instance.
        let retried = resolver.resolve_for_retry();
        let identity = retried.identity().unwrap();
        assert_eq!(identity.pid, 200);
        assert_eq!(identity.instance_id, "200:9");
    }
}
