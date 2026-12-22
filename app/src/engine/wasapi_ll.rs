//! Low-latency Windows Audio (WASAPI shared mode) streams through IAudioClient3.
//!
//! Shared mode normally runs the audio engine in 10 ms periods. IAudioClient3 lets a host ask
//! for the endpoint's smallest supported engine period (typically 2.67-3 ms) without taking
//! the device exclusively. This module handles 32-bit float mix formats; anything else falls
//! back to cpal's shared-mode streams in `wasapi.rs`, so unsupported devices keep working.

use super::rt;
use super::wasapi::{pick_channels, InputSink, OutCb};
use crate::engine::DeviceInfo;
use crate::settings::AudioConfig;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::slice;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{Interface, GUID, PCWSTR};
use windows::Win32::Devices::Properties::DEVPKEY_Device_FriendlyName;
use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, AudioCategory_Media, AudioClientProperties, IAudioCaptureClient, IAudioClient,
    IAudioClient3, IAudioRenderClient, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMOPTIONS_RAW, DEVICE_STATE_ACTIVE,
};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_APARTMENTTHREADED, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForMultipleObjects, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE_TAG: u16 = 0xFFFE;

struct MixPtr(*mut windows::Win32::Media::Audio::WAVEFORMATEX);

impl Drop for MixPtr {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { CoTaskMemFree(Some(self.0 as *const c_void)) };
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MixInfo {
    pub channels: usize,
    pub rate: u32,
}

/// Reads a WAVEFORMATEX/WAVEFORMATEXTENSIBLE block and accepts 32-bit IEEE float only.
///
/// # Safety
/// `ptr` must point to at least 18 bytes, and to `18 + cbSize` bytes for extensible formats.
pub(super) unsafe fn parse_f32_format(ptr: *const windows::Win32::Media::Audio::WAVEFORMATEX) -> Option<MixInfo> {
    if ptr.is_null() {
        return None;
    }
    let base = ptr.read_unaligned();
    let channels = base.nChannels as usize;
    let rate = base.nSamplesPerSec;
    let bits = base.wBitsPerSample;
    let block_align = base.nBlockAlign as usize;
    if channels == 0 || rate == 0 || bits != 32 || block_align != channels * 4 {
        return None;
    }
    let is_float = match base.wFormatTag {
        WAVE_FORMAT_IEEE_FLOAT_TAG => true,
        WAVE_FORMAT_EXTENSIBLE_TAG => {
            if base.cbSize < 22 {
                false
            } else {
                let bytes = ptr as *const u8;
                // WAVEFORMATEXTENSIBLE packs: Format (18) + Samples (2) + ChannelMask (4) = 24.
                let sub = std::ptr::read_unaligned(bytes.add(24) as *const GUID);
                sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            }
        }
        _ => false,
    };
    is_float.then_some(MixInfo { channels, rate })
}

fn ensure_com() {
    thread_local! {
        static ONCE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    ONCE.with(|done| {
        if !done.get() {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            }
            done.set(true);
        }
    });
}

unsafe fn friendly_name(dev: &IMMDevice) -> Option<String> {
    let store = dev.OpenPropertyStore(STGM_READ).ok()?;
    let mut value = store
        .GetValue(&DEVPKEY_Device_FriendlyName as *const _ as *const PROPERTYKEY)
        .ok()?;
    let variant = value.as_raw().Anonymous.Anonymous;
    if variant.vt != VT_LPWSTR.0 {
        let _ = PropVariantClear(&mut value);
        return None;
    }
    let wide = *(&variant.Anonymous as *const _ as *const *const u16);
    if wide.is_null() {
        let _ = PropVariantClear(&mut value);
        return None;
    }
    let mut len = 0usize;
    while *wide.add(len) != 0 {
        len += 1;
    }
    let name = String::from_utf16_lossy(slice::from_raw_parts(wide, len));
    let _ = PropVariantClear(&mut value);
    Some(name)
}

fn find_endpoint(input: bool, selected: &str, exact: bool) -> Result<(IMMDevice, String), String> {
    ensure_com();
    let direction = if input { "input" } else { "output" };
    let flow = if input { eCapture } else { eRender };
    unsafe {
        let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("Could not enumerate Windows audio devices: {e}"))?;
        if !selected.is_empty() {
            let collection: IMMDeviceCollection = enumerator
                .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
                .map_err(|e| format!("Could not list Windows audio {direction} devices: {e}"))?;
            let count = collection.GetCount().unwrap_or(0);
            for i in 0..count {
                if let Ok(device) = collection.Item(i) {
                    let name = friendly_name(&device).unwrap_or_default();
                    if name == selected {
                        return Ok((device, name));
                    }
                }
            }
            if exact {
                return Err(format!("Windows audio {direction} '{selected}' is unavailable."));
            }
        }
        let device = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .map_err(|e| format!("Windows audio {direction} '{selected}' is unavailable ({e})."))?;
        let name = friendly_name(&device).unwrap_or_else(|| format!("Windows audio {direction}"));
        Ok((device, name))
    }
}

