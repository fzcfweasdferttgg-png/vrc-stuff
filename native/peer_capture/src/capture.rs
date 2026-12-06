//! WASAPI process-loopback capture backend (Windows 10 build 20438+).
//!
//! This module is the only one that talks to the Windows audio APIs, following
//! the proctap `_native.cpp` reference: activate an `IAudioClient` on the
//! `VAD\Process_Loopback` virtual device with
//! `PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE`, initialize a shared
//! loopback stream (48 kHz float32 stereo, falling back to 44.1 kHz int16
//! stereo), and drain packets by polling.
//!
//! There is deliberately **no** device-wide fallback: if a process-specific
//! client cannot be activated, capture fails. A successful activation is
//! therefore always process-specific, which the session reports as
//! `is_process_specific: true`.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{
    CloseHandle, E_POINTER, FILETIME, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS, AUDIOCLIENT_ACTIVATION_PARAMS_0,
    AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK, AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS,
    ActivateAudioInterfaceAsync, IActivateAudioInterfaceAsyncOperation,
    IActivateAudioInterfaceCompletionHandler, IActivateAudioInterfaceCompletionHandler_Impl,
    IAudioCaptureClient, IAudioClient, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK, WAVE_FORMAT_PCM, WAVEFORMATEX,
};
use windows::Win32::Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    BLOB, COINIT_APARTMENTTHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
    IAgileObject_Impl,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    WaitForSingleObject,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::core::{HRESULT, IUnknown, Interface, Ref, implement};

use crate::frame::{SampleFormat, StreamFormat};
use crate::session::{CaptureBackend, CaptureError, Packet, PumpOutcome};

/// Minimum Windows 10 build with process loopback support (20H1-era).
pub const MINIMUM_BUILD: u32 = 20_438;

const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(10);
const BUFFER_DURATION_100NS: i64 = 10_000_000; // 1 second

#[repr(C)]
struct RtlOsVersionInfoW {
    os_version_info_size: u32,
    major_version: u32,
    minor_version: u32,
    build_number: u32,
    platform_id: u32,
    csd_version: [u16; 128],
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn RtlGetVersion(info: *mut RtlOsVersionInfoW) -> i32;
}

/// OS build number via `RtlGetVersion` (not subject to manifest shims).
pub fn os_build() -> Option<u32> {
    let mut info = RtlOsVersionInfoW {
        os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
        major_version: 0,
        minor_version: 0,
        build_number: 0,
        platform_id: 0,
        csd_version: [0; 128],
    };
    let status = unsafe { RtlGetVersion(&mut info) };
    if status == 0 {
        Some(info.build_number)
    } else {
        None
    }
}

/// Gate capture on the process-loopback minimum OS build.
pub fn ensure_process_loopback_supported() -> Result<(), CaptureError> {
    match os_build() {
        Some(build) if build >= MINIMUM_BUILD => Ok(()),
        Some(build) => Err(CaptureError::UnsupportedOs { build }),
        None => Err(CaptureError::UnsupportedOs { build: 0 }),
    }
}

/// Balances `CoInitializeEx` when this thread performed the initialization.
struct ComGuard {
    uninitialize: bool,
}

impl ComGuard {
    fn new() -> Result<Self, CaptureError> {
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result == RPC_E_CHANGED_MODE {
            // Another apartment model is already active on this thread; the
            // activation path works from either, so this is acceptable.
            Ok(Self {
                uninitialize: false,
            })
        } else if result.is_ok() {
            Ok(Self { uninitialize: true })
        } else {
            Err(CaptureError::Activation(format!(
                "CoInitializeEx failed: {result:?}"
            )))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.uninitialize {
            unsafe { CoUninitialize() };
        }
    }
}

/// Owned process handle used to detect target exit.
struct ProcessHandle(HANDLE);

impl ProcessHandle {
    fn open_for_watch(pid: u32) -> Result<Self, CaptureError> {
        let handle = unsafe {
            OpenProcess(
                PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                false,
                pid,
            )
        }
        .map_err(|error| {
            CaptureError::TargetWatch(format!("OpenProcess({pid}) failed: {error}"))
        })?;
        Ok(Self(handle))
    }

