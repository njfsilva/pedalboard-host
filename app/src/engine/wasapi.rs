//! Windows Audio (WASAPI) endpoints for native and mixed-system routes.
//!
//! Low-latency shared mode (IAudioClient3, 3 ms class periods) is tried first for 32-bit float
//! mix formats. cpal's shared-mode streams remain the fallback for unsupported formats,
//! endpoints and older Windows builds.

use super::{bridge, rt, AudioRuntime, DeviceInfo};
use super::wasapi_ll as ll;
use crate::settings::AudioConfig;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{FromSample, SampleFormat, SizedSample};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(super) const SCRATCH: usize = 4096;
const COMMON_RATES: [u32; 8] = [22050, 32000, 44100, 48000, 88200, 96000, 176400, 192000];
/// Input device setting that turns audio input off.
pub const NO_INPUT: &str = "<none>";

fn host() -> cpal::Host {
    cpal::default_host()
}

pub fn output_names() -> Vec<String> {
    host().output_devices().map(|it| it.filter_map(|d| d.name().ok()).collect()).unwrap_or_default()
}

pub fn input_names() -> Vec<String> {
    host().input_devices().map(|it| it.filter_map(|d| d.name().ok()).collect()).unwrap_or_default()
}

fn find(input: bool, name: &str, exact: bool) -> Option<cpal::Device> {
    let h = host();
    if !name.is_empty() {
        let found = if input {
            h.input_devices().ok().and_then(|mut it| it.find(|d| d.name().is_ok_and(|n| n == name)))
        } else {
            h.output_devices().ok().and_then(|mut it| it.find(|d| d.name().is_ok_and(|n| n == name)))
        };
        if exact || found.is_some() {
            return found;
        }
    }
    if input {
        h.default_input_device()
    } else {
        h.default_output_device()
    }
}

pub(super) fn pick_channels(want: &[u32], total: usize) -> Vec<u32> {
    if want.is_empty() {
        return Vec::new();
    }
    let v: Vec<u32> = want.iter().copied().filter(|&c| (c as usize) < total).collect();
    if v.is_empty() {
        (0..total.min(2) as u32).collect()
    } else {
        v
    }
}

/// Whether input and output run at the same rate; otherwise the audio bridge converts between them.
fn same_rate(input: f64, output: f64) -> bool {
    (input - output).abs() < 0.5
}

fn input_config(d: &cpal::Device, sr: u32) -> Option<cpal::SupportedStreamConfig> {
    let def = d.default_input_config().ok()?;
    if def.sample_rate().0 == sr {
        return Some(def);
    }
    d.supported_input_configs()
        .ok()?
        .find(|c| c.min_sample_rate().0 <= sr && sr <= c.max_sample_rate().0)
        .map(|c| c.with_sample_rate(cpal::SampleRate(sr)))
}

pub(super) struct OutCb {
    runtime: Arc<Mutex<AudioRuntime>>,
    ring: Option<rtrb::Consumer<f32>>,
    mixed: Option<bridge::Reader>,
    in_width: usize,
    in_active: Vec<usize>,
    out_width: usize,
    out_active: Vec<usize>,
    scratch_in: Vec<Vec<f32>>,
    scratch_out: Vec<Vec<f32>>,
    in_ptrs: Vec<*const f32>,
    out_ptrs: Vec<*mut f32>,
}

// The pointers refer to the heap buffers inside `scratch_*`, which never move or resize.
unsafe impl Send for OutCb {}

