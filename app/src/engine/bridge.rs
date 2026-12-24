//! Transfers selected input channels to an independently clocked output device.
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Timing {
    input_us: AtomicU64,
    bridge_us: AtomicU64,
    output_us: AtomicU64,
    pub input_rate: f64,
}

#[derive(Clone, Copy, Default)]
pub struct Delay {
    pub input_ms: f64,
    pub bridge_ms: f64,
    pub output_ms: f64,
}

impl Delay {
    pub fn total_ms(self, plugins_ms: f64) -> f64 {
        self.input_ms + self.bridge_ms + self.output_ms + plugins_ms
    }
}

impl Timing {
    pub fn new(input_rate: f64, input_samples: u32, output_rate: f64, output_samples: u32) -> Arc<Self> {
        Arc::new(Self {
            input_us: AtomicU64::new((1e6 * input_samples as f64 / input_rate).round() as u64),
            output_us: AtomicU64::new((1e6 * output_samples as f64 / output_rate).round() as u64),
            bridge_us: AtomicU64::new(0),
            input_rate,
        })
    }

    pub fn set_input(&self, duration: Duration) {
        self.input_us.store(duration.as_micros() as u64, Relaxed);
    }

    pub fn set_output(&self, duration: Duration) {
        self.output_us.store(duration.as_micros() as u64, Relaxed);
    }

    pub fn delay(&self) -> Delay {
        Delay {
            input_ms: self.input_us.load(Relaxed) as f64 / 1000.0,
            bridge_ms: self.bridge_us.load(Relaxed) as f64 / 1000.0,
            output_ms: self.output_us.load(Relaxed) as f64 / 1000.0,
        }
    }
}

#[derive(Clone, Copy)]
struct Packet {
    first: u64,
    frames: usize,
    received: Instant,
}

pub struct Writer {
    samples: rtrb::Producer<f32>,
    packets: rtrb::Producer<Packet>,
    channels: usize,
    written: u64,
    dropped: bool,
    resume_at: Arc<AtomicU64>,
}

pub struct Reader {
    samples: rtrb::Consumer<f32>,
    packets: rtrb::Consumer<Packet>,
    pub timing: Arc<Timing>,
    channels: usize,
    capacity: usize,
    ratio: f64,
    consumed: u64,
    packet: Option<Packet>,
    phase: f64,
    correction: f64,
    primed: bool,
    render_period: usize,
    capture_period: usize,
    resume_at: Arc<AtomicU64>,
    fade: Fade,
}

// Smooth transitions to silence or to a new position after a real interruption.
// Keep the fade across callbacks, including callbacks shorter than the fade itself.
struct Fade {
    last: Vec<f32>,
    from: Vec<f32>,
    length: usize,
    left: usize,
}

impl Fade {
    fn begin(&mut self) {
        self.from.copy_from_slice(&self.last);
        self.left = self.length;
    }

    fn apply(&mut self, dst: &mut [Vec<f32>], start: usize, end: usize) {
        if start == end {
            return;
        }
        let count = self.left.min(end - start);
        for (ch, channel) in dst.iter_mut().enumerate() {
            for (i, sample) in channel[start..start + count].iter_mut().enumerate() {
                let old = (self.left - i - 1) as f32 / self.length as f32;
                *sample += old * (self.from[ch] - *sample);
            }
            self.last[ch] = channel[end - 1];
        }
        self.left -= count;
    }
}

pub fn connect(channels: usize, output_rate: f64, block: usize, timing: Arc<Timing>) -> (Writer, Reader) {
    let ratio = timing.input_rate / output_rate;
    let capacity = 16384.max(block.saturating_mul(4)).max((block as f64 * ratio * 4.0).ceil() as usize);
    let (tx, rx) = rtrb::RingBuffer::new(capacity * channels.max(1));
    // At worst the producer delivers one frame per packet.
    let (ptx, prx) = rtrb::RingBuffer::new(capacity);
    let resume_at = Arc::new(AtomicU64::new(0));
    (
        Writer { samples: tx, packets: ptx, channels, written: 0, dropped: false, resume_at: resume_at.clone() },
        Reader {
            samples: rx, packets: prx, timing, channels, capacity, ratio,
            consumed: 0, packet: None, phase: 0.0, correction: 0.0, primed: false,
            capture_period: 0, render_period: 0, resume_at,
            fade: Fade {
                last: vec![0.0; channels],
                from: vec![0.0; channels],
                length: (output_rate * 0.002).round().max(1.0) as usize,
                left: 0,
            },
        },
    )
}