/// Picks an engine period for IAudioClient3. Zero asks for the endpoint's minimum period.
fn choose_period(requested: u32, min: u32, max: u32, fundamental: u32) -> u32 {
    if requested == 0 || min == 0 || max < min || fundamental == 0 {
        return min.max(1);
    }
    let step = fundamental.max(1);
    let top = (max / step) * step;
    let top = if top < min { min } else { top };
    let clamped = requested.clamp(min, top);
    let rounded = (clamped / step) * step;
    rounded.clamp(min, top)
}

fn supported_periods(min: u32, max: u32, fundamental: u32, chosen: u32, default: u32) -> Vec<u32> {
    let step = fundamental.max(1);
    let mut out = Vec::new();
    if max < min || min == 0 {
        out.push(chosen);
    } else {
        let count = ((max - min) / step).saturating_add(1);
        if count <= 32 {
            for k in 0..count {
                out.push(min.saturating_add(k.saturating_mul(step)));
            }
        } else {
            for i in 0..32u32 {
                let k = (i as u64 * (count as u64 - 1)) / 31;
                out.push(min.saturating_add((k as u32).saturating_mul(step)));
            }
        }
    }
    out.push(chosen);
    if default >= min && default <= max {
        out.push(default);
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn latency_from_client(client: &IAudioClient) -> Duration {
    let ticks = unsafe { client.GetStreamLatency() }.unwrap_or(0);
    Duration::from_nanos((ticks.max(0) as u64).saturating_mul(100))
}

fn latency_samples(duration: Duration, rate: f64) -> u32 {
    (duration.as_secs_f64() * rate.max(1.0)).ceil().clamp(0.0, u32::MAX as f64) as u32
}

struct Periods {
    default: u32,
    fundamental: u32,
    min: u32,
    max: u32,
}

unsafe fn set_client_properties(client: &IAudioClient3) {
    let props = AudioClientProperties {
        cbSize: std::mem::size_of::<AudioClientProperties>() as u32,
        bIsOffload: BOOL(0),
        eCategory: AudioCategory_Media,
        Options: AUDCLNT_STREAMOPTIONS_RAW,
    };
    let _ = client.SetClientProperties(&props);
}

unsafe fn engine_periods(client: &IAudioClient3, format: *const windows::Win32::Media::Audio::WAVEFORMATEX) -> Result<Periods, String> {
    let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
    client
        .GetSharedModeEnginePeriod(format, &mut default, &mut fundamental, &mut min, &mut max)
        .map_err(|e| format!("This endpoint does not expose low-latency shared mode: {e}"))?;
    if fundamental == 0 || min == 0 || max < min {
        return Err("The endpoint reported no usable low-latency engine periods.".into());
    }
    Ok(Periods { default, fundamental, min, max })
}

pub(super) struct OutputPlan {
    client: IAudioClient3,
    channels: usize,
    rate: f64,
    period: u32,
    buffer_frames: u32,
    latency: Duration,
}

// The COM pointers are only touched by the single worker thread after the plan moves there.
unsafe impl Send for OutputPlan {}

impl OutputPlan {
    pub(super) fn channels(&self) -> usize {
        self.channels
    }
}

pub(super) struct OutputProbe {
    pub plan: OutputPlan,
    pub info: DeviceInfo,
}

pub(super) fn probe_output(cfg: &AudioConfig, mixed: bool) -> Result<OutputProbe, String> {
    let exact = mixed;
    let (device, name) = find_endpoint(false, &cfg.device, exact)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("{name}: could not open the endpoint ({e})"))?;
    let client3: IAudioClient3 = client.cast().map_err(|e| format!("{name}: IAudioClient3 unavailable ({e})"))?;
    unsafe { set_client_properties(&client3) };
    let mix = MixPtr(unsafe { client.GetMixFormat() }.map_err(|e| format!("{name}: could not read the mix format ({e})"))?);
    let format = unsafe { parse_f32_format(mix.0) }.ok_or_else(|| format!("{name}: the shared-mode mix format is not 32-bit float"))?;
    if !mixed && cfg.sample_rate > 0.0 && (cfg.sample_rate - format.rate as f64).abs() >= 0.5 {
        return Err(format!("{name}: the requested rate differs from the endpoint mix rate"));
    }
    let periods = unsafe { engine_periods(&client3, mix.0) }?;
    let period = choose_period(cfg.buffer_size, periods.min, periods.max, periods.fundamental);
    unsafe {
        client3
            .InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, mix.0, None)
            .map_err(|e| format!("{name}: low-latency shared stream failed ({e})"))?;
    }
    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| format!("{name}: could not read the buffer size ({e})"))?;
    let latency = latency_from_client(&client);
    let blocks = supported_periods(periods.min, periods.max, periods.fundamental, period, periods.default);
    let info = DeviceInfo {
        name,
        backend: "Windows Audio".into(),
        sample_rate: format.rate as f64,
        block: period as usize,
        out_names: (1..=format.channels).map(|i| format!("Output {i}")).collect(),
        active_outs: pick_channels(&cfg.output_channels, format.channels),
        rates: vec![format.rate as f64],
        blocks,
        out_latency: latency_samples(latency, format.rate as f64).max(period),
        preferred_block: periods.default.max(periods.min),
        low_latency_buffer: cfg.buffer_size == 0 && period < periods.default,
        ..Default::default()
    };
    Ok(OutputProbe {
        plan: OutputPlan {
            client: client3,
            channels: format.channels,
            rate: format.rate as f64,
            period,
            buffer_frames,
            latency,
        },
        info,
    })
}