impl OutCb {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        runtime: Arc<Mutex<AudioRuntime>>,
        ring: Option<rtrb::Consumer<f32>>,
        mixed: Option<bridge::Reader>,
        in_width: usize,
        in_active: Vec<u32>,
        out_width: usize,
        out_active: Vec<u32>,
    ) -> Self {
        let in_active: Vec<usize> = in_active.into_iter().map(|c| c as usize).collect();
        let out_active: Vec<usize> = out_active.into_iter().map(|c| c as usize).collect();
        let mut scratch_in = vec![vec![0f32; SCRATCH]; in_active.len()];
        let mut scratch_out = vec![vec![0f32; SCRATCH]; out_active.len()];
        for b in scratch_in.iter().chain(scratch_out.iter()) {
            rt::lock_slice(b);
        }
        let in_ptrs = scratch_in.iter_mut().map(|b| b.as_ptr()).collect();
        let out_ptrs = scratch_out.iter_mut().map(|b| b.as_mut_ptr()).collect();
        Self {
            runtime,
            ring,
            mixed,
            in_width,
            in_active,
            out_width: out_width.max(1),
            out_active,
            scratch_in,
            scratch_out,
            in_ptrs,
            out_ptrs,
        }
    }

    /// Renders one interleaved output callback of any supported sample type.
    pub(super) fn render_framed<T: SizedSample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        render_time: Instant,
        playback_delay: Option<Duration>,
        rate: f64,
    ) {
        let ow = self.out_width.max(1);
        let total = data.len() / ow;
        let callback_time = self.mixed.as_mut().map(|reader| {
            reader.observe_render_period(total);
            if let Some(delay) = playback_delay {
                reader.timing.set_output(delay);
            }
            render_time
        });
        data.fill(T::EQUILIBRIUM);
        if let Some(r) = self.ring.as_mut() {
            // Keep input close to real time: drop anything older than about one spare callback.
            let iw = self.in_width;
            let keep = (total + total.max(256)) * iw;
            let avail = r.slots();
            if avail > keep {
                if let Ok(c) = r.read_chunk((avail - keep) / iw * iw) {
                    c.commit_all();
                }
            }
        }
        let mut done = 0;
        while done < total {
            let n = (total - done).min(SCRATCH);
            if let (Some(reader), Some(start)) = (&mut self.mixed, callback_time) {
                reader.read(&mut self.scratch_in, n, start + Duration::from_secs_f64(done as f64 / rate));
            }
            if let Some(r) = self.ring.as_mut() {
                let iw = self.in_width;
                let have = (r.slots() / iw).min(n);
                if let Ok(c) = r.read_chunk(have * iw) {
                    let (a, b) = c.as_slices();
                    for (k, &ch) in self.in_active.iter().enumerate() {
                        let dst = &mut self.scratch_in[k];
                        for (f, d) in dst[..have].iter_mut().enumerate() {
                            let i = f * iw + ch;
                            *d = if i < a.len() { a[i] } else { b[i - a.len()] };
                        }
                    }
                    c.commit_all();
                }
                for d in &mut self.scratch_in {
                    d[have..n].fill(0.0);
                }
            }
            match self.runtime.try_lock() {
                Ok(mut rt) => unsafe { rt.process(&self.in_ptrs, &self.out_ptrs, n) },
                Err(_) => self.scratch_out.iter_mut().for_each(|b| b[..n].fill(0.0)),
            }
            for (k, &ch) in self.out_active.iter().enumerate() {
                for (f, &v) in self.scratch_out[k][..n].iter().enumerate() {
                    data[(done + f) * ow + ch] = T::from_sample(v);
                }
            }
            done += n;
        }
    }
}

fn push_input<T: SizedSample>(p: &mut rtrb::Producer<f32>, data: &[T], width: usize)
where
    f32: FromSample<T>,
{
    let n = data.len().min(p.slots()) / width * width;
    if let Ok(c) = p.write_chunk_uninit(n) {
        c.fill_from_iter(data[..n].iter().map(|&s| s.to_sample::<f32>()));
    }
}

