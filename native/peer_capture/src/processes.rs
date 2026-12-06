//! Process table snapshots and process identity.
//!
//! Mirrors PuriPuly Heart's process identity model: a process instance is
//! `pid` + `create_time` (the OS reuses PIDs), the executable path is queried
//! through `NtQuerySystemInformation` so protected processes still resolve,
//! native `\Device\...` paths are translated through the DOS device map, and
//! `is_current_user` compares token user SIDs rather than user names.
//!
//! `create_time` is the raw Windows FILETIME creation time — a u64 count of
//! 100 ns ticks since 1601-01-01 — never a floating-point Unix time. Current
//! values are around 1.3e17, far above 2^53, so an f64 representation would
//! lose exactness; raw ticks round-trip exactly through decimal JSON and match
//! the `instance_id = pid:create_time` contract used by the main crate.
//!
//! The mapping helpers are pure and unit-tested; only [`snapshot_processes`]
//! touches Win32.

use crate::messages::ProcessEntry;

/// One raw row of the process table before JSON mapping.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessRecord {
    pub pid: u32,
    pub parent_pid: u32,
    pub image_name: String,
    pub executable_path: Option<String>,
    pub is_current_user: bool,
    /// Raw FILETIME 100 ns ticks since 1601-01-01, or None when unqueryable.
    pub create_time: Option<u64>,
}

impl From<&ProcessRecord> for ProcessEntry {
    fn from(record: &ProcessRecord) -> Self {
        Self {
            pid: record.pid,
            parent: record.parent_pid,
            image_name: record.image_name.clone(),
            path: record.executable_path.clone(),
            create_time: record.create_time,
            is_current_user: record.is_current_user,
        }
    }
}

/// Translate a native NT path (`\Device\HarddiskVolume4\...`) to a DOS path
/// (`C:\...`) using `(device_prefix, drive)` pairs whose prefixes are
/// ASCII-lowercased and end with a backslash. The first matching prefix wins;
/// unmatched paths are returned unchanged. Matching is ASCII-case-insensitive,
/// which is sufficient for `\Device\...` prefixes and keeps slicing on
/// character boundaries.
pub fn translate_device_path(native_path: &str, prefixes: &[(String, String)]) -> String {
    for (device, drive) in prefixes {
        let device = device.as_bytes();
        if native_path.len() >= device.len()
            && native_path.as_bytes()[..device.len()].eq_ignore_ascii_case(device)
        {
            return format!("{drive}{}", &native_path[device.len() - 1..]);
        }
    }
    native_path.to_string()
}

/// Why an identity check failed.
#[derive(Clone, Debug, PartialEq)]
pub enum IdentityMismatch {
    /// The live process has no queryable creation time.
    UnknownCreateTime,
    /// The live process was created at a different time: the PID was reused.
    DifferentProcess { expected: u64, actual: u64 },
}

impl std::fmt::Display for IdentityMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownCreateTime => {
                write!(f, "the target process creation time could not be queried")
            }
            Self::DifferentProcess { expected, actual } => write!(
                f,
                "PID was reused: expected creation time {expected}, live process has {actual}"
            ),
        }
    }
}

impl std::error::Error for IdentityMismatch {}

/// Verify that a live process is the instance the parent resolved earlier.
///
/// `expected` is the mandatory `--create-time` argument (raw FILETIME ticks,
/// as previously reported by `list-processes`). Comparison is exact integer
/// equality, so a reused PID always mismatches.
pub fn verify_create_time(expected: u64, actual: Option<u64>) -> Result<(), IdentityMismatch> {
    match actual {
        None => Err(IdentityMismatch::UnknownCreateTime),
        Some(actual) if actual == expected => Ok(()),
        Some(actual) => Err(IdentityMismatch::DifferentProcess { expected, actual }),
    }
}

#[cfg(windows)]
pub use windows_impl::snapshot_processes;

#[cfg(windows)]
mod windows_impl {
    use std::ffi::c_void;
    use std::iter::once;
    use std::slice;

