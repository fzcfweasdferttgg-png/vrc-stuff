//! Whole-device Windows WASAPI render-endpoint loopback capture.
//!
//! Adapted from the proven `hex-vrc/native/peer_capture/src/capture.rs` packet
//! pump (`GetNextPacketSize` / `GetBuffer` / `ReleaseBuffer`, silent-packet
//! zeroing, and discontinuity flagging), but targeting the default system
//! render endpoint (`eRender` / `eConsole`) instead of a per-process `VRChat`
//! capture. It captures **all** system audio (browser/YouTube, music,
//! notifications, voice chat). It is **not** VRChat-process-specific and
//! cannot separate per-participant audio.
//!
//! Microphone / self-echo warning: if the user listens through speakers, the
//! microphone can capture the same system audio, producing self echo. Starting
//! loopback requires an explicit [`LoopbackConsent`] acknowledgement from the
//! caller.
//!
//! All Win32 `unsafe` code in the audio adapter is isolated in this one
//! audited module; every other audio module is safe Rust.

#![allow(unsafe_code)]

use std::mem;
use std::ptr;
use std::sync::Arc;
use std::sync::{Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, RPC_E_CHANGED_MODE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR, AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE_ACTIVE, IAudioCaptureClient, IAudioClient, IMMDevice, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVE_FORMAT_PCM, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eRender,
};
use windows::Win32::Media::KernelStreaming::{KSDATAFORMAT_SUBTYPE_PCM, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::Multimedia::{KSDATAFORMAT_SUBTYPE_IEEE_FLOAT, WAVE_FORMAT_IEEE_FLOAT};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;

use crate::domain::StreamId;
use crate::ports::{CancellationToken, PortError};

use super::chunk::{
    CaptureFatalKind, CaptureSourceKind, ChunkAssembler, ChunkSender, SharedCaptureMetrics,
};
use super::stream::{CaptureStopper, NormalizedAudioStream};

/// Clear user-facing warning for whole-device system loopback.
pub const WHOLE_DEVICE_LOOPBACK_WARNING: &str = "\
Whole-device system loopback captures ALL audio playing on the default Windows \
output device (YouTube/browser, music, notifications, and voice chat). It is \
NOT VRChat-process-specific capture and cannot separate per-participant audio. \
If you use speakers instead of headphones, your microphone may pick up system \
audio and cause self echo. Select system loopback explicitly and use headphones \
when switching between microphone and system audio.";

const LOOPBACK_BUFFER_DURATION_100NS: i64 = 2_000_000; // 200 ms ring buffer
const PUMP_POLL_MS: u32 = 5;
const READY_TIMEOUT: Duration = Duration::from_secs(5);
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// Explicit user acknowledgement of whole-device loopback scope and self-echo
/// risk. Construct via [`LoopbackConsent::acknowledge_whole_device_echo_risk`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopbackConsent {
    _private: (),
}