    /// Creation time of the watched process, queried on this exact handle so
    /// the identity check and the exit watch cover the same process instance.
    fn create_time(&self) -> Option<u64> {
        let mut created = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        unsafe { GetProcessTimes(self.0, &mut created, &mut exited, &mut kernel, &mut user) }
            .ok()?;
        Some((u64::from(created.dwHighDateTime) << 32) | u64::from(created.dwLowDateTime))
    }
}

impl Drop for ProcessHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

/// Owned activated interface pointer that may cross threads (`IUnknown` is
/// not `Send`). Dropping it releases the reference, so a completion that
/// arrives after the waiter gave up cannot leak the interface.
struct ActivatedInterface(usize);

impl ActivatedInterface {
    fn from_iunknown(unknown: IUnknown) -> Self {
        Self(unknown.into_raw() as usize)
    }

    fn into_iunknown(self) -> IUnknown {
        let raw = self.0;
        std::mem::forget(self);
        unsafe { IUnknown::from_raw(raw as *mut core::ffi::c_void) }
    }
}

impl Drop for ActivatedInterface {
    fn drop(&mut self) {
        if self.0 != 0 {
            drop(unsafe { IUnknown::from_raw(self.0 as *mut core::ffi::c_void) });
        }
    }
}

/// Shared slot between the activation callback and the waiting thread.
///
/// One mutex guards the result and the abandoned flag together, so a callback
/// that completes after the waiter timed out observes `abandoned` and drops
/// the payload instead of leaking it; a duplicate completion drops the second
/// payload instead of overwriting (and leaking) the first.
struct ActivationState<T> {
    slot: Mutex<ActivationSlot<T>>,
    ready: Condvar,
}

struct ActivationSlot<T> {
    result: Option<Result<T, HRESULT>>,
    abandoned: bool,
}

impl<T> Default for ActivationState<T> {
    fn default() -> Self {
        Self {
            slot: Mutex::new(ActivationSlot {
                result: None,
                abandoned: false,
            }),
            ready: Condvar::new(),
        }
    }
}

impl<T> ActivationState<T> {
    fn complete(&self, result: Result<T, HRESULT>) {
        let mut slot = self.slot.lock().unwrap_or_else(|error| error.into_inner());
        if slot.abandoned || slot.result.is_some() {
            drop(result);
            return;
        }
        slot.result = Some(result);
        drop(slot);
        self.ready.notify_all();
    }