impl Writer {
    /// Publish the timestamp before the corresponding complete, interleaved frames.
    pub fn write(&mut self, frames: usize, received: Instant, mut sample: impl FnMut(usize, usize) -> f32) {
        if self.channels == 0 || frames == 0 {
            return;
        }
        let count = frames.min(self.samples.slots() / self.channels);
        if count == 0 || self.packets.push(Packet { first: self.written, frames: count, received }).is_err() {
            self.dropped = true;
            return;
        }
        let width = self.channels;
        if let Ok(chunk) = self.samples.write_chunk_uninit(count * width) {
            if self.dropped {
                self.resume_at.store(self.written, Release);
            }
            self.dropped = count < frames;
            chunk.fill_from_iter((0..count * width).map(|i| sample(i / width, i % width)));
            self.written += count as u64;
        }
    }
}

impl Reader {
    pub fn observe_render_period(&mut self, frames: usize) -> usize {
        let needed = (frames as f64 * self.ratio).ceil() as usize;
        self.render_period = self.render_period.max(needed);
        needed
    }

    fn locate_packet(&mut self) {
        while self.packets.peek().is_ok_and(|p| p.first <= self.consumed) {
            let packet = self.packets.pop().unwrap();
            self.capture_period = self.capture_period.max(packet.frames);
            self.packet = Some(packet);
        }
    }