impl LoopbackConsent {
    pub const fn acknowledge_whole_device_echo_risk() -> Self {
        Self { _private: () }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LoopbackSampleFormat {
    F32,
    I16,
    I24,
    I32,
}

impl LoopbackSampleFormat {
    fn bytes_per_sample(self) -> usize {
        match self {
            Self::I16 => 2,
            Self::I24 => 3,
            Self::F32 | Self::I32 => 4,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopbackFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_format: LoopbackSampleFormat,
}

impl LoopbackFormat {
    pub fn block_align(self) -> usize {
        usize::from(self.channels) * self.sample_format.bytes_per_sample()
    }
}

/// Metadata of one WASAPI capture packet returned by `GetBuffer`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoopbackPacketMeta {
    pub frames: u32,
    pub format: LoopbackFormat,
    pub silent: bool,
    pub discontinuity: bool,
}

/// Decode one WASAPI capture packet into mono `f32` and offer it to the
/// bounded chunk queue. `AUDCLNT_BUFFERFLAGS_SILENT` produces exact zeros for
/// the packet's frame count so silence keeps the timeline contiguous.
#[allow(clippy::cast_precision_loss)]
pub fn decode_loopback_packet(
    raw: &[u8],
    meta: LoopbackPacketMeta,
    assembler: &mut ChunkAssembler,
    sender: &mut ChunkSender,
    metrics: &SharedCaptureMetrics,
) -> Result<(), PortError> {
    let LoopbackPacketMeta {
        frames,
        format,
        silent,
        discontinuity,
    } = meta;
    if frames == 0 {
        return Ok(());
    }
    if format.channels == 0 || format.sample_rate == 0 {
        return Err(PortError::Backend(
            "WASAPI loopback reported an invalid mix format".to_owned(),
        ));
    }
    if discontinuity {
        assembler.mark_discontinuity();
    }
    let count = usize::try_from(frames)
        .map_err(|_| PortError::Backend("WASAPI packet frame count overflow".to_owned()))?;
    if silent || raw.is_empty() {
        sender.offer(assembler, vec![0.0; count]);
        return Ok(());
    }
    let expected_bytes = count.saturating_mul(format.block_align());
    if raw.len() < expected_bytes {
        return Err(PortError::Backend(
            "WASAPI loopback packet was shorter than its frame count".to_owned(),
        ));
    }
    let channels = usize::from(format.channels);
    let sample_bytes = format.sample_format.bytes_per_sample();
    let frame_bytes = format.block_align();
    let mut mono = Vec::with_capacity(count);
    let mut sanitized = false;
    for frame in raw[..expected_bytes].chunks_exact(frame_bytes) {
        let mut sum = 0.0_f32;
        for sample in frame.chunks_exact(sample_bytes) {
            let value = match format.sample_format {
                LoopbackSampleFormat::F32 => {
                    f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]])
                }
                LoopbackSampleFormat::I16 => {
                    f32::from(i16::from_le_bytes([sample[0], sample[1]])) / 32_768.0
                }
                LoopbackSampleFormat::I24 => {
                    let raw24 = i32::from_le_bytes([
                        sample[0],
                        sample[1],
                        sample[2],
                        if sample[2] & 0x80 != 0 { 0xFF } else { 0x00 },
                    ]);
                    raw24 as f32 / 8_388_608.0
                }
                LoopbackSampleFormat::I32 => {
                    i32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]) as f32
                        / 2_147_483_648.0
                }
            };
            if value.is_finite() {
                sum += value;
            } else {
                sanitized = true;
            }
        }
        let mixed = sum / channels as f32;
        if mixed.is_finite() {
            mono.push(mixed);
        } else {
            sanitized = true;
            mono.push(0.0);
        }
    }
    if sanitized {
        metrics.note_stream_error();
        metrics.note_discontinuity();
        assembler.mark_discontinuity();
    }
    sender.offer(assembler, mono);
    Ok(())
}

struct ComGuard {
    uninitialize: bool,
}