    fn wait(&self, timeout: Duration) -> Result<T, CaptureError> {
        let deadline = Instant::now() + timeout;
        let mut slot = self.slot.lock().unwrap_or_else(|error| error.into_inner());
        loop {
            if let Some(result) = slot.result.take() {
                return result.map_err(|hr| {
                    CaptureError::Activation(format!("activation completed with {hr:?}"))
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                slot.abandoned = true;
                return Err(CaptureError::Activation("activation timed out".to_string()));
            }
            let (guard, _) = self
                .ready
                .wait_timeout(slot, remaining)
                .unwrap_or_else(|error| error.into_inner());
            slot = guard;
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct ActivationHandler {
    state: Arc<ActivationState<ActivatedInterface>>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ActivationHandler_Impl {
    fn ActivateCompleted(
        &self,
        activateoperation: Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        // Every path completes the state exactly once: a callback that bailed
        // out early would leave the waiter hanging until the timeout.
        let result: Result<IUnknown, HRESULT> = match activateoperation.ok() {
            Err(error) => Err(error.code()),
            Ok(operation) => {
                let mut activate_result = HRESULT::default();
                let mut activated: Option<IUnknown> = None;
                match unsafe { operation.GetActivateResult(&mut activate_result, &mut activated) } {
                    Err(error) => Err(error.code()),
                    Ok(()) if activate_result.is_ok() => activated.ok_or(E_POINTER),
                    Ok(()) => Err(activate_result),
                }
            }
        };
        self.state
            .complete(result.map(ActivatedInterface::from_iunknown));
        Ok(())
    }
}

impl IAgileObject_Impl for ActivationHandler_Impl {}

/// Activate a process-specific loopback `IAudioClient` for `pid`, including
/// its process tree.
fn activate_process_client(pid: u32) -> Result<IAudioClient, CaptureError> {
    let state = Arc::new(ActivationState::<ActivatedInterface>::default());
    let handler: IActivateAudioInterfaceCompletionHandler = ActivationHandler {
        state: Arc::clone(&state),
    }
    .into();

    // MMDevAPI retains the activation-params blob pointer past the activation
    // call and reads it again during audio-session teardown at process exit.
    // Stack locals are reused by then, which turns teardown into a wild free
    // (observed as 0xC0000374 at process exit). Keep both the params and the
    // PROPVARIANT at stable addresses for the rest of the process lifetime;
    // this is a deliberate one-time leak of a few dozen bytes per helper run.
    let params: &'static mut AUDIOCLIENT_ACTIVATION_PARAMS =
        Box::leak(Box::new(AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                },
            },
        }));
    let variant: &'static mut PROPVARIANT = Box::leak(Box::new(PROPVARIANT::default()));
    unsafe {
        let inner = &mut *variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB {
            cbSize: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
            pBlobData: (params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast(),
        };
    }

    let _operation = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )
    }
    .map_err(|error| CaptureError::Activation(format!("ActivateAudioInterfaceAsync: {error}")))?;

    let activated = state.wait(ACTIVATION_TIMEOUT)?.into_iunknown();
    activated.cast::<IAudioClient>().map_err(|error| {
        CaptureError::Activation(format!("activated object is not an IAudioClient: {error}"))
    })
}

fn wave_format(sample_rate: u32, bits: u16, tag: u16) -> WAVEFORMATEX {
    let block_align = 2 * bits / 8; // stereo
    WAVEFORMATEX {
        wFormatTag: tag,
        nChannels: 2,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * u32::from(block_align),
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Initialize the client at 48 kHz float32 stereo, falling back to 44.1 kHz
/// int16 stereo (the proctap reference formats). When `GetMixFormat` answers
/// (it is `E_NOTIMPL` for process loopback), a mismatch is an error rather
/// than silently misinterpreted PCM.
fn initialize_client(client: &IAudioClient) -> Result<StreamFormat, CaptureError> {
    let mut format = wave_format(48_000, 32, WAVE_FORMAT_IEEE_FLOAT as u16);
    let mut sample_format = SampleFormat::F32Le;
    let initialized = unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK,
            BUFFER_DURATION_100NS,
            0,
            &format,
            None,
        )
    };
    if initialized.is_err() {
        format = wave_format(44_100, 16, WAVE_FORMAT_PCM as u16);
        sample_format = SampleFormat::S16Le;
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    BUFFER_DURATION_100NS,
                    0,
                    &format,
                    None,
                )
                .map_err(|error| {
                    CaptureError::FormatUnsupported(format!(
                        "48 kHz f32 and 44.1 kHz s16 both refused; last error: {error}"
                    ))
                })?;
        }
    }