    /// Output drives the graph. Interpolate at the negotiated rate ratio and gently
    /// correct clock drift using the average queue depth. All storage is preallocated.
    pub fn read(&mut self, dst: &mut [Vec<f32>], n: usize, render_time: Instant) {
        if self.channels == 0 || n == 0 {
            return;
        }
        for channel in dst.iter_mut() {
            channel[..n].fill(0.0);
        }
        let mut available = self.samples.slots() / self.channels;
        self.locate_packet();
        // WASAPI can request its entire device buffer before capture has started.
        // Size the reserve from callbacks that actually transfer audio.
        if self.packet.is_none() {
            self.render_period = 0;
            return;
        }
        let needed = self.observe_render_period(n);
        // Queue target = this callback's needed frames + one capture period + jitter margin.
        // `needed` already covers the render callback itself, so adding render_period to the
        // reserve would double-count it (badly so when ASIO capture is much shorter than a
        // 10 ms shared-mode render period).
        // The jitter margin is 1.5 ms at 3 ms periods, capped at 3 ms for 10 ms endpoints,
        // and never below 1 ms so very small ASIO buffers still have scheduling headroom.
        let floor = ((self.timing.input_rate * 0.001) as usize).max(1);
        let cap = ((self.timing.input_rate * 0.003) as usize).max(floor);
        let jitter = (self.capture_period / 2).min(cap).max(floor);
        let reserve = self.capture_period + jitter + 2;
        let prime = (self.render_period + reserve).min(self.capacity / 2);
        // Skip only at a known capture loss or a backlog several periods deep.
        // Keep the lookahead frame until then so the interpolator never splices across a loss.
        let mut skip = self.resume_at.load(Acquire).saturating_sub(self.consumed).min(available as u64) as usize;
        let backlog_limit = (prime * 3).max((self.timing.input_rate * 0.080) as usize).min(self.capacity * 3 / 4);
        // Start from the newest `prime` frames instead of playing stale backlog. Once primed,
        // only a known capture loss or a backlog several periods deep is skipped.
        if !self.primed || available >= backlog_limit {
            skip = skip.max(available.saturating_sub(prime));
        }
        if skip > 0 {
            let Ok(chunk) = self.samples.read_chunk(skip * self.channels) else { return };
            chunk.commit_all();
            self.consumed += skip as u64;
            self.phase = 0.0;
            available -= skip;
            self.locate_packet();
            self.primed = false;
            self.correction = 0.0;
            self.fade.begin();
        }
        if !self.primed && available < prime {
            self.timing.bridge_us.store(0, Relaxed);
            self.fade.apply(dst, 0, n);
            return;
        }
        if !self.primed {
            self.fade.begin();
        }
        self.primed = true;
        let packet = self.packet.unwrap();
        // Both endpoint estimates refer to the first frame of a callback. Measure how
        // much later this particular frame is rendered, accounting for its packet offset.
        let offset = (self.consumed - packet.first) as f64 + self.phase;
        let wait = render_time.saturating_duration_since(packet.received).as_secs_f64() - offset / self.timing.input_rate;
        self.timing.bridge_us.store((wait.max(0.0) * 1e6).round() as u64, Relaxed);

        let target = (needed + reserve).min(self.capacity / 2);
        let error = (available as f64 - target as f64) / target as f64;
        // Use elapsed audio time so a run of short callbacks does not steer the clock faster.
        let weight = (needed as f64 / (0.5 * self.timing.input_rate)).min(1.0);
        self.correction += weight * ((error * 0.005).clamp(-0.005, 0.005) - self.correction);
        let step = self.ratio * (1.0 + self.correction);
        let width = self.channels;
        let Ok(chunk) = self.samples.read_chunk(available * width) else { return };
        let (a, b) = chunk.as_slices();
        let at = |i: usize| if i < a.len() { a[i] } else { b[i - a.len()] };
        let mut position = self.phase;
        let mut produced = 0;
        for f in 0..n {
            let index = position as usize;
            if index + 1 >= available || position + step >= available as f64 {
                break;
            }
            let frac = (position - index as f64) as f32;
            for (ch, channel) in dst.iter_mut().enumerate() {
                let i = index * width + ch;
                channel[f] = at(i) + frac * (at(i + width) - at(i));
            }
            position += step;
            produced += 1;
        }
        // A stalled capture can resume with an unrelated waveform. Retire its old
        // interpolation tail so the first new samples fade in from silence.
        let used = if produced < n { available } else { position as usize };
        chunk.commit(used * width);
        self.consumed += used as u64;
        self.phase = if produced < n { 0.0 } else { position - used as f64 };
        self.fade.apply(dst, 0, produced);
        if produced < n {
            self.primed = false;
            self.correction = 0.0;
            self.fade.begin();
            self.fade.apply(dst, produced, n);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::latency::LatencyReading;

    #[test]
    fn converts_stereo_and_measures_the_wait_of_the_frame_actually_rendered() {
        let t = Instant::now();
        let timing = Timing::new(48000.0, 96, 24000.0, 72);
        let (mut tx, mut rx) = connect(2, 24000.0, 32, timing.clone());
        for packet in 0..6 {
            tx.write(48, t + Duration::from_millis(packet), |f, ch| (packet * 48 + f as u64 + 1000 * ch as u64) as f32);
        }
        let mut dst = vec![vec![0.0; 32]; 2];
        rx.read(&mut dst, 32, t + Duration::from_millis(5));
        // The bridge trimmed the startup backlog to its low-latency prime, then fades in over
        // 2 ms (48 output frames). Undo the fade to check that the interpolated source is a
        // continuous ramp at the 2:1 rate ratio with the two channels 1000 apart.
        let mut previous: Option<f32> = None;
        for f in 0..31 {
            let gain = (f + 1) as f32 / 48.0;
            let left = dst[0][f] / gain;
            let right = dst[1][f] / gain;
            assert!((right - left - 1000.0).abs() < 0.05, "channel separation broke at {f}");
            if let Some(prev) = previous {
                assert!((left - prev - 2.0).abs() < 0.05, "ramp step changed at {f}: {prev} -> {left}");
            }
            previous = Some(left);
        }
        let delay = timing.delay();
        assert_eq!((delay.input_ms, delay.output_ms), (2.0, 3.0));
        // The measured wait is for the actual frame rendered, so it is below the 5 ms lead.
        assert!(delay.bridge_ms > 0.0 && delay.bridge_ms < 5.0, "bridge wait was {}", delay.bridge_ms);
        assert_eq!(
            LatencyReading { plugin_ms: 1.0, devices: Some(delay) }.total_ms(),
            delay.input_ms + delay.bridge_ms + delay.output_ms + 1.0
        );
        let first_wait = delay.bridge_ms;
        rx.read(&mut dst, 32, t + Duration::from_micros(6333));
        assert!((timing.delay().bridge_ms - first_wait).abs() < 0.002);
    }

    #[test]
    fn a_stalled_device_recovers_with_aligned_channels_and_recent_audio() {
        let t = Instant::now();
        let timing = Timing::new(48000.0, 0, 48000.0, 0);
        let (mut tx, mut rx) = connect(2, 48000.0, 48, timing);
        let mut dst = vec![vec![f32::NAN; 128]; 2];
        rx.read(&mut dst, 128, t);
        assert!(dst.iter().flatten().all(|&v| v == 0.0));
        for k in 0..400 {
            tx.write(48, t + Duration::from_millis(k), |_, ch| (k + 1000 * ch as u64) as f32);
        }
        rx.read(&mut dst, 128, t + Duration::from_millis(401));
        assert!(dst[0][96] > 300.0);
        for f in 96..128 {
            assert!((dst[1][f] - dst[0][f] - 1000.0).abs() < 0.001);
        }
        for k in 402..420 {
            tx.write(48, t + Duration::from_millis(k), |_, _| 0.25);
            rx.read(&mut dst, 48, t + Duration::from_millis(k));
        }
        assert!(dst.iter().all(|ch| ch[..48].iter().all(|&v| v == 0.25)));
    }

    #[test]
    fn low_latency_periods_keep_the_bridge_queue_short_without_starving() {
        let start = Instant::now();
        let rate = 48000.0;
        let block = 144; // 3 ms low-latency shared-mode period
        let timing = Timing::new(rate, 144, rate, 144);
        let (mut tx, mut rx) = connect(1, rate, block, timing.clone());
        let mut dst = vec![vec![0.0; block]];
        let mut next_input = 0.0f64;
        for callback in 0..300 {
            let now = callback as f64 * block as f64 / rate;
            while next_input <= now {
                tx.write(block, start + Duration::from_secs_f64(next_input), |_, _| 0.25);
                next_input += block as f64 / rate;
            }
            rx.read(&mut dst, block, start + Duration::from_secs_f64(now));
            if now > 0.05 {
                assert!(dst[0].iter().all(|&s| s == 0.25), "gap at {now}s");
            }
        }
        // Render period + capture period + 1.5 ms jitter ≈ 7.5 ms, far below the old ~25 ms.
        let bridge = timing.delay().bridge_ms;
        assert!(bridge > 0.0 && bridge < 9.0, "bridge latency was {bridge} ms");
    }

    #[test]
    fn short_asio_capture_period_into_a_10ms_render_period_keeps_the_bridge_under_15ms() {
        let start = Instant::now();
        let rate = 48000.0;
        let (packet, block) = (64usize, 480usize); // 1.33 ms ASIO capture -> 10 ms shared render
        let timing = Timing::new(rate, 64, rate, 480);
        let (mut tx, mut rx) = connect(1, rate, block, timing.clone());
        let mut dst = vec![vec![0.0; block]];
        let mut next_input = 0.0f64;
        for callback in 0..120 {
            let now = callback as f64 * block as f64 / rate;
            while next_input <= now + 1e-9 {
                tx.write(packet, start + Duration::from_secs_f64(next_input), |_, _| 0.5);
                next_input += packet as f64 / rate;
            }
            rx.read(&mut dst, block, start + Duration::from_secs_f64(now));
            if now > 0.08 {
                assert!(dst[0].iter().all(|&s| s == 0.5), "gap at {now}s");
            }
        }
        let bridge = timing.delay().bridge_ms;
        // One render block (10 ms) + one 64-sample capture period + 1 ms jitter ≈ 12.4 ms,
        // against roughly 21 ms with the old render-period-in-reserve rule.
        assert!(bridge > 0.0 && bridge < 15.0, "asymmetric bridge latency was {bridge} ms");
    }

    #[test]
    fn independent_clocks_stay_in_step_with_unequal_rates_and_callback_sizes() {
        let start = Instant::now();
        for (input, output, packet, block, drift) in [
            (44100.0, 48000.0, 441, 64, 1.00025),
            (48000.0, 44100.0, 64, 441, 0.99975),
        ] {
            let timing = Timing::new(input, 0, output, 0);
            let (mut tx, mut rx) = connect(1, output, block, timing.clone());
            let mut next_input = packet as f64 / input;
            let mut dst = vec![vec![0.0; block]];
            for callback in 0..(30.0 * output / block as f64) as usize {
                let now = callback as f64 * block as f64 / output;
                while next_input <= now {
                    tx.write(packet, start + Duration::from_secs_f64(next_input), |_, _| 0.5);
                    next_input += packet as f64 / (input * drift);
                }
                rx.read(&mut dst, block, start + Duration::from_secs_f64(now));
                if now > 0.05 {
                    assert!(dst[0].iter().all(|&s| s == 0.5), "Gap at {now}s with {input} Hz input");
                    assert!(timing.delay().bridge_ms < 50.0);
                }
            }
        }
    }

    #[test]
    fn capture_stall_and_restart_fade_across_short_callbacks() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 32, Timing::new(48000.0, 0, 48000.0, 0));
        let mut dst = vec![vec![0.0; 32]];
        let mut last = 0.0;
        for block in 0..80 {
            if block < 20 || block >= 50 {
                tx.write(32, t, |_, _| if block < 20 { 0.8 } else { -0.8 });
            }
            rx.read(&mut dst, 32, t);
            for &sample in &dst[0] {
                assert!((sample - last).abs() < 0.02, "jump at block {block}");
                last = sample;
            }
            match block {
                19 => assert_eq!(last, 0.8),
                49 => assert_eq!(last, 0.0),
                79 => assert_eq!(last, -0.8),
                _ => {}
            }
        }
    }