    use windows::Win32::Foundation::{CloseHandle, ERROR_NO_MORE_FILES, FILETIME, HANDLE};
    use windows::Win32::Security::{
        GetLengthSid, GetTokenInformation, SID_AND_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::Storage::FileSystem::QueryDosDeviceW;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Threading::{
        GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows::core::PCWSTR;

    use super::{ProcessRecord, translate_device_path};

    const SYSTEM_PROCESS_ID_INFORMATION: u32 = 0x58;
    const MAX_PATH_CHARS: usize = 32_767;

    /// Failure to snapshot the process table at all (per-process failures are
    /// folded into null fields instead).
    #[derive(Clone, Debug, PartialEq)]
    pub struct ProcessSnapshotError(pub String);

    impl std::fmt::Display for ProcessSnapshotError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "process snapshot failed: {}", self.0)
        }
    }

    impl std::error::Error for ProcessSnapshotError {}

    #[repr(C)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: *mut u16,
    }

    #[repr(C)]
    struct SystemProcessIdInformation {
        process_id: *mut c_void,
        image_name: UnicodeString,
    }

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }

    /// Snapshot every process with identity fields. Per-process query failures
    /// (access denied, races with process exit) degrade to null/false fields,
    /// never to a failed snapshot.
    pub fn snapshot_processes() -> Result<Vec<ProcessRecord>, ProcessSnapshotError> {
        let current_user_sid = token_user_sid(unsafe { GetCurrentProcess() });
        let prefixes = dos_device_prefixes();
        let mut path_buffer = vec![0u16; MAX_PATH_CHARS + 1];

        let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
            .map_err(|error| ProcessSnapshotError(format!("CreateToolhelp32Snapshot: {error}")))?;
        let snapshot = OwnedHandle(snapshot);

        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut records = Vec::new();
        unsafe { Process32FirstW(snapshot.0, &mut entry) }
            .map_err(|error| ProcessSnapshotError(format!("Process32FirstW: {error}")))?;
        loop {
            records.push(record_for(
                &entry,
                current_user_sid.as_deref(),
                &prefixes,
                &mut path_buffer,
            ));
            match unsafe { Process32NextW(snapshot.0, &mut entry) } {
                Ok(()) => {}
                Err(error) if is_no_more_files(error.code()) => break,
                Err(error) => {
                    return Err(ProcessSnapshotError(format!("Process32NextW: {error}")));
                }
            }
        }
        Ok(records)
    }

    /// Only ERROR_NO_MORE_FILES marks the normal end of the snapshot; every
    /// other failure is a real error, never a silent truncation.
    pub(super) fn is_no_more_files(code: windows::core::HRESULT) -> bool {
        code == windows::core::HRESULT::from_win32(ERROR_NO_MORE_FILES.0)
    }

    fn record_for(
        entry: &PROCESSENTRY32W,
        current_user_sid: Option<&[u8]>,
        prefixes: &[(String, String)],
        path_buffer: &mut [u16],
    ) -> ProcessRecord {
        let pid = entry.th32ProcessID;
        let mut record = ProcessRecord {
            pid,
            parent_pid: entry.th32ParentProcessID,
            image_name: wide_to_string(&entry.szExeFile),
            executable_path: executable_path(pid, path_buffer, prefixes),
            is_current_user: false,
            create_time: None,
        };
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) };
        if let Ok(handle) = handle {
            let handle = OwnedHandle(handle);
            if let (Some(current), Some(sid)) = (current_user_sid, token_user_sid(handle.0)) {
                record.is_current_user = sid == current;
            }
            record.create_time = create_time(handle.0);
        }
        record
    }

    fn wide_to_string(wide: &[u16]) -> String {
        let end = wide
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(wide.len());
        String::from_utf16_lossy(&wide[..end])
    }

    /// Query the executable path without opening the process, then translate
    /// the native device prefix to a drive letter.
    fn executable_path(
        pid: u32,
        buffer: &mut [u16],
        prefixes: &[(String, String)],
    ) -> Option<String> {
        let mut info = SystemProcessIdInformation {
            process_id: pid as usize as *mut c_void,
            image_name: UnicodeString {
                length: 0,
                maximum_length: (MAX_PATH_CHARS * size_of::<u16>()) as u16,
                buffer: buffer.as_mut_ptr(),
            },
        };
        let status = unsafe {
            NtQuerySystemInformation(
                SYSTEM_PROCESS_ID_INFORMATION,
                &mut info as *mut SystemProcessIdInformation as *mut c_void,
                size_of::<SystemProcessIdInformation>() as u32,
                std::ptr::null_mut(),
            )
        };
        if status != 0 {
            return None;
        }
        let length = usize::from(info.image_name.length) / size_of::<u16>();
        if info.image_name.buffer.is_null() || length == 0 {
            // Some processes (System Idle, System) have no queryable name.
            return None;
        }
        let native = String::from_utf16_lossy(unsafe {
            slice::from_raw_parts(info.image_name.buffer, length)
        });
        Some(translate_device_path(&native, prefixes))
    }

    /// Map of `("\device\harddiskvolumeN\", "C:")` pairs for present drives.
    fn dos_device_prefixes() -> Vec<(String, String)> {
        let mut prefixes = Vec::new();
        let mut buffer = [0u16; 1024];
        for letter in b'A'..=b'Z' {
            let drive = format!("{}:", char::from(letter));
            let wide: Vec<u16> = drive.encode_utf16().chain(once(0)).collect();
            let length = unsafe { QueryDosDeviceW(PCWSTR(wide.as_ptr()), Some(&mut buffer)) };
            if length == 0 {
                continue;
            }
            // The buffer may hold several null-terminated strings; the first
            // is the device name.
            let end = buffer
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(buffer.len());
            let device = String::from_utf16_lossy(&buffer[..end]).to_ascii_lowercase();
            prefixes.push((format!("{device}\\"), drive));
        }
        prefixes
    }

    /// Raw user SID bytes of a process token, or None when unavailable.
    fn token_user_sid(process: HANDLE) -> Option<Vec<u8>> {
        let mut token = HANDLE::default();
        unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) }.ok()?;
        let token = OwnedHandle(token);

        let mut needed = 0u32;
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return None;
        }
        let mut buffer = vec![0u8; needed as usize];
        unsafe {
            GetTokenInformation(
                token.0,
                TokenUser,
                Some(buffer.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
        }
        .ok()?;
        let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
        let sid: SID_AND_ATTRIBUTES = user.User;
        if sid.Sid.is_invalid() {
            return None;
        }
        let length = unsafe { GetLengthSid(sid.Sid) } as usize;
        if length == 0 {
            return None;
        }
        Some(unsafe { slice::from_raw_parts(sid.Sid.0.cast::<u8>(), length) }.to_vec())
    }

    /// Process creation time as raw FILETIME 100 ns ticks since 1601-01-01.
    fn create_time(process: HANDLE) -> Option<u64> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn device_paths_translate_through_the_prefix_map() {
        let prefixes = vec![
            ("\\device\\harddiskvolume4\\".to_string(), "C:".to_string()),
            ("\\device\\harddiskvolume2\\".to_string(), "U:".to_string()),
        ];
        assert_eq!(
            translate_device_path("\\Device\\HarddiskVolume4\\Games\\VRChat.exe", &prefixes),
            "C:\\Games\\VRChat.exe"
        );
        assert_eq!(
            translate_device_path("\\device\\harddiskvolume2\\kimi\\hex-vrc.exe", &prefixes),
            "U:\\kimi\\hex-vrc.exe"
        );
        // Unmatched and unknown-device paths pass through unchanged.
        assert_eq!(
            translate_device_path("\\Device\\HarddiskVolume9\\x.exe", &prefixes),
            "\\Device\\HarddiskVolume9\\x.exe"
        );
        assert_eq!(translate_device_path("C:\\x.exe", &prefixes), "C:\\x.exe");
    }

    #[test]
    fn device_path_translation_preserves_non_ascii_suffixes() {
        let prefixes = vec![("\\device\\harddiskvolume4\\".to_string(), "C:".to_string())];
        assert_eq!(
            translate_device_path(
                "\\Device\\HarddiskVolume4\\Spiele\\Über\\VRChat.exe",
                &prefixes
            ),
            "C:\\Spiele\\Über\\VRChat.exe"
        );
    }

    #[test]
    fn create_time_verification_accepts_only_the_same_instance() {
        // Real FILETIME values are ~1.3e17, above 2^53; identity must stay
        // exact at that magnitude.
        let ticks = 133_856_789_123_456_789u64;
        assert!(ticks > (1u64 << 53));
        assert_eq!(verify_create_time(ticks, Some(ticks)), Ok(()));
        assert_eq!(
            verify_create_time(ticks, None),
            Err(IdentityMismatch::UnknownCreateTime)
        );
        assert_eq!(
            verify_create_time(ticks, Some(ticks + 1)),
            Err(IdentityMismatch::DifferentProcess {
                expected: ticks,
                actual: ticks + 1
            })
        );
    }

    #[test]
    fn record_maps_to_the_contract_entry() {
        let record = ProcessRecord {
            pid: 7,
            parent_pid: 3,
            image_name: "VRChat.exe".to_string(),
            executable_path: None,
            is_current_user: true,
            create_time: Some(133_856_789_123_456_789),
        };
        let entry = ProcessEntry::from(&record);
        assert_eq!(entry.pid, 7);
        assert_eq!(entry.parent, 3);
        assert_eq!(entry.image_name, "VRChat.exe");
        assert_eq!(entry.path, None);
        assert_eq!(entry.create_time, Some(133_856_789_123_456_789));
        assert!(entry.is_current_user);
    }

    #[cfg(windows)]
    #[test]
    fn only_no_more_files_is_a_normal_snapshot_end() {
        use windows::Win32::Foundation::{
            ERROR_ACCESS_DENIED, ERROR_INVALID_PARAMETER, ERROR_NO_MORE_FILES,
        };
        use windows::core::HRESULT;
        assert!(windows_impl::is_no_more_files(HRESULT::from_win32(
            ERROR_NO_MORE_FILES.0
        )));
        assert!(!windows_impl::is_no_more_files(HRESULT::from_win32(
            ERROR_ACCESS_DENIED.0
        )));
        assert!(!windows_impl::is_no_more_files(HRESULT::from_win32(
            ERROR_INVALID_PARAMETER.0
        )));
        assert!(!windows_impl::is_no_more_files(HRESULT(0)));
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_includes_the_current_process_with_identity() {
        let records = snapshot_processes().unwrap();
        let pid = std::process::id();
        let me = records
            .iter()
            .find(|record| record.pid == pid)
            .expect("the current process must appear in the snapshot");
        assert!(me.is_current_user);
        assert!(me.create_time.is_some());
        assert!(me.executable_path.is_some());
        // A full walk ends only at ERROR_NO_MORE_FILES, so the table is never
        // silently truncated: it must contain many processes.
        assert!(records.len() > 10);
    }
}