    if let Ok(actual) = unsafe { client.GetMixFormat() } {
        let actual_format = unsafe { *actual };
        unsafe { CoTaskMemFree(Some(actual.cast())) };
        // WAVEFORMATEX is packed; copy fields to aligned locals before use.
        let actual_rate = actual_format.nSamplesPerSec;
        let actual_bits = actual_format.wBitsPerSample;
        let actual_tag = actual_format.wFormatTag;
        let actual_channels = actual_format.nChannels;
        let requested_rate = format.nSamplesPerSec;
        let requested_bits = format.wBitsPerSample;
        let requested_tag = format.wFormatTag;
        let requested_channels = format.nChannels;
        if actual_rate != requested_rate
            || actual_bits != requested_bits
            || actual_tag != requested_tag
            || actual_channels != requested_channels
        {
            return Err(CaptureError::FormatMismatch(format!(
                "requested {requested_rate} Hz/{requested_bits} bit/tag {requested_tag:#06x}/{requested_channels} ch, mix format is {actual_rate} Hz/{actual_bits} bit/tag {actual_tag:#06x}/{actual_channels} ch"
            )));
        }
    }

    Ok(StreamFormat {
        sample_rate: format.nSamplesPerSec,
        channels: format.nChannels,
        sample_format,
    })
}

/// WASAPI process-loopback backend for one target PID.
pub struct WasapiProcessCapture {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    process: ProcessHandle,
    format: StreamFormat,
    started: bool,
    _com: ComGuard,
}

impl WasapiProcessCapture {
    /// Activate and initialize process-specific capture for `pid`, requiring
    /// the target to be the exact process instance created at
    /// `expected_create_time` (raw FILETIME ticks).
    pub fn activate(pid: u32, expected_create_time: u64) -> Result<Self, CaptureError> {
        ensure_process_loopback_supported()?;
        let process = ProcessHandle::open_for_watch(pid)?;
        // Verify identity on the exact handle that will be watched, closing
        // the race between the snapshot-based check and activation (the PID
        // could be reused in between).
        let actual = process.create_time();
        if actual != Some(expected_create_time) {
            return Err(CaptureError::IdentityMismatch {
                expected: expected_create_time,
                actual,
            });
        }
        let com = ComGuard::new()?;
        let audio_client = activate_process_client(pid)?;
        let format = initialize_client(&audio_client)?;
        let capture_client =
            unsafe { audio_client.GetService::<IAudioCaptureClient>() }.map_err(|error| {
                CaptureError::Activation(format!("GetService(IAudioCaptureClient): {error}"))
            })?;
        Ok(Self {
            audio_client,
            capture_client,
            process,
            format,
            started: false,
            _com: com,
        })
    }

    fn drain(&self) -> Result<Vec<Packet>, CaptureError> {
        let mut packets = Vec::new();
        loop {
            let packet_size = unsafe { self.capture_client.GetNextPacketSize() }
                .map_err(|error| CaptureError::Read(format!("GetNextPacketSize: {error}")))?;
            if packet_size == 0 {
                break;
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            unsafe {
                self.capture_client
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
            }
            .map_err(|error| CaptureError::Read(format!("GetBuffer: {error}")))?;
            let byte_len = frames as usize * self.format.block_align();
            let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
            let discontinuity = flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0;
            let buffer = if silent || data.is_null() {
                vec![0u8; byte_len]
            } else {
                unsafe { std::slice::from_raw_parts(data, byte_len) }.to_vec()
            };
            unsafe { self.capture_client.ReleaseBuffer(frames) }
                .map_err(|error| CaptureError::Read(format!("ReleaseBuffer: {error}")))?;
            packets.push(Packet {
                frame_count: frames,
                discontinuity,
                silent,
                data: buffer,
            });
        }
        Ok(packets)
    }
}

impl CaptureBackend for WasapiProcessCapture {
    fn format(&self) -> StreamFormat {
        self.format
    }

    fn start(&mut self) -> Result<(), CaptureError> {
        unsafe { self.audio_client.Start() }
            .map_err(|error| CaptureError::Start(format!("IAudioClient::Start: {error}")))?;
        self.started = true;
        Ok(())
    }