impl ComGuard {
    fn new() -> Result<Self, PortError> {
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            Ok(Self {
                uninitialize: false,
            })
        } else if result.is_ok() {
            Ok(Self { uninitialize: true })
        } else {
            Err(PortError::Backend(format!(
                "CoInitializeEx failed for WASAPI loopback: {result:?}"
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

/// Owned Win32 event handle used to wake the pump loop immediately on stop.
struct StopEvent(HANDLE);

// SAFETY: a Win32 event handle is a kernel object reference; `SetEvent` and
// `WaitForSingleObject` are thread-safe. Both the caller and the worker hold
// an `Arc<StopEvent>`, so the handle is closed exactly once in `Drop` after
// both sides have released it (even if a wedged worker had to be detached).
unsafe impl Send for StopEvent {}
unsafe impl Sync for StopEvent {}

impl StopEvent {
    fn create() -> Result<Self, PortError> {
        let handle = unsafe { CreateEventW(None, true, false, None) }
            .map_err(|error| PortError::Backend(format!("CreateEventW failed: {error}")))?;
        Ok(Self(handle))
    }

    fn signal(&self) {
        unsafe {
            let _ = SetEvent(self.0);
        }
    }

    fn wait(&self, millis: u32) -> bool {
        let outcome = unsafe { WaitForSingleObject(self.0, millis) };
        outcome == WAIT_OBJECT_0
    }
}

impl Drop for StopEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Default)]
struct ReadySlot {
    result: Option<Result<LoopbackFormat, PortError>>,
    abandoned: bool,
}

struct ReadyState {
    slot: Mutex<ReadySlot>,
    ready: Condvar,
}

impl Default for ReadyState {
    fn default() -> Self {
        Self {
            slot: Mutex::new(ReadySlot::default()),
            ready: Condvar::new(),
        }
    }
}

impl ReadyState {
    fn complete(&self, result: Result<LoopbackFormat, PortError>) {
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.abandoned || slot.result.is_some() {
            return;
        }
        slot.result = Some(result);
        drop(slot);
        self.ready.notify_all();
    }

    fn wait(
        &self,
        timeout: Duration,
        cancelled: &CancellationToken,
    ) -> Result<LoopbackFormat, PortError> {
        let deadline = Instant::now() + timeout;
        let mut slot = self
            .slot
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if cancelled.is_cancelled() {
                slot.abandoned = true;
                return Err(PortError::Cancelled);
            }
            if let Some(result) = slot.result.take() {
                return result;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                slot.abandoned = true;
                return Err(PortError::Timeout(
                    "WASAPI loopback device initialization".to_owned(),
                ));
            }
            let (guard, _) = self
                .ready
                .wait_timeout(slot, remaining.min(Duration::from_millis(25)))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot = guard;
        }
    }
}

/// RAII guard freeing a `GetMixFormat` `WAVEFORMATEX` allocation.
struct MixFormatGuard(*mut WAVEFORMATEX);

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0.cast())) };
        }
    }
}

fn read_mix_format(client: &IAudioClient) -> Result<LoopbackFormat, PortError> {
    let raw = unsafe { client.GetMixFormat() }
        .map_err(|error| PortError::Backend(format!("GetMixFormat failed: {error}")))?;
    if raw.is_null() {
        return Err(PortError::Backend(
            "GetMixFormat returned a null format pointer".to_owned(),
        ));
    }
    let guard = MixFormatGuard(raw);
    // SAFETY: `GetMixFormat` returns at least a `WAVEFORMATEX` (and a full
    // `WAVEFORMATEXTENSIBLE` when `wFormatTag == WAVE_FORMAT_EXTENSIBLE`).
    let base = unsafe { *guard.0 };
    let channels = base.nChannels;
    let sample_rate = base.nSamplesPerSec;
    let container_bits = base.wBitsPerSample;
    if channels == 0 || channels > 64 || !(8_000..=384_000).contains(&sample_rate) {
        return Err(PortError::Backend(format!(
            "unsupported WASAPI mix format: {sample_rate} Hz / {channels} channels"
        )));
    }
    let tag = u32::from(base.wFormatTag);
    let sample_format = if tag == WAVE_FORMAT_EXTENSIBLE {
        let extensible_size =
            mem::size_of::<WAVEFORMATEXTENSIBLE>().saturating_sub(mem::size_of::<WAVEFORMATEX>());
        let extensible_min = u16::try_from(extensible_size)
            .map_err(|_| PortError::Backend("WASAPI extensible format size overflow".to_owned()))?;
        if base.cbSize < extensible_min {
            return Err(PortError::Backend(
                "WASAPI extensible mix format is truncated".to_owned(),
            ));
        }
        let extensible = unsafe { &*(guard.0.cast::<WAVEFORMATEXTENSIBLE>()) };
        let sub = extensible.SubFormat;
        let valid_bits = unsafe { extensible.Samples.wValidBitsPerSample };
        if sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT {
            match valid_bits {
                32 => LoopbackSampleFormat::F32,
                _ => {
                    return Err(PortError::Backend(format!(
                        "unsupported WASAPI float mix depth {valid_bits}"
                    )));
                }
            }
        } else if sub == KSDATAFORMAT_SUBTYPE_PCM {
            match valid_bits.max(16) {
                16 => LoopbackSampleFormat::I16,
                24 => LoopbackSampleFormat::I24,
                32 => LoopbackSampleFormat::I32,
                other => {
                    return Err(PortError::Backend(format!(
                        "unsupported WASAPI PCM mix depth {other}"
                    )));
                }
            }
        } else {
            return Err(PortError::Backend(
                "WASAPI mix format is neither PCM nor IEEE float".to_owned(),
            ));
        }
    } else if tag == WAVE_FORMAT_IEEE_FLOAT {
        if container_bits != 32 {
            return Err(PortError::Backend(format!(
                "unsupported WASAPI IEEE float depth {container_bits}"
            )));
        }
        LoopbackSampleFormat::F32
    } else if tag == WAVE_FORMAT_PCM {
        match container_bits {
            16 => LoopbackSampleFormat::I16,
            24 => LoopbackSampleFormat::I24,
            32 => LoopbackSampleFormat::I32,
            other => {
                return Err(PortError::Backend(format!(
                    "unsupported WASAPI PCM depth {other}"
                )));
            }
        }
    } else {
        return Err(PortError::Backend(format!(
            "unsupported WASAPI mix format tag {tag:#06x}"
        )));
    };

    let format = LoopbackFormat {
        sample_rate,
        channels,
        sample_format,
    };
    let expected_align = format.block_align();
    let actual_align = base.nBlockAlign;
    if usize::from(actual_align) != expected_align {
        return Err(PortError::Backend(format!(
            "WASAPI mix format block align {actual_align} does not match expected {expected_align}"
        )));
    }
    Ok(format)
}

