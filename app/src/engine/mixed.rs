use super::asio::{AsioDevice, Use};
use super::bridge::{self, Timing};
use super::wasapi::{InputSetup, InputSink, OutputSetup, WasapiStream};
use super::{AudioRuntime, DeviceInfo};
use crate::settings::AudioConfig;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

fn has_active_inputs(active: &[u32]) -> bool {
    !active.is_empty()
}

pub(super) fn lost_flag(reset: bool, failed: &AtomicBool) -> bool {
    reset || failed.swap(false, Ordering::Relaxed)
}

/// Applies a driver-reported latency change to the bridge's input or output side.
fn apply_driver_latency(timing: &Timing, info: &DeviceInfo, asio_input: bool, updated: Option<(u32, u32)>) {
    let Some((input, output)) = updated else {
        return;
    };
    if asio_input {
        let samples = if has_active_inputs(&info.active_ins) { input } else { 0 };
        timing.set_input(std::time::Duration::from_secs_f64(samples as f64 / timing.input_rate));
    } else {
        timing.set_output(std::time::Duration::from_secs_f64(output as f64 / info.sample_rate));
    }
}

pub struct MixedDevice {
    pub asio: AsioDevice,
    windows: Option<WasapiStream>,
    pub(super) failed: Arc<AtomicBool>,
    asio_input: bool,
}

impl MixedDevice {
    pub fn open(cfg: &AudioConfig, hwnd: isize, runtime: Arc<Mutex<AudioRuntime>>) -> Result<(Self, DeviceInfo), String> {
        // The Windows side uses the low-latency IAudioClient3 stream when possible; if it can't
        // start, retry the whole mixed route with cpal's shared-mode fallback.
        match Self::open_with(cfg, hwnd, runtime.clone(), true) {
            Ok(v) => Ok(v),
            Err(_) => Self::open_with(cfg, hwnd, runtime, false),
        }
    }

    fn open_with(cfg: &AudioConfig, hwnd: isize, runtime: Arc<Mutex<AudioRuntime>>, allow_ll: bool) -> Result<(Self, DeviceInfo), String> {
        let asio_input = cfg.input_asio();
        let usage = if asio_input { Use::Capture } else { Use::Playback };
        let (mut asio, mut info) = AsioDevice::open(cfg, usage, hwnd, runtime.clone())?;
        let failed = Arc::new(AtomicBool::new(false));
        let windows = if asio_input {
            let mut output = OutputSetup::probe_with(cfg, Some(info.sample_rate), allow_ll)?;
            let timing = Timing::new(
                info.sample_rate,
                if info.active_ins.is_empty() { 0 } else { info.in_latency },
                output.info.sample_rate, output.info.out_latency,
            );
            let (writer, reader) = bridge::connect(info.active_ins.len(), output.info.sample_rate, info.block.max(super::wasapi::SCRATCH), timing.clone());
            asio.capture_to(writer);
            output.info.in_names = info.in_names;
            output.info.active_ins = info.active_ins;
            let stream = output.build(runtime, None, Some(reader), failed.clone())?;
            output.info.name = format!("{} → {}", info.name, output.info.name);
            output.info.backend = "ASIO → WASAPI".into();
            output.info.rates = info.rates;
            output.info.blocks = info.blocks;
            output.info.preferred_block = info.preferred_block;
            output.info.low_latency_buffer = info.low_latency_buffer;
            output.info.mixed = Some(timing);
            info = output.info;
            Some(stream)
        } else {
            let mut input = InputSetup::probe_with(cfg, info.sample_rate as u32, true, allow_ll)?;
            let rate = input.as_ref().map_or(info.sample_rate, |i| i.rate());
            info.active_ins = input.as_ref().map_or_else(Vec::new, |i| i.active.clone());
            info.in_names = input.as_ref().map_or_else(Vec::new, |i| i.names());
            let timing = Timing::new(rate, 0, info.sample_rate, info.out_latency);
            let (writer, reader) = bridge::connect(info.active_ins.len(), info.sample_rate, info.block, timing.clone());
            asio.render_from(reader, info.active_ins.len());
            info.name = format!("{} → {}", input.as_ref().map_or("No input", |i| i.name.as_str()), info.name);
            info.backend = "WASAPI → ASIO".into();
            info.mixed = Some(timing.clone());
            if let Some(i) = input.as_mut() {
                if has_active_inputs(&i.active) {
                    Some(i.build(InputSink::Mixed(writer, i.active.clone(), timing), failed.clone())?)
                } else {
                    None
                }
            } else {
                None
            }
        };
        Ok((Self { asio, windows, failed, asio_input }, info))
    }

    #[mutants::skip]
    // Starts the live ASIO and WASAPI hardware streams.
    pub fn start(&mut self) -> Result<(), String> {
        if self.asio_input {
            self.asio.start()?;
        }
        if let Some(s) = &self.windows {
            s.play()?;
        }
        if !self.asio_input {
            self.asio.start()?;
        }
        Ok(())
    }