    #[test]
    fn variable_render_blocks_keep_a_recorded_stereo_tone_continuous() {
        use crate::builtins::{create, Kind};
        use crate::engine::{ProcessArgs, Transport};

        let start = Instant::now();
        let path = std::env::temp_dir().join(format!("pedalhost-bridge-tone-{}.wav", std::process::id()));
        for (input, output, packet) in [(48000.0, 48000.0, 128), (44100.0, 48000.0, 128), (48000.0, 44100.0, 480)] {
            let timing = Timing::new(input, 0, output, 0);
            let (mut tx, mut rx) = connect(2, output, 1024, timing);
            let mut dst = vec![vec![0.0; 960]; 2];
            let mut written = 0;
            let mut rendered = 0;
            let (mut recorder, mut processor) = create(Kind::Recorder);
            recorder.file = path.to_string_lossy().into_owned();
            processor.set_parameter(0, 1.0);
            recorder.tick(output);
            let mut transport = Transport { playing: true, tempo: 120.0, sample_rate: output, sample_pos: 0, num: 4, den: 4 };
            let tone = std::f64::consts::TAU * 311.0;
            for block in [480, 480, 96, 864, 480, 480, 960, 32, 448].into_iter().cycle().take(400) {
                rendered += block;
                let now = rendered as f64 / output;
                // Some capture callbacks arrive together, as they can under scheduler jitter.
                while (written + 2 * packet) as f64 <= now * input * 1.0002 {
                    for _ in 0..2 {
                        tx.write(packet, start + Duration::from_secs_f64(now), |f, ch| {
                            let angle = tone * (written + f) as f64 / input;
                            if ch == 0 { angle.sin() as f32 } else { angle.cos() as f32 }
                        });
                        written += packet;
                    }
                }
                rx.read(&mut dst, block, start + Duration::from_secs_f64(now));
                processor.process(&ProcessArgs {
                    inputs: &[dst[0].as_ptr(), dst[1].as_ptr()], outputs: &[], frames: block, midi_in: &[], transport: &transport,
                });
                transport.sample_pos += block as i64;
            }
            processor.set_parameter(0, 1.0);
            recorder.tick(output);
            let bytes = std::fs::read(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            let mut wav = hound::WavReader::new(&bytes[..]).unwrap();
            assert_eq!(wav.spec().sample_rate, output as u32);
            assert_eq!(wav.spec().channels, 2);
            assert_eq!(wav.duration() as usize, rendered);
            let samples: Vec<_> = wav.samples::<i16>().map(|s| s.unwrap() as f32 / 32767.0).collect();
            let mut previous = None;
            for (f, frame) in samples.chunks_exact(2).enumerate().skip((output * 0.15) as usize) {
                let (l, r) = (frame[0], frame[1]);
                assert!((l * l + r * r - 1.0).abs() < 0.002, "recording gap at frame {f}");
                if let Some((last_l, last_r)) = previous {
                    let advance: f32 = l * last_r - r * last_l;
                    assert!((advance - (tone / output).sin() as f32).abs() < 0.001, "recording jump at frame {f}: {advance}");
                }
                previous = Some((l, r));
            }
        }
    }

    #[test]
    // These exact offsets pin the current low-latency reserve contract: startup prime =
    // render period + capture period + jitter + 2, capped at half the ring, with a 2 ms fade.
    // Continuity, drift and stall bounds are covered by the earlier resampling tests; retune
    // these expectations together if that contract is deliberately changed.
    fn timing_reports_configured_and_updated_device_latencies() {
        let timing = Timing::new(48000.0, 96, 24000.0, 72);
        let delay = timing.delay();
        assert_eq!((delay.input_ms, delay.output_ms, delay.bridge_ms), (2.0, 3.0, 0.0));
        assert_eq!(delay.total_ms(0.5), 5.5);

        timing.set_input(Duration::from_micros(1500));
        timing.set_output(Duration::from_micros(2500));
        let delay = timing.delay();
        assert_eq!((delay.input_ms, delay.output_ms, delay.bridge_ms), (1.5, 2.5, 0.0));
        assert_eq!(delay.total_ms(2.0), 6.0);
    }

    #[test]
    fn zero_channel_bridges_ignore_writes_and_reads() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(0, 48000.0, 32, Timing::new(48000.0, 0, 48000.0, 0));
        tx.write(16, t, |_, _| 1.0);
        let mut dst = vec![vec![9.0f32; 8]];
        rx.read(&mut dst, 8, t);
        assert_eq!(dst, vec![vec![9.0f32; 8]]);
        assert_eq!(rx.timing.delay().bridge_ms, 0.0);
    }