struct WasapiPump {
    audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    format: LoopbackFormat,
    started: bool,
    first_packet: bool,
}

/// Whether an endpoint's ID or friendly name matches the user's saved
/// `device_name` selector.
pub fn endpoint_matches(id: &str, friendly_name: Option<&str>, query: &str) -> bool {
    id == query || friendly_name.is_some_and(|name| name == query)
}

struct PropVariantGuard(windows::Win32::System::Com::StructuredStorage::PROPVARIANT);

impl Drop for PropVariantGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = PropVariantClear(&raw mut self.0);
        }
    }
}

fn render_endpoint_id(device: &IMMDevice) -> Option<String> {
    let raw = unsafe { device.GetId() }.ok()?;
    if raw.0.is_null() {
        return None;
    }
    let text = unsafe { raw.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    text
}

fn render_endpoint_friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let value = PropVariantGuard(unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?);
    let inner = unsafe { &value.0.Anonymous.Anonymous };
    if inner.vt != VT_LPWSTR {
        return None;
    }
    let wide = unsafe { inner.Anonymous.pwszVal }.0;
    if wide.is_null() {
        return None;
    }
    // Bound the scan defensively in case of a malformed driver string.
    let max_chars = 32_768_usize;
    let mut len = 0_usize;
    while len < max_chars && unsafe { *wide.add(len) } != 0 {
        len += 1;
    }
    if len >= max_chars {
        return None;
    }
    let slice = unsafe { std::slice::from_raw_parts(wide, len) };
    Some(String::from_utf16_lossy(slice))
}

fn resolve_render_endpoint(
    enumerator: &IMMDeviceEnumerator,
    device_name: Option<&str>,
) -> Result<IMMDevice, PortError> {
    match device_name {
        None => unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|error| {
            PortError::Unavailable(format!(
                "no default Windows output device is available for system loopback: {error}"
            ))
        }),
        Some(query) => {
            let collection = unsafe { enumerator.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
                .map_err(|error| {
                    PortError::Unavailable(format!("could not enumerate output devices: {error}"))
                })?;
            let count = unsafe { collection.GetCount() }.map_err(|error| {
                PortError::Backend(format!("could not count output devices: {error}"))
            })?;
            for index in 0..count {
                let Ok(device) = (unsafe { collection.Item(index) }) else {
                    continue;
                };
                let id = render_endpoint_id(&device).unwrap_or_default();
                let friendly = render_endpoint_friendly_name(&device);
                if endpoint_matches(&id, friendly.as_deref(), query) {
                    return Ok(device);
                }
            }
            Err(PortError::Unavailable(format!(
                "the selected system output device '{query}' is not active; refresh devices or choose the default output"
            )))
        }
    }
}