    #[mutants::skip]
    // Queries a live ASIO driver for latency changes; apply_driver_latency is tested directly.
    pub fn delay(&self, info: &DeviceInfo) -> Option<bridge::Delay> {
        let timing = info.mixed.as_ref()?;
        apply_driver_latency(timing, info, self.asio_input, self.asio.updated_latencies());
        Some(timing.delay())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use std::time::{Duration, Instant};

    #[test]
    fn an_input_route_is_built_only_when_at_least_one_channel_is_selected() {
        assert!(!has_active_inputs(&[]));
        assert!(has_active_inputs(&[0]));
        assert!(has_active_inputs(&[0, 1]));
    }

    #[test]
    fn a_mixed_route_failure_is_reported_and_consumed_once() {
        let failed = AtomicBool::new(false);
        assert!(!lost_flag(false, &failed));
        assert!(!failed.load(Ordering::Relaxed));

        failed.store(true, Ordering::Relaxed);
        assert!(lost_flag(false, &failed));
        assert!(!failed.load(Ordering::Relaxed));
        assert!(!lost_flag(false, &failed));

        assert!(lost_flag(true, &failed));
        failed.store(true, Ordering::Relaxed);
        // A pending reset reports first and leaves the failure flag for the next check.
        assert!(lost_flag(true, &failed));
        assert!(failed.load(Ordering::Relaxed));
        assert!(lost_flag(false, &failed));
        assert!(!failed.load(Ordering::Relaxed));
    }

    #[test]
    fn driver_latency_updates_use_the_selected_direction_and_rate() {
        let info = DeviceInfo { sample_rate: 48000.0, active_ins: vec![0, 1], ..Default::default() };
        let timing = Timing::new(48000.0, 0, 44100.0, 0);
        apply_driver_latency(&timing, &info, true, None);
        assert_eq!((timing.delay().input_ms, timing.delay().output_ms), (0.0, 0.0));

        // ASIO input: samples are at the ASIO input rate.
        apply_driver_latency(&timing, &info, true, Some((480, 960)));
        let d = timing.delay();
        assert!((d.input_ms - 10.0).abs() < 1e-9, "input was {}", d.input_ms);
        assert_eq!(d.output_ms, 0.0);

        // With no active input channels the ASIO input latency is treated as zero.
        let silent = DeviceInfo { sample_rate: 48000.0, active_ins: Vec::new(), ..Default::default() };
        let timing = Timing::new(48000.0, 0, 44100.0, 0);
        apply_driver_latency(&timing, &silent, true, Some((480, 960)));
        assert_eq!((timing.delay().input_ms, timing.delay().output_ms), (0.0, 0.0));

        // ASIO output: samples are at the output device's rate, not the input rate.
        let timing = Timing::new(44100.0, 0, 48000.0, 0);
        apply_driver_latency(&timing, &info, false, Some((480, 960)));
        let d = timing.delay();
        assert_eq!(d.input_ms, 0.0);
        assert!((d.output_ms - 20.0).abs() < 1e-9, "output was {}", d.output_ms);
    }

    #[test]
    #[ignore = "requires an ASIO capture device and WASAPI output"]
    fn live_asio_to_wasapi() {
        check_live_route(true);
    }

    #[test]
    #[ignore = "requires an accessible WASAPI capture device and ASIO output"]
    fn live_wasapi_to_asio() {
        check_live_route(false);
    }

    fn check_live_route(asio_input: bool) {
        static DRIVER: Mutex<()> = Mutex::new(());
        let _exclusive = DRIVER.lock().unwrap_or_else(|e| e.into_inner());
        let mut engine = Engine::new();
        let mut cfg = AudioConfig::default();
        let driver = std::env::var("MIXED_ASIO_DRIVER").unwrap_or_default();
        cfg.set_systems(asio_input, !asio_input);
        if asio_input {
            cfg.input_device = driver;
            cfg.device = std::env::var("MIXED_WINDOWS_OUTPUT").unwrap_or_default();
        } else {
            cfg.device = driver;
            cfg.input_device = std::env::var("MIXED_WINDOWS_INPUT").unwrap_or_default();
        }
        let info = engine.open(&cfg, 0).unwrap();
        let timing = info.mixed.unwrap();
        let before = engine.shared.callbacks.load(Ordering::Relaxed);
        engine.start().unwrap(); // The empty patch produces silence.
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && (timing.delay().bridge_ms == 0.0 || engine.shared.callbacks.load(Ordering::Relaxed) < before + 20) {
            std::thread::sleep(Duration::from_millis(20));
        }
        let delay = timing.delay();
        eprintln!("{} ({}) input {:.2} ms, bridge {:.2} ms, output {:.2} ms", info.name, info.backend, delay.input_ms, delay.bridge_ms, delay.output_ms);
        assert!(engine.shared.callbacks.load(Ordering::Relaxed) >= before + 20);
        assert!(delay.bridge_ms > 0.0 && delay.output_ms > 0.0);
        engine.close();
    }
}
