//! Power-draw spike detection over the signed charge-rate series.
//!
//! A spike is a sample deviating from the rolling median by at least the
//! configured threshold. AC plug/unplug transitions reset the window so a
//! legitimate charger connect/disconnect ramp is not reported as a spike,
//! and a cooldown suppresses repeat alerts for sustained shifts.

use std::collections::VecDeque;

#[derive(Clone, Debug)]
pub struct SpikeEvent {
    pub t_ms: i64,
    pub mw: i32,
    pub median_mw: i32,
    pub deviation_mw: i32,
}

pub struct SpikeDetector {
    window: VecDeque<i32>,
    threshold_mw: i32,
    cooldown_left: u32,
    prev_ac: Option<bool>,
}

const WINDOW: usize = 120;
const MIN_SAMPLES: usize = 20;
const COOLDOWN_SAMPLES: u32 = 30;

impl SpikeDetector {
    pub fn new(threshold_w: f64) -> Self {
        Self {
            window: VecDeque::new(),
            threshold_mw: (threshold_w.max(1.0) * 1000.0) as i32,
            cooldown_left: 0,
            prev_ac: None,
        }
    }

    pub fn feed(&mut self, t_ms: i64, mw: i32, ac_online: bool) -> Option<SpikeEvent> {
        if self.prev_ac.is_some_and(|prev| prev != ac_online) {
            self.window.clear();
            self.cooldown_left = 0;
        }
        self.prev_ac = Some(ac_online);
        self.window.push_back(mw);
        if self.window.len() > WINDOW {
            self.window.pop_front();
        }
        if self.cooldown_left > 0 {
            self.cooldown_left -= 1;
            return None;
        }
        if self.window.len() < MIN_SAMPLES {
            return None;
        }
        let median = median(&self.window);
        let deviation = mw - median;
        if deviation.abs() >= self.threshold_mw {
            self.cooldown_left = COOLDOWN_SAMPLES;
            Some(SpikeEvent {
                t_ms,
                mw,
                median_mw: median,
                deviation_mw: deviation,
            })
        } else {
            None
        }
    }
}

fn median(window: &VecDeque<i32>) -> i32 {
    let mut values: Vec<i32> = window.iter().copied().collect();
    values.sort_unstable();
    values[values.len() / 2]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed_n(detector: &mut SpikeDetector, mw: i32, count: u32, ac: bool) {
        for i in 0..count {
            assert!(detector.feed(i64::from(i), mw, ac).is_none());
        }
    }

    #[test]
    fn detects_sustained_jump() {
        let mut detector = SpikeDetector::new(15.0);
        feed_n(&mut detector, -7000, 30, false);
        let spike = detector.feed(100, -30000, false).expect("spike");
        assert_eq!(spike.median_mw, -7000);
        assert_eq!(spike.deviation_mw, -23000);
    }

    #[test]
    fn ignores_small_noise() {
        let mut detector = SpikeDetector::new(15.0);
        feed_n(&mut detector, -7000, 30, false);
        assert!(detector.feed(100, -9000, false).is_none());
        assert!(detector.feed(101, -12000, false).is_none());
    }

    #[test]
    fn cooldown_suppresses_repeats() {
        let mut detector = SpikeDetector::new(15.0);
        feed_n(&mut detector, -7000, 30, false);
        assert!(detector.feed(100, -30000, false).is_some());
        assert!(detector.feed(101, -31000, false).is_none());
    }

    #[test]
    fn ac_transition_resets_window() {
        let mut detector = SpikeDetector::new(15.0);
        feed_n(&mut detector, -7000, 30, false);
        // Plugging in jumps the rate positive; not a spike, window restarts.
        assert!(detector.feed(100, 45000, true).is_none());
        feed_n(&mut detector, 45000, 10, true);
        assert!(detector.feed(200, 46000, true).is_none());
    }
}