fn build_output(dev: &cpal::Device, conf: &cpal::StreamConfig, fmt: SampleFormat, cb: OutCb, failed: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    fn go<T: SizedSample + FromSample<f32>>(dev: &cpal::Device, conf: &cpal::StreamConfig, mut cb: OutCb, failed: Arc<AtomicBool>) -> Result<cpal::Stream, cpal::BuildStreamError> {
        let rate = conf.sample_rate.0 as f64;
        dev.build_output_stream::<T, _, _>(conf, move |data, info| {
            rt::enter_audio_thread();
            let stamp = info.timestamp();
            let delay = stamp.playback.duration_since(&stamp.callback);
            cb.render_framed(data, Instant::now(), delay, rate);
        }, move |_| failed.store(true, Ordering::Relaxed), None)
    }
    match fmt {
        SampleFormat::F32 => go::<f32>(dev, conf, cb, failed),
        SampleFormat::I16 => go::<i16>(dev, conf, cb, failed),
        SampleFormat::I32 => go::<i32>(dev, conf, cb, failed),
        SampleFormat::U16 => go::<u16>(dev, conf, cb, failed),
        f => return Err(format!("The output uses an unsupported sample format ({f:?}).")),
    }
    .map_err(|e| e.to_string())
}

pub(super) enum InputSink {
    Native(rtrb::Producer<f32>),
    Mixed(bridge::Writer, Vec<u32>, Arc<bridge::Timing>),
}

impl InputSink {
    pub(super) fn set_latency(&self, delay: Duration) {
        if let InputSink::Mixed(_, _, timing) = self {
            timing.set_input(delay);
        }
    }

    /// Pushes interleaved input samples from any sample type. No allocation.
    pub(super) fn push_interleaved<T: SizedSample>(&mut self, data: &[T], width: usize, now: Instant)
    where
        f32: FromSample<T>,
    {
        if width == 0 {
            return;
        }
        match self {
            InputSink::Native(prod) => push_input(prod, data, width),
            InputSink::Mixed(writer, selected, _) => {
                writer.write(data.len() / width, now, |frame, ch| {
                    data[frame * width + selected[ch] as usize].to_sample::<f32>()
                });
            }
        }
    }
}

fn build_input(dev: &cpal::Device, conf: &cpal::StreamConfig, fmt: SampleFormat, sink: InputSink, failed: Arc<AtomicBool>) -> Result<cpal::Stream, String> {
    fn go<T: SizedSample>(dev: &cpal::Device, conf: &cpal::StreamConfig, mut sink: InputSink, failed: Arc<AtomicBool>) -> Result<cpal::Stream, cpal::BuildStreamError>
    where
        f32: FromSample<T>,
    {
        let width = conf.channels as usize;
        dev.build_input_stream::<T, _, _>(conf, move |data, info| {
            rt::enter_audio_thread();
            match &mut sink {
            InputSink::Native(prod) => push_input(prod, data, width),
            InputSink::Mixed(writer, selected, timing) => {
                let now = Instant::now();
                let stamp = info.timestamp();
                if let Some(delay) = stamp.callback.duration_since(&stamp.capture) {
                    timing.set_input(delay);
                }
                writer.write(data.len() / width, now, |frame, ch| data[frame * width + selected[ch] as usize].to_sample::<f32>());
            }
            }
        }, move |_| failed.store(true, Ordering::Relaxed), None)
    }
    match fmt {
        SampleFormat::F32 => go::<f32>(dev, conf, sink, failed),
        SampleFormat::I16 => go::<i16>(dev, conf, sink, failed),
        SampleFormat::I32 => go::<i32>(dev, conf, sink, failed),
        SampleFormat::U16 => go::<u16>(dev, conf, sink, failed),
        f => return Err(format!("The input uses an unsupported sample format ({f:?}).")),
    }.map_err(|e| e.to_string())
}

pub(super) enum WasapiStream {
    Cpal(cpal::Stream),
    Low(ll::LlStream),
}

impl WasapiStream {
    pub(super) fn play(&self) -> Result<(), String> {
        match self {
            WasapiStream::Cpal(s) => s.play().map_err(|e| e.to_string()),
            WasapiStream::Low(s) => s.play(),
        }
    }
}

pub struct CpalDevice {
    out_stream: WasapiStream,
    in_stream: Option<WasapiStream>,
    timing: Option<Arc<bridge::Timing>>,
    failed: Arc<AtomicBool>,
}

enum OutKind {
    Cpal { dev: cpal::Device, conf: cpal::StreamConfig, fmt: SampleFormat },
    Low(Option<ll::OutputPlan>),
}