pub(super) struct InputPlan {
    client: IAudioClient3,
    channels: usize,
    buffer_frames: u32,
    latency: Duration,
}

unsafe impl Send for InputPlan {}

pub(super) struct InputProbeInfo {
    pub name: String,
    pub active: Vec<u32>,
    pub rate: f64,
    pub channels: usize,
    pub latency_samples: u32,
}

pub(super) struct InputProbe {
    pub plan: InputPlan,
    pub info: InputProbeInfo,
}

pub(super) fn probe_input(cfg: &AudioConfig, exact: bool) -> Result<InputProbe, String> {
    let (device, name) = find_endpoint(true, &cfg.input_device, exact)?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }
        .map_err(|e| format!("{name}: could not open the endpoint ({e})"))?;
    let client3: IAudioClient3 = client.cast().map_err(|e| format!("{name}: IAudioClient3 unavailable ({e})"))?;
    unsafe { set_client_properties(&client3) };
    let mix = MixPtr(unsafe { client.GetMixFormat() }.map_err(|e| format!("{name}: could not read the mix format ({e})"))?);
    let format = unsafe { parse_f32_format(mix.0) }.ok_or_else(|| format!("{name}: the shared-mode mix format is not 32-bit float"))?;
    let periods = unsafe { engine_periods(&client3, mix.0) }?;
    let period = choose_period(cfg.buffer_size, periods.min, periods.max, periods.fundamental);
    unsafe {
        client3
            .InitializeSharedAudioStream(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, period, mix.0, None)
            .map_err(|e| format!("{name}: low-latency shared stream failed ({e})"))?;
    }
    let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|e| format!("{name}: could not read the buffer size ({e})"))?;
    let latency = latency_from_client(&client);
    let active = pick_channels(&cfg.input_channels, format.channels);
    Ok(InputProbe {
        plan: InputPlan {
            client: client3,
            channels: format.channels,
            buffer_frames,
            latency,
        },
        info: InputProbeInfo {
            name,
            active,
            rate: format.rate as f64,
            channels: format.channels,
            latency_samples: latency_samples(latency, format.rate as f64).max(period),
        },
    })
}