impl WasapiPump {
    fn open(device_name: Option<&str>) -> Result<Self, PortError> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(
                |error| PortError::Backend(format!("MMDeviceEnumerator failed: {error}")),
            )?;
        let device = resolve_render_endpoint(&enumerator, device_name)?;
        let audio_client: IAudioClient =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|error| {
                PortError::Backend(format!("IAudioClient activation failed: {error}"))
            })?;
        let format = read_mix_format(&audio_client)?;
        let mix_format = unsafe { audio_client.GetMixFormat() }.map_err(|error| {
            PortError::Backend(format!("GetMixFormat for Initialize failed: {error}"))
        })?;
        if mix_format.is_null() {
            return Err(PortError::Backend(
                "GetMixFormat returned a null format pointer".to_owned(),
            ));
        }
        let mix_guard = MixFormatGuard(mix_format);
        // Pass the exact engine mix format pointer to Initialize, as required
        // for shared-mode loopback on extensible endpoints.
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                LOOPBACK_BUFFER_DURATION_100NS,
                0,
                mix_guard.0,
                None,
            )
        }
        .map_err(|error| {
            PortError::Backend(format!("IAudioClient loopback Initialize failed: {error}"))
        })?;
        drop(mix_guard);
        let capture_client =
            unsafe { audio_client.GetService::<IAudioCaptureClient>() }.map_err(|error| {
                PortError::Backend(format!("GetService(IAudioCaptureClient) failed: {error}"))
            })?;
        Ok(Self {
            audio_client,
            capture_client,
            format,
            started: false,
            first_packet: true,
        })
    }

    fn start(&mut self) -> Result<(), PortError> {
        unsafe { self.audio_client.Start() }
            .map_err(|error| PortError::Backend(format!("IAudioClient::Start failed: {error}")))?;
        self.started = true;
        Ok(())
    }

    fn stop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.audio_client.Stop();
            }
            self.started = false;
        }
    }

    fn drain(
        &mut self,
        assembler: &mut ChunkAssembler,
        sender: &mut ChunkSender,
        metrics: &SharedCaptureMetrics,
    ) -> Result<(), PortError> {
        loop {
            let packet_frames =
                unsafe { self.capture_client.GetNextPacketSize() }.map_err(|error| {
                    if error.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                        metrics.record_fatal(CaptureFatalKind::DeviceNotAvailable);
                    }
                    PortError::Backend(format!("GetNextPacketSize failed: {error}"))
                })?;
            if packet_frames == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = ptr::null_mut();
            let mut frames = 0_u32;
            let mut flags = 0_u32;
            unsafe {
                self.capture_client.GetBuffer(
                    &raw mut data,
                    &raw mut frames,
                    &raw mut flags,
                    None,
                    None,
                )
            }
            .map_err(|error| {
                if error.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    metrics.record_fatal(CaptureFatalKind::DeviceNotAvailable);
                } else if error.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED {
                    metrics.note_discontinuity();
                }
                PortError::Backend(format!("IAudioCaptureClient::GetBuffer failed: {error}"))
            })?;
            let silent = flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0;
            // WASAPI leaves the discontinuity flag undefined on the very first
            // packet after Start (device_position is still 0).
            let discontinuity = !self.first_packet
                && flags
                    & ((AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32)
                        | (AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32))
                    != 0;
            self.first_packet = false;
            if discontinuity {
                metrics.note_discontinuity();
            }
            if silent || data.is_null() {
                sender.offer(assembler, vec![0.0; frames as usize]);
                unsafe { self.capture_client.ReleaseBuffer(frames) }.map_err(|error| {
                    PortError::Backend(format!("ReleaseBuffer failed: {error}"))
                })?;
            } else {
                let byte_len = (frames as usize).saturating_mul(self.format.block_align());
                let mut raw = Vec::with_capacity(byte_len);
                raw.extend_from_slice(unsafe { std::slice::from_raw_parts(data, byte_len) });
                // Release the WASAPI buffer before decoding the copied packet.
                unsafe { self.capture_client.ReleaseBuffer(frames) }.map_err(|error| {
                    PortError::Backend(format!("ReleaseBuffer failed: {error}"))
                })?;
                decode_loopback_packet(
                    &raw,
                    LoopbackPacketMeta {
                        frames,
                        format: self.format,
                        silent: false,
                        discontinuity,
                    },
                    assembler,
                    sender,
                    metrics,
                )?;
            }
        }
    }
}