pub(super) struct OutputSetup {
    kind: OutKind,
    pub info: DeviceInfo,
}

impl OutputSetup {
    pub(super) fn probe_with(cfg: &AudioConfig, capture_rate: Option<f64>, allow_ll: bool) -> Result<Self, String> {
        if allow_ll {
            if let Ok(ll::OutputProbe { plan, info }) = ll::probe_output(cfg, capture_rate.is_some()) {
                return Ok(Self { kind: OutKind::Low(Some(plan)), info });
            }
        }
        Self::probe_cpal(cfg, capture_rate)
    }

    fn probe_cpal(cfg: &AudioConfig, capture_rate: Option<f64>) -> Result<Self, String> {
        let mixed = capture_rate.is_some();
        let out_dev = find(false, &cfg.device, mixed).ok_or_else(|| format!("Windows audio output '{}' is unavailable.", cfg.device))?;
        let name = out_dev.name().unwrap_or_else(|_| "Output".into());
        let def = out_dev.default_output_config().map_err(|e| format!("{name}: {e}"))?;
        let ranges: Vec<cpal::SupportedStreamConfigRange> = out_dev.supported_output_configs().map(|r| r.collect()).unwrap_or_default();
        let fits = |r: u32| {
            ranges.iter().any(|c| c.channels() == def.channels() && c.sample_format() == def.sample_format() && c.min_sample_rate().0 <= r && r <= c.max_sample_rate().0)
        };
        let mut rates: Vec<f64> = COMMON_RATES.iter().copied().filter(|&r| fits(r)).map(|r| r as f64).collect();
        let def_rate = def.sample_rate().0;
        if !rates.contains(&(def_rate as f64)) {
            rates.push(def_rate as f64);
            rates.sort_by(f64::total_cmp);
        }
        let preferred = capture_rate.unwrap_or(cfg.sample_rate);
        let sr = if preferred > 0.0 && fits(preferred as u32) { preferred as u32 } else { def_rate };
        let fmt = def.sample_format();
        let out_width = def.channels() as usize;
        let (blocks, fixed_ok): (Vec<u32>, Box<dyn Fn(u32) -> bool>) = match *def.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => (
                [32u32, 64, 128, 256, 480, 512, 1024, 2048, 4096].into_iter().filter(|&b| b >= min && b <= max).collect(),
                Box::new(move |b| b >= min && b <= max),
            ),
            cpal::SupportedBufferSize::Unknown => (vec![64, 128, 256, 480, 512, 1024, 2048], Box::new(|_| true)),
        };
        // In a mixed route the buffer selector controls the ASIO driver.
        let fixed = !mixed && cfg.buffer_size > 0 && fixed_ok(cfg.buffer_size);
        let block = if fixed { cfg.buffer_size as usize } else { 1024 };

        let conf = cpal::StreamConfig {
            channels: def.channels(),
            sample_rate: cpal::SampleRate(sr),
            buffer_size: if fixed { cpal::BufferSize::Fixed(cfg.buffer_size) } else { cpal::BufferSize::Default },
        };
        let info = DeviceInfo {
            name, backend: "Windows Audio".into(), sample_rate: sr as f64, block,
            out_names: (1..=out_width).map(|i| format!("Output {i}")).collect(),
            active_outs: pick_channels(&cfg.output_channels, out_width),
            rates, blocks, in_latency: block as u32, out_latency: block as u32,
            ..Default::default()
        };
        Ok(Self {
            kind: OutKind::Cpal { dev: out_dev, conf, fmt },
            info,
        })
    }

    pub fn build(&mut self, runtime: Arc<Mutex<AudioRuntime>>, ring: Option<rtrb::Consumer<f32>>,
                 mixed: Option<bridge::Reader>, failed: Arc<AtomicBool>) -> Result<WasapiStream, String> {
        let info = &self.info;
        match &mut self.kind {
            OutKind::Low(plan) => {
                let plan = plan.take().ok_or_else(|| "The low-latency output was already started.".to_string())?;
                let channels = plan.channels();
                let in_w = info.in_names.len();
                let active_in = info.active_ins.clone();
                let active_out = info.active_outs.clone();
                let cb = OutCb::new(runtime, ring, mixed, in_w, active_in, channels, active_out);
                ll::start_output(plan, cb, failed).map(WasapiStream::Low)
            }
            OutKind::Cpal { dev, conf, fmt } => {
                let cb = OutCb::new(
                    runtime, ring, mixed,
                    info.in_names.len(), info.active_ins.clone(),
                    conf.channels as usize, info.active_outs.clone(),
                );
                build_output(dev, conf, *fmt, cb, failed).map(WasapiStream::Cpal)
            }
        }
    }
}

