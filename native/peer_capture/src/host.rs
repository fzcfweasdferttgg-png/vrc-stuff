//! Safe host-information queries for diagnostics: PE file versions and
//! physical memory.
//!
//! These exist so the safe main crate (which forbids `unsafe`) can report
//! runtime component versions — for example a running SteamVR's
//! `vrserver.exe` — without registry reads. Every query is best-effort:
//! absence or an unqueryable file is `None`, never an error. The Win32 calls
//! are confined to the `imp` module; the version formatting is pure and
//! unit-tested.

use std::path::Path;

/// Physical memory snapshot in bytes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PhysicalMemory {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// The file version (`major.minor.build.revision`) of a PE file, or `None`
/// when the file has no version resource or cannot be read.
pub fn file_version(path: &Path) -> Option<String> {
    imp::file_version(path)
}

/// Total and available physical memory, or `None` when the query fails.
pub fn physical_memory() -> Option<PhysicalMemory> {
    imp::physical_memory()
}

/// Format the `dwFileVersionMS`/`dwFileVersionLS` pair of a
/// `VS_FIXEDFILEINFO` as `major.minor.build.revision`.
fn format_file_version(ms: u32, ls: u32) -> String {
    format!("{}.{}.{}.{}", ms >> 16, ms & 0xffff, ls >> 16, ls & 0xffff)
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FFI_SIGNATURE, VS_FIXEDFILEINFO,
        VerQueryValueW,
    };
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows::core::PCWSTR;

    use super::{PhysicalMemory, format_file_version};

    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(once(0)).collect()
    }

    pub fn file_version(path: &Path) -> Option<String> {
        let file: Vec<u16> = path.as_os_str().encode_wide().chain(once(0)).collect();
        let size = unsafe { GetFileVersionInfoSizeW(PCWSTR(file.as_ptr()), None) };
        if size == 0 {
            return None;
        }
        // A u32 backing store keeps the buffer aligned for VS_FIXEDFILEINFO.
        let mut buffer = vec![0_u32; (size as usize).div_ceil(4)];
        unsafe {
            GetFileVersionInfoW(
                PCWSTR(file.as_ptr()),
                None,
                size,
                buffer.as_mut_ptr().cast(),
            )
            .ok()?;
        }
        let root = wide("\\");
        let mut value: *mut c_void = std::ptr::null_mut();
        let mut length: u32 = 0;
        let found = unsafe {
            VerQueryValueW(
                buffer.as_ptr().cast(),
                PCWSTR(root.as_ptr()),
                &mut value,
                &mut length,
            )
        };
        if !found.as_bool() || value.is_null() || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        // The pointer aliases the aligned buffer above and stays valid for
        // the read; the length check bounds the struct size.
        let info = unsafe { &*(value.cast::<VS_FIXEDFILEINFO>()) };
        if info.dwSignature != VS_FFI_SIGNATURE as u32 {
            return None;
        }
        Some(format_file_version(
            info.dwFileVersionMS,
            info.dwFileVersionLS,
        ))
    }

    pub fn physical_memory() -> Option<PhysicalMemory> {
        let mut status = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..MEMORYSTATUSEX::default()
        };
        unsafe { GlobalMemoryStatusEx(&mut status).ok()? };
        Some(PhysicalMemory {
            total_bytes: status.ullTotalPhys,
            available_bytes: status.ullAvailPhys,
        })
    }
}

#[cfg(not(windows))]
mod imp {
    use std::path::Path;

    use super::PhysicalMemory;

    pub fn file_version(_path: &Path) -> Option<String> {
        None
    }

    pub fn physical_memory() -> Option<PhysicalMemory> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_versions_format_as_dotted_quads() {
        assert_eq!(format_file_version(0, 0), "0.0.0.0");
        assert_eq!(
            format_file_version(10 << 16, 26100 << 16 | 1),
            "10.0.26100.1"
        );
        assert_eq!(format_file_version(1 << 16 | 2, 3 << 16 | 4), "1.2.3.4");
    }
}