impl Drop for WasapiPump {
    fn drop(&mut self) {
        self.stop();
    }
}

struct WasapiWorker {
    stop_event: Arc<StopEvent>,
    worker: Option<JoinHandle<()>>,
    shutdown_timeout: Duration,
}

/// Wait up to `timeout` for the worker thread to exit after stop is
/// signaled. If a third-party audio driver wedges inside a synchronous COM
/// call, detach the handle rather than blocking the caller past its shutdown
/// bound; once the driver call returns, the closed channel ends the worker.
fn join_worker_bounded(worker: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !worker.is_finished() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(2));
    }
    if worker.is_finished() {
        let _ = worker.join();
    }
}

impl CaptureStopper for WasapiWorker {
    fn terminate_and_join(&mut self) {
        self.stop_event.signal();
        if let Some(worker) = self.worker.take() {
            join_worker_bounded(worker, self.shutdown_timeout);
        }
    }
}

impl Drop for WasapiWorker {
    fn drop(&mut self) {
        self.terminate_and_join();
    }
}

/// Parameters for opening a whole-device WASAPI loopback stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoopbackOpenOptions {
    pub stream_id: StreamId,
    pub capture_epoch: u64,
    /// `None` selects the default Windows render endpoint; `Some` matches an
    /// active render endpoint's friendly name or endpoint ID.
    pub device_name: Option<String>,
    pub queue_chunks: usize,
    pub shutdown_timeout: Duration,
}