    #[test]
    fn connect_sizes_capacity_for_large_blocks_and_oversubscribed_ratios() {
        let t = Instant::now();
        let timing = Timing::new(48000.0, 0, 24000.0, 0);
        let (mut tx, mut rx) = connect(1, 24000.0, 10000, timing);
        for packet in 0..8 {
            tx.write(10000, t, |_, _| (packet + 1) as f32);
        }
        let mut dst = vec![vec![0.0; 1000]];
        rx.read(&mut dst, 1000, t);
        // Capacity is 10000 * 2 * 4 = 80000 frames, so the whole 8-packet backlog fits
        // and trimming retains the newest 12146 frames, which all carry packet 7's value.
        assert!((dst[0][96] - 7.0).abs() < 0.01, "retained wrong slice: {}", dst[0][96]);
    }

    #[test]
    fn stereo_ring_full_allows_only_free_frames() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(2, 48000.0, 1024, Timing::new(48000.0, 0, 48000.0, 0));
        for _ in 0..153 {
            tx.write(100, t, |_, _| 0.0);
        }
        tx.write(84, t, |_, _| 0.0);
        // 1000 stereo frames are free; the write must accept exactly those 1000 frames.
        tx.write(1500, t, |_, ch| 777.0 + ch as f32);
        let mut dst = vec![vec![0.0; 100]; 2];
        rx.read(&mut dst, 100, t);
        assert!((dst[0][96] - 777.0).abs() < 0.01, "left marker missing: {}", dst[0][96]);
        assert!((dst[1][96] - 778.0).abs() < 0.01, "right marker missing: {}", dst[1][96]);
    }

    #[test]
    fn startup_trim_uses_capture_period_jitter_and_safety_reserve() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 1024, Timing::new(48000.0, 0, 48000.0, 0));
        let mut base = 0usize;
        for _ in 0..20 {
            let b = base;
            tx.write(160, t, move |f, _| (b + f) as f32);
            base += 160;
        }
        let mut dst = vec![vec![0.0; 100]];
        rx.read(&mut dst, 100, t);
        // prime = 100 render + 160 capture + 80 jitter (half the capture period) + 2 = 342.
        assert!((dst[0][96] - 2954.0).abs() < 0.05, "trim landed at {}", dst[0][96]);
    }

    #[test]
    fn startup_trim_respects_half_capacity_ceiling() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 1024, Timing::new(48000.0, 0, 48000.0, 0));
        let mut base = 0usize;
        for _ in 0..56 {
            let b = base;
            tx.write(160, t, move |f, _| (b + f) as f32);
            base += 160;
        }
        let b = base;
        tx.write(40, t, move |f, _| (b + f) as f32);
        let mut dst = vec![vec![0.0; 8000]];
        rx.read(&mut dst, 8000, t);
        // render + reserve = 8242 is capped at capacity / 2 = 8192, so trimming starts at 808.
        assert!((dst[0][96] - 904.0).abs() < 0.25, "half-capacity trim landed at {}", dst[0][96]);
    }

    #[test]
    fn observe_render_period_reports_needed_frames_for_the_rate_ratio() {
        let (_, mut rx) = connect(1, 24000.0, 32, Timing::new(48000.0, 0, 24000.0, 0));
        assert_eq!(rx.observe_render_period(32), 64);
        assert_eq!(rx.observe_render_period(33), 66);

        let (_, mut rx) = connect(1, 48000.0, 32, Timing::new(48000.0, 0, 48000.0, 0));
        assert_eq!(rx.observe_render_period(33), 33);

        let (_, mut rx) = connect(1, 48000.0, 32, Timing::new(44100.0, 0, 48000.0, 0));
        assert_eq!(rx.observe_render_period(32), 30);
    }

    #[test]
    fn latency_measures_the_packet_and_offset_of_the_rendered_frame() {
        let start = Instant::now();
        let timing = Timing::new(48000.0, 0, 48000.0, 0);
        let (mut tx, mut rx) = connect(1, 48000.0, 64, timing.clone());
        for packet in 0..5 {
            tx.write(64, start + Duration::from_millis(packet * 10), |_, _| 1.0);
        }
        let mut dst = vec![vec![0.0; 32]];
        rx.read(&mut dst, 32, start + Duration::from_millis(25));
        let first = timing.delay();
        // The callback starts at source frame 174, inside packet 2 (first frame 128, received at 20 ms).
        assert!((first.bridge_ms - (5.0 - 46.0 / 48.0)).abs() < 0.003, "first wait was {}", first.bridge_ms);
        rx.read(&mut dst, 32, start + Duration::from_millis(35));
        let second = timing.delay();
        // The next callback starts at source frame 206, inside packet 3 (first frame 192, received at 30 ms).
        assert!((second.bridge_ms - (5.0 - 14.0 / 48.0)).abs() < 0.003, "second wait was {}", second.bridge_ms);
    }

    #[test]
    fn capture_overflow_truncates_then_resume_skips_stale_audio() {
        let t = Instant::now();
        let timing = Timing::new(48000.0, 0, 48000.0, 0);
        let (mut tx, mut rx) = connect(1, 48000.0, 32, timing);
        for _ in 0..512 {
            tx.write(32, t, |_, _| 0.0);
        }
        let mut dst = vec![vec![0.0; 32]];
        rx.read(&mut dst, 32, t);
        for _ in 0..509 {
            tx.write(32, t, |_, _| 2.0);
        }
        tx.write(32, t, |_, _| 2.0); // truncated to the 14 free frames
        rx.read(&mut dst, 32, t);
        tx.write(32, t, |_, _| 3.0);
        rx.read(&mut dst, 32, t);
        // The retained stale audio must be skipped rather than replayed; only the pre-resume
        // fade tail may appear.
        assert!(dst[0][31] < 0.9, "resume replayed stale capture: {}", dst[0][31]);
        let mut steady = 0.0;
        for _ in 0..6 {
            tx.write(32, t, |_, _| 3.0);
            rx.read(&mut dst, 32, t);
            steady = dst[0][31];
        }
        assert!((steady - 3.0).abs() < 0.001, "resume never returned to new audio: {steady}");
    }

    #[test]
    fn input_duration_backlog_limit_trims_before_capacity_clamp() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 32, Timing::new(48000.0, 0, 48000.0, 0));
        for _ in 0..3 {
            tx.write(64, t, |_, _| 0.0);
        }
        let mut dst = vec![vec![0.0; 32]];
        rx.read(&mut dst, 32, t);
        for _ in 0..76 {
            tx.write(100, t, |_, _| 1.0);
        }
        tx.write(286, t, |_, _| 5.0);
        rx.read(&mut dst, 32, t);
        // 80 ms of input sets the backlog limit to 3840 frames, well below the capacity clamp.
        assert!(dst[0][31] > 1.0, "80 ms backlog was not trimmed: {}", dst[0][31]);
    }

    #[test]
    fn prime_backlog_limit_trims_when_queue_exceeds_three_primes() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 256, Timing::new(48000.0, 0, 48000.0, 0));
        for _ in 0..3 {
            tx.write(1100, t, |_, _| 0.0);
        }
        let mut dst = vec![vec![0.0; 100]];
        rx.read(&mut dst, 100, t);
        for _ in 0..2 {
            tx.write(1100, t, |_, _| 1.0);
        }
        tx.write(474, t, |_, _| 1.0);
        rx.read(&mut dst, 100, t);
        // 3920 frames is above the 3840 floor but below three primes (4038), so it stays queued.
        assert!(dst[0][95] < 0.1, "three-prime backlog should not trim yet: {}", dst[0][95]);
    }

    #[test]
    fn capacity_backlog_limit_clamps_at_three_quarters() {
        let t = Instant::now();
        let (mut tx, mut rx) = connect(1, 48000.0, 32, Timing::new(48000.0, 0, 48000.0, 0));
        for _ in 0..3 {
            tx.write(5000, t, |_, _| 0.0);
        }
        let mut dst = vec![vec![0.0; 100]];
        rx.read(&mut dst, 100, t);
        tx.write(5000, t, |_, _| 1.0);
        tx.write(2854, t, |_, _| 1.0);
        rx.read(&mut dst, 100, t);
        // 13000 frames exceeds 3/4 of the 16384 frame capacity, so the stale start is skipped.
        assert!(dst[0][95] > 0.8, "three-quarter capacity backlog was not trimmed: {}", dst[0][95]);
    }

    #[test]
    fn fades_span_short_callbacks_and_underrun_resumes_smoothly() {
        let t = Instant::now();
        let timing = Timing::new(24000.0, 0, 24000.0, 0);
        let (mut tx, mut rx) = connect(1, 24000.0, 16, timing);
        let mut dst = vec![vec![0.0; 16]];
        for _ in 0..10 {
            tx.write(16, t, |_, _| 1.0);
        }

        let mut fade_in = Vec::new();
        for _ in 0..3 {
            rx.read(&mut dst, 16, t);
            fade_in.extend_from_slice(&dst[0]);
        }
        for (i, &sample) in fade_in.iter().enumerate() {
            let expected = (i + 1) as f32 / 48.0;
            assert!((sample - expected).abs() < 1e-4, "fade-in sample {i} was {sample}, expected {expected}");
        }

        tx.write(16, t, |_, _| 1.0);
        rx.read(&mut dst, 16, t);
        assert!(dst[0].iter().all(|&s| (s - 1.0).abs() < 1e-4));

        let mut underrun = vec![1.0f32];
        for _ in 0..5 {
            rx.read(&mut dst, 16, t);
            underrun.extend_from_slice(&dst[0]);
        }
        for pair in underrun.windows(2) {
            assert!(pair[1] <= pair[0] + 1e-5, "underrun rose from {} to {}", pair[0], pair[1]);
            assert!((pair[0] - pair[1]).abs() <= 1.0 / 48.0 + 0.002, "underrun jumped from {} to {}", pair[0], pair[1]);
        }
        assert!(underrun.last().is_some_and(|&s| s.abs() < 1e-5), "underrun did not reach silence");

        // Resume with a negative signal after the fade has gone silent.
        for _ in 0..3 {
            tx.write(32, t, |_, _| -0.8);
        }
        let mut resume = Vec::new();
        for _ in 0..3 {
            rx.read(&mut dst, 16, t);
            resume.extend_from_slice(&dst[0]);
        }
        assert!(resume[0].abs() < 0.02, "resume started with a jump: {}", resume[0]);
        for pair in resume.windows(2) {
            assert!((pair[0] - pair[1]).abs() <= 0.8 / 48.0 + 0.002, "resume jumped from {} to {}", pair[0], pair[1]);
        }
        assert!((resume[47] + 0.8).abs() < 0.002, "resume did not complete fade-in: {}", resume[47]);

        tx.write(32, t, |_, _| -0.8);
        rx.read(&mut dst, 16, t);
        assert!(dst[0].iter().all(|&s| (s + 0.8).abs() < 1e-4));
    }

    #[test]
    fn clock_drift_correction_keeps_bounded_latency_for_faster_and_slower_capture() {
        let start = Instant::now();
        let rate = 48000.0;
        let block = 64usize;
        for drift in [1.0005f64, 0.9995] {
            let timing = Timing::new(rate, 0, rate, 0);
            let (mut tx, mut rx) = connect(1, rate, block, timing.clone());
            let mut dst = vec![vec![0.0; block]];
            let mut next_input = 0.0f64;
            for callback in 0..(20.0 * rate / block as f64) as usize {
                let now = callback as f64 * block as f64 / rate;
                while next_input <= now + 1e-12 {
                    tx.write(block, start + Duration::from_secs_f64(next_input), |_, _| 0.5);
                    next_input += block as f64 / (rate * drift);
                }
                rx.read(&mut dst, block, start + Duration::from_secs_f64(now));
                if now > 0.2 {
                    assert!(dst[0].iter().all(|&s| s == 0.5), "gap at {now}s with drift {drift}");
                    let bridge = timing.delay().bridge_ms;
                    assert!(bridge > 0.0 && bridge < 12.0, "bridge latency {bridge} ms at {now}s with drift {drift}");
                }
            }
        }
    }

    #[test]
    fn resampling_interpolates_fractional_positions_across_three_channels_and_packets() {
        let t = Instant::now();
        let timing = Timing::new(48000.0, 0, 32000.0, 0);
        let (mut tx, mut rx) = connect(3, 32000.0, 48, timing);
        for packet in 0..4 {
            let base = packet * 48;
            tx.write(48, t, move |f, ch| (base + f) as f32 + 100.0 * ch as f32);
        }
        let mut dst = vec![vec![0.0; 40]; 3];
        rx.read(&mut dst, 40, t);
        // Startup trims 34 frames; the 40 output frames walk source positions 34 + 1.5 f,
        // crossing the packet boundary at source frame 48, with channels 100 apart.
        for f in 0..40 {
            let gain = (f + 1) as f32 / 64.0;
            for ch in 0..3 {
                let got = dst[ch][f] / gain;
                let expected = 34.0 + 1.5 * f as f32 + 100.0 * ch as f32;
                assert!((got - expected).abs() < 0.05, "channel {ch} frame {f} was {got}, expected {expected}");
            }
        }
    }
}