struct Control {
    running: AtomicBool,
    stop: AtomicBool,
}

pub struct LlStream {
    control: Arc<Control>,
    wake: HANDLE,
    thread: Option<JoinHandle<()>>,
    failed: Arc<AtomicBool>,
}

unsafe impl Send for LlStream {}

impl LlStream {
    pub fn play(&self) -> Result<(), String> {
        if self.failed.load(Ordering::Acquire) {
            return Err("The Windows audio stream has stopped.".into());
        }
        self.control.running.store(true, Ordering::Release);
        unsafe { SetEvent(self.wake) }.map_err(|e| e.to_string())
    }
}

impl Drop for LlStream {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Release);
        self.control.running.store(false, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.wake);
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        unsafe {
            let _ = CloseHandle(self.wake);
        }
    }
}

fn create_wake() -> Result<HANDLE, String> {
    unsafe { CreateEventW(None, false, false, PCWSTR(null())) }.map_err(|e| format!("Could not create the audio wake event: {e}"))
}

fn finish_start(stream: LlStream, ready: mpsc::Receiver<Result<(), String>>) -> Result<LlStream, String> {
    match ready.recv() {
        Ok(Ok(())) => Ok(stream),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("The Windows audio stream stopped before it started.".into()),
    }
}

pub(super) fn start_output(plan: OutputPlan, cb: OutCb, failed: Arc<AtomicBool>) -> Result<LlStream, String> {
    let control = Arc::new(Control { running: AtomicBool::new(false), stop: AtomicBool::new(false) });
    let wake = create_wake()?;
    let (ready_tx, ready_rx) = mpsc::channel();
    let worker_control = control.clone();
    let worker_failed = failed.clone();
    let thread = match thread::Builder::new()
        .name("pedalhost-wasapi-out".into())
        .spawn(move || output_thread(plan, cb, worker_control, wake, worker_failed, ready_tx))
    {
        Ok(t) => t,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(wake);
            }
            return Err(format!("Could not start the Windows audio output thread: {e}"));
        }
    };
    let stream = LlStream { control, wake, thread: Some(thread), failed };
    finish_start(stream, ready_rx)
}

pub(super) fn start_input(plan: InputPlan, sink: InputSink, failed: Arc<AtomicBool>) -> Result<LlStream, String> {
    let control = Arc::new(Control { running: AtomicBool::new(false), stop: AtomicBool::new(false) });
    let wake = create_wake()?;
    let (ready_tx, ready_rx) = mpsc::channel();
    let worker_control = control.clone();
    let worker_failed = failed.clone();
    let thread = match thread::Builder::new()
        .name("pedalhost-wasapi-in".into())
        .spawn(move || input_thread(plan, sink, worker_control, wake, worker_failed, ready_tx))
    {
        Ok(t) => t,
        Err(e) => {
            unsafe {
                let _ = CloseHandle(wake);
            }
            return Err(format!("Could not start the Windows audio input thread: {e}"));
        }
    };
    let stream = LlStream { control, wake, thread: Some(thread), failed };
    finish_start(stream, ready_rx)
}