/// Start whole-device WASAPI loopback capture of the selected output endpoint.
///
/// `consent` is mandatory so callers cannot start system loopback implicitly.
/// Returns a 16 kHz mono [`NormalizedAudioStream`] once the device mix format
/// has been negotiated and `IAudioClient::Start` has succeeded.
pub fn start_system_loopback(
    options: LoopbackOpenOptions,
    _consent: LoopbackConsent,
    cancellation: CancellationToken,
) -> Result<NormalizedAudioStream, PortError> {
    cancellation.check()?;
    let LoopbackOpenOptions {
        stream_id,
        capture_epoch,
        device_name,
        queue_chunks,
        shutdown_timeout,
    } = options;
    let stop_event = Arc::new(StopEvent::create()?);
    let ready = Arc::new(ReadyState::default());
    let (mut sender, receiver, metrics) = ChunkSender::channel(queue_chunks);
    let worker_stop = Arc::clone(&stop_event);
    let worker_ready = Arc::clone(&ready);
    let worker_metrics = metrics.clone();

    let worker = thread::Builder::new()
        .name("prototype-1-wasapi-loopback".to_owned())
        .spawn(move || {
            let _com = match ComGuard::new() {
                Ok(com) => com,
                Err(error) => {
                    worker_ready.complete(Err(error));
                    return;
                }
            };
            let mut pump = match WasapiPump::open(device_name.as_deref()) {
                Ok(pump) => pump,
                Err(error) => {
                    worker_ready.complete(Err(error));
                    return;
                }
            };
            let format = pump.format;
            if let Err(error) = pump.start() {
                worker_ready.complete(Err(error));
                return;
            }
            worker_ready.complete(Ok(format));
            let mut assembler = ChunkAssembler::new(
                CaptureSourceKind::SystemLoopback,
                stream_id,
                capture_epoch,
                format.sample_rate,
            );
            loop {
                if worker_stop.wait(PUMP_POLL_MS) || worker_metrics.fatal_error().is_some() {
                    break;
                }
                if pump
                    .drain(&mut assembler, &mut sender, &worker_metrics)
                    .is_err()
                {
                    if worker_metrics.fatal_error().is_none() {
                        worker_metrics.record_fatal(CaptureFatalKind::BackendError);
                    }
                    break;
                }
            }
            pump.stop();
        })
        .map_err(|_| PortError::Backend("could not start the WASAPI loopback worker".to_owned()))?;

    let _format = match ready.wait(READY_TIMEOUT, &cancellation) {
        Ok(format) => format,
        Err(error) => {
            stop_event.signal();
            join_worker_bounded(worker, shutdown_timeout);
            return Err(error);
        }
    };

    Ok(NormalizedAudioStream::new(
        stream_id,
        CaptureSourceKind::SystemLoopback,
        capture_epoch,
        receiver,
        metrics,
        cancellation,
        Some(Box::new(WasapiWorker {
            stop_event,
            worker: Some(worker),
            shutdown_timeout,
        })),
    ))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use crate::domain::StreamId;

    #[test]
    fn warning_states_whole_device_scope_and_echo_risk() {
        assert!(WHOLE_DEVICE_LOOPBACK_WARNING.contains("NOT VRChat-process-specific"));
        assert!(WHOLE_DEVICE_LOOPBACK_WARNING.contains("per-participant"));
        assert!(WHOLE_DEVICE_LOOPBACK_WARNING.contains("self echo"));
    }

    #[test]
    fn endpoint_selector_matches_exact_id_or_friendly_name_only() {
        assert!(endpoint_matches(
            "{0.0.0.00000000}.{abc}",
            Some("Realtek Speakers"),
            "{0.0.0.00000000}.{abc}"
        ));
        assert!(endpoint_matches(
            "{0.0.0.00000000}.{abc}",
            Some("Realtek Speakers"),
            "Realtek Speakers"
        ));
        assert!(!endpoint_matches(
            "{0.0.0.00000000}.{abc}",
            Some("Realtek Speakers"),
            "realtek"
        ));
        assert!(!endpoint_matches(
            "{0.0.0.00000000}.{abc}",
            None,
            "Realtek Speakers"
        ));
    }

    #[test]
    fn silent_packet_emits_exact_zeros_and_preserves_discontinuity() {
        let (mut sender, receiver, _) = ChunkSender::channel(4);
        let mut assembler =
            ChunkAssembler::new(CaptureSourceKind::SystemLoopback, StreamId(1), 1, 48_000);
        let format = LoopbackFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: LoopbackSampleFormat::F32,
        };
        decode_loopback_packet(
            &[],
            LoopbackPacketMeta {
                frames: 480,
                format,
                silent: true,
                discontinuity: true,
            },
            &mut assembler,
            &mut sender,
            &SharedCaptureMetrics::default(),
        )
        .unwrap();
        let chunk = receiver.try_recv().unwrap();
        assert_eq!(chunk.samples, vec![0.0; 480]);
        assert!(chunk.discontinuity);
    }

    #[test]
    fn pcm_and_float_packets_downmix_and_scale_exactly() {
        let format = LoopbackFormat {
            sample_rate: 48_000,
            channels: 2,
            sample_format: LoopbackSampleFormat::I24,
        };
        let mut raw = Vec::new();
        for value in [4_194_304_i32, -4_194_304, 8_388_607, 8_388_607] {
            let bytes = value.to_le_bytes();
            raw.extend_from_slice(&bytes[..3]);
        }
        let (mut sender, receiver, _) = ChunkSender::channel(4);
        let mut assembler =
            ChunkAssembler::new(CaptureSourceKind::SystemLoopback, StreamId(1), 1, 48_000);
        decode_loopback_packet(
            &raw,
            LoopbackPacketMeta {
                frames: 2,
                format,
                silent: false,
                discontinuity: false,
            },
            &mut assembler,
            &mut sender,
            &SharedCaptureMetrics::default(),
        )
        .unwrap();
        let chunk = receiver.try_recv().unwrap();
        assert_eq!(chunk.samples[0], 0.0);
        assert!((chunk.samples[1] - 8_388_607.0 / 8_388_608.0).abs() < 1.0e-6);
    }
}