    fn pump(&mut self, wait: Duration) -> Result<PumpOutcome, CaptureError> {
        let millis = wait.as_millis().min(u128::from(u32::MAX)) as u32;
        let outcome = unsafe { WaitForSingleObject(self.process.0, millis) };
        let exited = outcome == WAIT_OBJECT_0;
        if !exited && outcome != WAIT_TIMEOUT {
            return Err(CaptureError::TargetWatch(format!(
                "WaitForSingleObject returned {outcome:?}"
            )));
        }
        let packets = self.drain()?;
        Ok(if exited {
            PumpOutcome::TargetExited(packets)
        } else {
            PumpOutcome::Running(packets)
        })
    }

    fn stop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.audio_client.Stop();
            }
            self.started = false;
        }
    }
}

impl Drop for WasapiProcessCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn os_build_is_reported_on_this_system() {
        // The helper only runs on Windows; the build must be readable.
        let build = os_build();
        assert!(build.is_some());
        assert!(build.unwrap_or(0) > 0);
    }

    #[test]
    fn this_development_machine_meets_the_minimum_build() {
        assert!(ensure_process_loopback_supported().is_ok());
    }

    /// Payload that counts its own drops, so leak-free abandonment is
    /// observable without COM objects.
    #[derive(Debug)]
    struct DropTracker(Arc<AtomicUsize>);

    impl DropTracker {
        fn new(drops: &Arc<AtomicUsize>) -> Self {
            Self(Arc::clone(drops))
        }
    }

    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn completed_value_is_returned_by_wait() {
        let state = ActivationState::<u32>::default();
        state.complete(Ok(42));
        assert_eq!(state.wait(Duration::from_millis(50)).unwrap(), 42);
    }

    #[test]
    fn error_result_passes_through_wait() {
        let state = ActivationState::<u32>::default();
        state.complete(Err(E_POINTER));
        let error = state.wait(Duration::from_millis(50)).unwrap_err();
        assert!(matches!(error, CaptureError::Activation(_)));
    }

    #[test]
    fn wait_blocks_until_a_late_completion() {
        let drops = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(ActivationState::<DropTracker>::default());
        let completer = {
            let state = Arc::clone(&state);
            let drops = Arc::clone(&drops);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(30));
                state.complete(Ok(DropTracker::new(&drops)));
            })
        };
        let value = state.wait(Duration::from_secs(5)).unwrap();
        completer.join().unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 0);
        drop(value);
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn timeout_abandons_and_a_late_success_is_dropped_not_leaked() {
        let drops = Arc::new(AtomicUsize::new(0));
        let state = ActivationState::<DropTracker>::default();
        let error = state.wait(Duration::from_millis(20)).unwrap_err();
        assert!(matches!(error, CaptureError::Activation(_)));
        // The callback arrives after the waiter gave up: the payload must be
        // dropped (releasing the interface), never stored and leaked.
        state.complete(Ok(DropTracker::new(&drops)));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_duplicate_completion_drops_the_second_payload() {
        let drops = Arc::new(AtomicUsize::new(0));
        let state = ActivationState::<DropTracker>::default();
        state.complete(Ok(DropTracker::new(&drops)));
        state.complete(Ok(DropTracker::new(&drops)));
        // The second payload is dropped instead of overwriting (leaking) the
        // first; the first is still delivered.
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        let value = state.wait(Duration::from_millis(50)).unwrap();
        assert_eq!(drops.load(Ordering::SeqCst), 1);
        drop(value);
        assert_eq!(drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn completion_after_abandon_does_not_wake_a_future_wait() {
        let drops = Arc::new(AtomicUsize::new(0));
        let state = ActivationState::<DropTracker>::default();
        let _ = state.wait(Duration::from_millis(10)).unwrap_err();
        state.complete(Ok(DropTracker::new(&drops)));
        // A second wait must not observe the abandoned completion.
        let error = state.wait(Duration::from_millis(10)).unwrap_err();
        assert!(matches!(error, CaptureError::Activation(_)));
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