unsafe fn output_render_available(
    client: &IAudioClient3,
    render: &IAudioRenderClient,
    cb: &mut OutCb,
    channels: usize,
    rate: f64,
    period: u32,
    buffer_frames: u32,
    latency: Duration,
) -> windows::core::Result<()> {
    let padding = client.GetCurrentPadding()?;
    let available = buffer_frames.saturating_sub(padding);
    if available == 0 {
        return Ok(());
    }
    let ptr = render.GetBuffer(available)?;
    let mut done = 0u32;
    while done < available {
        let n = period.min(available - done);
        let samples = n as usize * channels;
        let data = slice::from_raw_parts_mut(ptr.add(done as usize * channels) as *mut f32, samples);
        cb.render_framed(data, Instant::now(), Some(latency), rate);
        done += n;
    }
    render.ReleaseBuffer(available, 0)
}

fn output_thread(
    plan: OutputPlan,
    mut cb: OutCb,
    control: Arc<Control>,
    wake: HANDLE,
    failed: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    rt::enter_audio_thread();
    let audio_event = match create_wake() {
        Ok(e) => e,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let setup = (|| -> Result<IAudioRenderClient, String> {
        unsafe { plan.client.SetEventHandle(audio_event) }.map_err(|e| format!("Could not attach the output event: {e}"))?;
        unsafe { plan.client.GetService::<IAudioRenderClient>() }.map_err(|e| format!("Could not open the render client: {e}"))
    })();
    let render = match setup {
        Ok(r) => {
            let _ = ready.send(Ok(()));
            r
        }
        Err(e) => {
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            let _ = ready.send(Err(e));
            return;
        }
    };
    let OutputPlan { client, channels, rate, period, buffer_frames, latency } = plan;
    let mut started = false;
    let handles = [audio_event, wake];
    loop {
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        let running = control.running.load(Ordering::Acquire);
        if running && !started {
            if unsafe { client.Start() }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
            started = true;
            if unsafe { output_render_available(&client, &render, &mut cb, channels, rate, period, buffer_frames, latency) }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
            continue;
        }
        if !running && started {
            unsafe {
                let _ = client.Stop();
                let _ = client.Reset();
            }
            started = false;
            continue;
        }
        if !running {
            unsafe {
                let _ = WaitForSingleObject(wake, 100);
            }
            continue;
        }
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 100) };
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        if !control.running.load(Ordering::Acquire) {
            continue;
        }
        if wait == WAIT_OBJECT_0 || wait == WAIT_TIMEOUT {
            if unsafe { output_render_available(&client, &render, &mut cb, channels, rate, period, buffer_frames, latency) }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
        } else if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            continue;
        } else {
            failed.store(true, Ordering::Release);
            break;
        }
    }
    if started {
        unsafe {
            let _ = client.Stop();
        }
    }
    unsafe {
        let _ = CloseHandle(audio_event);
    }
}

unsafe fn input_drain(
    capture: &IAudioCaptureClient,
    sink: &mut InputSink,
    channels: usize,
    silence: &[f32],
) -> windows::core::Result<()> {
    loop {
        let packet = capture.GetNextPacketSize()?;
        if packet == 0 {
            break;
        }
        let mut data: *mut u8 = null_mut();
        let mut frames = 0u32;
        let mut flags = 0u32;
        capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
        let len = frames as usize * channels;
        if frames > 0 {
            let now = Instant::now();
            if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 {
                if len <= silence.len() {
                    sink.push_interleaved(&silence[..len], channels, now);
                }
            } else if !data.is_null() {
                let samples = slice::from_raw_parts(data as *const f32, len);
                sink.push_interleaved(samples, channels, now);
            }
        }
        capture.ReleaseBuffer(frames)?;
    }
    Ok(())
}