pub(super) struct InputSetup {
    pub name: String,
    pub active: Vec<u32>,
    kind: InKind,
    rate: f64,
    channels: usize,
    latency: Option<u32>,
}

enum InKind {
    Cpal { dev: cpal::Device, config: cpal::SupportedStreamConfig },
    Low(Option<ll::InputPlan>),
}

impl InputSetup {
    /// Finds the chosen input device and a stream format that works. If the device can't run at
    /// the output's rate, its own default format is used; the audio bridge converts between rates.
    pub(super) fn probe_with(cfg: &AudioConfig, rate: u32, exact: bool, allow_ll: bool) -> Result<Option<Self>, String> {
        if cfg.input_device == NO_INPUT {
            return Ok(None);
        }
        if allow_ll {
            if let Ok(ll::InputProbe { plan, info }) = ll::probe_input(cfg, exact) {
                return Ok(Some(Self {
                    name: info.name,
                    active: info.active,
                    kind: InKind::Low(Some(plan)),
                    rate: info.rate,
                    channels: info.channels,
                    latency: Some(info.latency_samples),
                }));
            }
        }
        let dev = find(true, &cfg.input_device, exact).ok_or_else(|| format!("Windows audio input '{}' is unavailable.", cfg.input_device))?;
        let name = dev.name().unwrap_or_else(|_| "Windows audio input".into());
        let config = input_config(&dev, rate)
            .or_else(|| dev.default_input_config().ok())
            .ok_or_else(|| format!("Could not open the input format for {name}."))?;
        let active = pick_channels(&cfg.input_channels, config.channels() as usize);
        let rate = config.sample_rate().0 as f64;
        let channels = config.channels() as usize;
        Ok(Some(Self {
            name,
            active,
            kind: InKind::Cpal { dev, config },
            rate,
            channels,
            latency: None,
        }))
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }

    pub fn names(&self) -> Vec<String> {
        (1..=self.channels).map(|i| format!("Input {i}")).collect()
    }

    pub fn latency_samples(&self) -> Option<u32> {
        self.latency
    }

    pub fn build(&mut self, sink: InputSink, failed: Arc<AtomicBool>) -> Result<WasapiStream, String> {
        match &mut self.kind {
            InKind::Low(plan) => {
                let plan = plan.take().ok_or_else(|| "The low-latency input was already started.".to_string())?;
                ll::start_input(plan, sink, failed).map(WasapiStream::Low)
            }
            InKind::Cpal { dev, config } => {
                build_input(dev, &config.config(), config.sample_format(), sink, failed).map(WasapiStream::Cpal)
            }
        }
    }
}

impl CpalDevice {
    pub fn open(cfg: &AudioConfig, runtime: Arc<Mutex<AudioRuntime>>) -> Result<(CpalDevice, DeviceInfo), String> {
        // Try the low-latency IAudioClient3 path first; if anything in it can't start, fall back
        // to the original cpal shared-mode streams so the device still works.
        match Self::open_with(cfg, runtime.clone(), true) {
            Ok(v) => Ok(v),
            Err(_) => Self::open_with(cfg, runtime, false),
        }
    }

