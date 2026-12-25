//! Tap tempo (0x140089060 / 0x140088e30): the last four taps, reset after a 2 s pause,
//! tempo = 60 / average gap.

use std::time::Instant;

pub struct TapTempo {
    start: Instant,
    taps: Vec<f64>,
}

impl Default for TapTempo {
    fn default() -> Self {
        TapTempo { start: Instant::now(), taps: Vec::with_capacity(4) }
    }
}

impl TapTempo {
    /// Registers a tap; returns the new tempo once there are two or more taps.
    pub fn tap(&mut self, received: Instant) -> Option<f64> {
        let now = received.saturating_duration_since(self.start).as_secs_f64();
        if self.taps.last().map_or(false, |&t| now - t > 2.0) {
            self.taps.clear();
        }
        if self.taps.len() == 4 {
            self.taps.remove(0);
        }
        self.taps.push(now);
        let gaps: Vec<f64> = self.taps.windows(2).map(|w| w[1] - w[0]).filter(|g| *g > 0.0).collect();
        if gaps.is_empty() {
            return None;
        }
        let avg = gaps.iter().sum::<f64>() / gaps.len() as f64;
        Some(60.0 / avg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn tap_tempo_averages_the_last_four_taps_and_resets_after_a_pause() {
        let base = Instant::now();
        let mut t = TapTempo { start: base, taps: Vec::new() };
        assert_eq!(t.tap(at(base, 0)), None);
        assert!((t.tap(at(base, 500)).unwrap() - 120.0).abs() < 1e-9);
        assert!((t.tap(at(base, 1000)).unwrap() - 120.0).abs() < 1e-9);
        assert!((t.tap(at(base, 1500)).unwrap() - 120.0).abs() < 1e-9);
        assert_eq!(t.taps.len(), 4);
        // The fifth tap drops the first: gaps 500, 500, 250 ms -> 144 BPM.
        assert!((t.tap(at(base, 1750)).unwrap() - 144.0).abs() < 1e-9);
        assert_eq!(t.taps.len(), 4);
        // More than 2 s of silence clears the history; the next tap sets no tempo yet.
        assert_eq!(t.tap(at(base, 5000)), None);
        assert_eq!(t.taps.len(), 1);
        assert!((t.tap(at(base, 5600)).unwrap() - 100.0).abs() < 1e-9);
        // Duplicate timestamps have no positive gap to average.
        let mut d = TapTempo { start: base, taps: Vec::new() };
        assert_eq!(d.tap(base), None);
        assert_eq!(d.tap(base), None);
        assert_eq!(d.taps.len(), 2);
    }

    #[test]
    fn a_gap_of_exactly_two_seconds_does_not_reset_the_history() {
        let base = Instant::now();
        let mut t = TapTempo { start: base, taps: Vec::new() };
        assert_eq!(t.tap(base), None);
        assert_eq!(t.tap(at(base, 2000)), Some(30.0));
        // Without a reset the two gaps are 2.0 s and 0.5 s: average 1.25 s -> 48 BPM.
        assert_eq!(t.tap(at(base, 2500)), Some(48.0));
    }

    #[test]
    fn a_gap_longer_than_two_seconds_resets_the_history() {
        let base = Instant::now();
        let mut t = TapTempo { start: base, taps: Vec::new() };
        assert_eq!(t.tap(base), None);
        assert_eq!(t.tap(at(base, 2000)), Some(30.0));
        assert_eq!(t.tap(at(base, 4001)), None);
        // The next tap measures only from the reset: 0.5 s -> 120 BPM.
        assert_eq!(t.tap(at(base, 4501)), Some(120.0));
    }

    #[test]
    fn taps_before_the_epoch_do_not_go_backwards() {
        let base = Instant::now();
        let mut t = TapTempo { start: base, taps: Vec::new() };
        assert_eq!(t.tap(base - Duration::from_millis(100)), None);
        assert_eq!(t.taps[0], 0.0);
    }
}