fn input_thread(
    plan: InputPlan,
    mut sink: InputSink,
    control: Arc<Control>,
    wake: HANDLE,
    failed: Arc<AtomicBool>,
    ready: mpsc::Sender<Result<(), String>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    rt::enter_audio_thread();
    let audio_event = match create_wake() {
        Ok(e) => e,
        Err(e) => {
            let _ = ready.send(Err(e));
            return;
        }
    };
    let setup = (|| -> Result<IAudioCaptureClient, String> {
        unsafe { plan.client.SetEventHandle(audio_event) }.map_err(|e| format!("Could not attach the input event: {e}"))?;
        unsafe { plan.client.GetService::<IAudioCaptureClient>() }.map_err(|e| format!("Could not open the capture client: {e}"))
    })();
    let capture = match setup {
        Ok(c) => {
            let _ = ready.send(Ok(()));
            c
        }
        Err(e) => {
            unsafe {
                let _ = CloseHandle(audio_event);
            }
            let _ = ready.send(Err(e));
            return;
        }
    };
    let InputPlan { client, channels, buffer_frames, latency, .. } = plan;
    let silence = vec![0f32; buffer_frames as usize * channels];
    rt::lock_slice(&silence);
    sink.set_latency(latency);
    let mut started = false;
    let handles = [audio_event, wake];
    loop {
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        let running = control.running.load(Ordering::Acquire);
        if running && !started {
            if unsafe { client.Start() }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
            started = true;
            if unsafe { input_drain(&capture, &mut sink, channels, &silence) }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
            continue;
        }
        if !running && started {
            unsafe {
                let _ = client.Stop();
                let _ = client.Reset();
            }
            started = false;
            continue;
        }
        if !running {
            unsafe {
                let _ = WaitForSingleObject(wake, 100);
            }
            continue;
        }
        let wait = unsafe { WaitForMultipleObjects(&handles, false, 100) };
        if control.stop.load(Ordering::Acquire) {
            break;
        }
        if !control.running.load(Ordering::Acquire) {
            continue;
        }
        if wait == WAIT_OBJECT_0 || wait == WAIT_TIMEOUT {
            if unsafe { input_drain(&capture, &mut sink, channels, &silence) }.is_err() {
                failed.store(true, Ordering::Release);
                break;
            }
        } else if wait == WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
            continue;
        } else {
            failed.store(true, Ordering::Release);
            break;
        }
    }
    if started {
        unsafe {
            let _ = client.Stop();
        }
    }
    unsafe {
        let _ = CloseHandle(audio_event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};

    #[test]
    fn engine_period_choice_stays_inside_the_supported_grid() {
        // Typical low-latency shared endpoint at 48 kHz: min 3 ms, 1 ms grid, max 100 ms.
        assert_eq!(choose_period(0, 144, 4800, 48), 144);
        assert_eq!(choose_period(32, 144, 4800, 48), 144);
        assert_eq!(choose_period(512, 144, 4800, 48), 480);
        assert_eq!(choose_period(480, 144, 4800, 48), 480);
        assert_eq!(choose_period(9999, 144, 4800, 48), 4800);
        assert_eq!(choose_period(200, 144, 144, 48), 144);
    }

    #[test]
    fn period_lists_are_sorted_bounded_and_include_the_chosen_period() {
        let list = supported_periods(144, 4800, 48, 288, 480);
        assert!(list.windows(2).all(|w| w[0] < w[1]));
        assert!(list.len() <= 34);
        assert!(list.contains(&144) && list.contains(&4800));
        assert!(list.contains(&288) && list.contains(&480));
        let small = supported_periods(144, 432, 48, 144, 144);
        assert_eq!(small, vec![144, 192, 240, 288, 336, 384, 432]);
    }

    #[test]
    fn only_float32_mix_formats_are_accepted() {
        let mut f = WAVEFORMATEX::default();
        f.wFormatTag = 3;
        f.nChannels = 2;
        f.nSamplesPerSec = 48000;
        f.wBitsPerSample = 32;
        f.nBlockAlign = 8;
        assert_eq!(unsafe { parse_f32_format(&f) }, Some(MixInfo { channels: 2, rate: 48000 }));

        let mut pcm = f;
        pcm.wFormatTag = 1;
        assert_eq!(unsafe { parse_f32_format(&pcm) }, None);
        let mut mono16 = f;
        mono16.nBlockAlign = 2;
        assert_eq!(unsafe { parse_f32_format(&mono16) }, None);

        let mut ext = WAVEFORMATEXTENSIBLE::default();
        ext.Format = f;
        ext.Format.wFormatTag = 0xFFFE;
        ext.Format.cbSize = 22;
        ext.SubFormat = KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        assert_eq!(unsafe { parse_f32_format(&ext.Format) }, Some(MixInfo { channels: 2, rate: 48000 }));
        ext.SubFormat = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
        assert_eq!(unsafe { parse_f32_format(&ext.Format) }, None);
        assert_eq!(unsafe { parse_f32_format(null()) }, None);
    }

    #[test]
    #[ignore = "requires Windows audio endpoints"]
    fn live_probe_reports_periods_for_every_output() {
        use crate::settings::AudioConfig;
        for name in super::super::wasapi::output_names() {
            let mut cfg = AudioConfig::default();
            cfg.device = name.clone();
            match probe_output(&cfg, false) {
                Ok(p) => eprintln!(
                    "{}: block {} preferred {} low={} latency {:.2}ms",
                    name, p.info.block, p.info.preferred_block, p.info.low_latency_buffer,
                    p.info.out_latency as f64 * 1000.0 / p.info.sample_rate
                ),
                Err(e) => eprintln!("{name}: low-latency unavailable ({e})"),
            }
        }
    }

    #[test]
    #[ignore = "requires a Windows audio output endpoint"]
    fn live_low_latency_output_opens_runs_silence_and_reports_device_latency() {
        use crate::engine::Engine;
        use crate::settings::AudioConfig;
        let mut cfg = AudioConfig::default();
        cfg.input_device = super::super::wasapi::NO_INPUT.into();
        let mut engine = Engine::new();
        let info = engine.open(&cfg, 0).expect("open default Windows audio output");
        assert_eq!(info.backend, "Windows Audio");
        assert!(info.sample_rate > 0.0 && info.block > 0);
        assert!(info.out_latency > 0, "the endpoint should report stream latency");
        eprintln!(
            "low-latency Windows Audio output: {} Hz, block {} samples, device period {}, latency {} samples ({:.2} ms), low-latency={}",
            info.sample_rate, info.block, info.preferred_block, info.out_latency,
            info.out_latency as f64 * 1000.0 / info.sample_rate, info.low_latency_buffer
        );
        if info.low_latency_buffer {
            assert!(info.block < info.preferred_block as usize, "low-latency buffer should be below the default period");
        }
        engine.start().expect("start Windows audio output");
        let before = engine.shared.callbacks.load(Ordering::Relaxed);
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && engine.shared.callbacks.load(Ordering::Relaxed) < before + 20 {
            std::thread::sleep(Duration::from_millis(10));
        }
        let got = engine.shared.callbacks.load(Ordering::Relaxed);
        let failed = engine.device_lost();
        engine.close();
        assert!(got >= before + 20, "only {got} callbacks arrived");
        assert!(!failed, "the stream reported a device error");
    }

    #[test]
    fn latency_conversion_rounds_up_to_whole_samples() {
        assert_eq!(latency_samples(Duration::from_micros(3000), 48000.0), 144);
        assert_eq!(latency_samples(Duration::from_nanos(1), 48000.0), 1);
        assert_eq!(latency_samples(Duration::ZERO, 48000.0), 0);
    }
}
