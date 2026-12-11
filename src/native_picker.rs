//! Win32 `IFileOpenDialog` adapter for the composition root's GGUF picker port.
//!
//! Runs in COM single-threaded-apartment mode on the calling model worker so
//! the UI thread never blocks. Only the selected filesystem path is returned;
//! no file contents are read here and no paths or errors are logged.

#![allow(unsafe_code)]

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows::Win32::Foundation::ERROR_CANCELLED;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOS_DONTADDTORECENT, FOS_FORCEFILESYSTEM, FileOpenDialog, IFileDialog, IFileOpenDialog,
    IShellItem, SIGDN_FILESYSPATH,
};
use windows::core::{HSTRING, Interface, PCWSTR};

use crate::model_catalog::ModelRole;
use crate::model_import::GgufFilePicker;

/// Native Windows GGUF open dialog. Choosing a file never adds it to the
/// Windows Recent Files / Quick Access list (`FOS_DONTADDTORECENT`).
#[derive(Clone, Copy, Debug, Default)]
pub struct Win32GgufPicker;

impl GgufFilePicker for Win32GgufPicker {
    fn pick_gguf(&self, role: ModelRole) -> Result<Option<PathBuf>, String> {
        // SAFETY: initializes COM on this model worker thread; balanced by
        // `CoUninitialize` after every COM pointer below has been dropped.
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) };
        if hr.is_err() {
            return Err("the native file picker could not initialize".to_owned());
        }
        let result = pick(role);
        // SAFETY: balances the successful `CoInitializeEx` above.
        unsafe { CoUninitialize() };
        result
    }
}

fn pick(role: ModelRole) -> Result<Option<PathBuf>, String> {
    // SAFETY: called from `pick_gguf` with STA COM initialized on this thread.
    let dialog: IFileOpenDialog = unsafe {
        CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)
            .map_err(|_| "the native file picker could not start".to_owned())?
    };
    let base: IFileDialog = dialog
        .cast()
        .map_err(|_| "the file picker is unavailable".to_owned())?;
    // SAFETY: `base` is a live COM object on this STA thread.
    unsafe {
        let mut flags = base
            .GetOptions()
            .map_err(|_| "the file picker could not be configured".to_owned())?;
        flags |= FOS_FORCEFILESYSTEM | FOS_DONTADDTORECENT;
        base.SetOptions(flags)
            .map_err(|_| "the file picker could not be configured".to_owned())?;
        let title = HSTRING::from(format!("Import {} GGUF model", role.label()));
        base.SetTitle(&title)
            .map_err(|_| "the file picker could not be configured".to_owned())?;
        let name = HSTRING::from("GGUF models (*.gguf)");
        let spec = HSTRING::from("*.gguf");
        let filters = [COMDLG_FILTERSPEC {
            pszName: PCWSTR(name.as_ptr()),
            pszSpec: PCWSTR(spec.as_ptr()),
        }];
        base.SetFileTypes(&filters)
            .map_err(|_| "the file picker filter could not be set".to_owned())?;
        base.SetFileTypeIndex(1)
            .map_err(|_| "the file picker filter could not be set".to_owned())?;
        match base.Show(None) {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            Err(_) => return Err("the file picker dialog failed".to_owned()),
        }
        let item: IShellItem = base
            .GetResult()
            .map_err(|_| "the selected file could not be read".to_owned())?;
        shell_path(&item).map(Some)
    }
}

/// SAFETY: caller holds a live `IShellItem` on an initialized STA thread.
unsafe fn shell_path(item: &IShellItem) -> Result<PathBuf, String> {
    // SAFETY: caller guarantees STA COM and a live item.
    let raw = unsafe {
        item.GetDisplayName(SIGDN_FILESYSPATH)
            .map_err(|_| "the selected file path could not be read".to_owned())?
    };
    if raw.is_null() {
        return Err("the selected file path is empty".to_owned());
    }
    // SAFETY: `raw` is a NUL-terminated UTF-16 string owned by COM until freed.
    let wide = unsafe { raw.as_wide() };
    let path = PathBuf::from(OsString::from_wide(wide));
    // SAFETY: `raw` was allocated by `GetDisplayName` with `CoTaskMemAlloc`.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Ok(path)
}