    fn open_with(cfg: &AudioConfig, runtime: Arc<Mutex<AudioRuntime>>, allow_ll: bool) -> Result<(CpalDevice, DeviceInfo), String> {
        let mut output = OutputSetup::probe_with(cfg, None, allow_ll)?;
        let failed = Arc::new(AtomicBool::new(false));
        let mut in_stream = None;
        let mut ring = None;
        let mut mixed = None;
        let mut timing = None;
        if let Some(mut input) = InputSetup::probe_with(cfg, output.info.sample_rate as u32, true, allow_ll)? {
            output.info.in_names = input.names();
            output.info.active_ins = input.active.clone();
            if let Some(lat) = input.latency_samples() {
                output.info.in_latency = lat;
            }
            if !input.active.is_empty() {
                if same_rate(input.rate(), output.info.sample_rate) {
                    let (tx, rx) = rtrb::RingBuffer::new(output.info.in_names.len() * SCRATCH * 4);
                    let stream = input.build(InputSink::Native(tx), failed.clone())?;
                    in_stream = Some(stream);
                    ring = Some(rx);
                } else {
                    // The input runs at its own rate: resample and follow its clock through the bridge.
                    let t = bridge::Timing::new(input.rate(), 0, output.info.sample_rate, output.info.out_latency);
                    let (writer, reader) = bridge::connect(input.active.len(), output.info.sample_rate, output.info.block.max(SCRATCH), t.clone());
                    let stream = input.build(InputSink::Mixed(writer, input.active.clone(), t.clone()), failed.clone())?;
                    output.info.mixed = Some(t.clone());
                    in_stream = Some(stream);
                    mixed = Some(reader);
                    timing = Some(t);
                }
            }
        }
        if in_stream.is_none() {
            output.info.in_latency = 0;
        }
        let out_stream = output.build(runtime, ring, mixed, failed.clone())?;
        Ok((CpalDevice { out_stream, in_stream, timing, failed }, output.info))
    }

    pub fn delay(&self) -> Option<bridge::Delay> {
        self.timing.as_ref().map(|t| t.delay())
    }

    pub fn start(&mut self) -> Result<(), String> {
        if let Some(s) = &self.in_stream {
            s.play()?;
        }
        self.out_stream.play()
    }

    /// True once after the stream reports an error, so a restart is asked for only once per failure.
    pub fn failed(&self) -> bool {
        self.failed.swap(false, Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channel_choice_keeps_valid_indices_and_falls_back_to_the_first_pair() {
        assert!(pick_channels(&[], 8).is_empty());
        assert_eq!(pick_channels(&[0, 3], 4), vec![0, 3]);
        // Out-of-range choices fall back to the first two channels there are.
        assert_eq!(pick_channels(&[5, 9], 4), vec![0, 1]);
        assert_eq!(pick_channels(&[1], 1), vec![0]);
        assert!(pick_channels(&[1], 0).is_empty());
        // Nothing selected stays nothing selected even when channels exist.
        assert_eq!(pick_channels(&[0, 1], 8), vec![0, 1]);
    }

    #[test]
    fn rates_within_half_a_hertz_count_as_the_same_clock() {
        assert!(same_rate(44100.0, 44100.0));
        assert!(same_rate(44100.0, 44100.4));
        assert!(same_rate(44100.4, 44100.0));
        assert!(!same_rate(44100.0, 44100.5));
        assert!(!same_rate(44100.0, 48000.0));
    }

    #[test]
    fn input_capture_copies_whole_interleaved_frames_and_respects_free_space() {
        let (mut p, mut c) = rtrb::RingBuffer::<f32>::new(8);
        let input = [0.1f32, 0.2, 0.3, 0.4];
        push_input(&mut p, &input, 2);
        assert_eq!(p.slots(), 4);
        let chunk = c.read_chunk(4).unwrap();
        let (a, b) = chunk.as_slices();
        let got: Vec<f32> = a.iter().chain(b).copied().collect();
        assert_eq!(got, input.to_vec());
        chunk.commit_all();

        // Only whole frames are written: with 7 free slots and a 3-channel stream, 6 samples go in.
        let (mut p2, _c2) = rtrb::RingBuffer::<f32>::new(8);
        p2.push(0.0).unwrap();
        push_input(&mut p2, &[1.0; 12], 3);
        assert_eq!(p2.slots(), 1);
    }
}
